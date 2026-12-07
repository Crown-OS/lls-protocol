use std::sync::Arc;

use crate::MultipathError;
use crate::control::{ControlMessage, Delivery, EndReason};
use crate::object::{
    ChunkLayout, MAX_METADATA_LEN, ObjectId, ObjectOffer, ResumeState, chunk_digest,
};
use crate::route::TrafficClass;
use crate::schedule::ProbeAction;
use crate::session::incoming::PartialChunk;
use crate::session::lane_slot::SliceCursor;
use crate::session::outgoing::{OutgoingObject, OutgoingState};
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::{FrameHeader, FrameKind, LaneId, SliceHeader};

impl MultipathSession {
    /// Offers an object of `total_len` bytes. `metadata` is the application's description of
    /// it, opaque here. `root` is its BLAKE3 hash if already known.
    ///
    /// Nothing is read until the peer accepts: there is no pre-pass over the object. Each chunk
    /// is hashed as it is read for sending, and the root follows once every chunk has been read.
    pub fn offer_object(
        &mut self,
        total_len: u64,
        metadata: Vec<u8>,
        root: Option<[u8; 32]>,
        now_micros: u64,
    ) -> Result<ObjectId, MultipathError> {
        if metadata.len() > MAX_METADATA_LEN {
            return Err(MultipathError::MetadataTooLong(metadata.len()));
        }
        let layout = ChunkLayout::for_len(total_len)?;
        let object = ObjectId::new(self.next_object);
        self.next_object = self.next_object.wrapping_add(1);
        let offer = ObjectOffer {
            object,
            total_len,
            chunk_len: layout.chunk_len(),
            root,
            metadata,
        };
        self.send_control(&ControlMessage::ObjectOffer(offer), now_micros)?;
        self.outgoing
            .insert(object, OutgoingObject::new(layout, now_micros));
        Ok(object)
    }

    /// Accepts an offered object, continuing from `resume` if an earlier attempt left one.
    pub fn accept_object(
        &mut self,
        object: ObjectId,
        resume: Option<&ResumeState>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let incoming = self
            .incoming
            .get_mut(&object)
            .ok_or(MultipathError::UnknownObject(object))?;
        incoming.accepted = true;
        let held = resume
            .filter(|state| incoming.resume_from(state))
            .map(|_| incoming.bitmap.to_bytes());
        self.send_control(&ControlMessage::ObjectAccept { object, held }, now_micros)?;
        self.try_finish_incoming(object, now_micros)
    }

    pub fn decline_object(
        &mut self,
        object: ObjectId,
        reason: EndReason,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        self.incoming
            .remove(&object)
            .ok_or(MultipathError::UnknownObject(object))?;
        self.send_control(
            &ControlMessage::ObjectDecline { object, reason },
            now_micros,
        )
    }

    /// Gives up on an object in either direction. Outgoing and incoming objects are numbered
    /// apart, so `direction` says which.
    pub fn cancel_object(
        &mut self,
        object: ObjectId,
        direction: ObjectDirection,
        reason: EndReason,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let known = match direction {
            ObjectDirection::Outgoing => self.outgoing.remove(&object).is_some(),
            ObjectDirection::Incoming => self.incoming.remove(&object).is_some(),
        };
        if !known {
            return Err(MultipathError::UnknownObject(object));
        }
        self.send_control(&ControlMessage::ObjectCancel { object, reason }, now_micros)
    }

    /// Hands over bytes asked for by [`Output::LoadChunk`].
    pub fn chunk_loaded(
        &mut self,
        object: ObjectId,
        index: u32,
        bytes: Vec<u8>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let outgoing = self
            .outgoing
            .get_mut(&object)
            .ok_or(MultipathError::UnknownObject(object))?;
        let digest = chunk_digest(&outgoing.layout, index, &bytes)?;
        outgoing.loading.remove(&index);
        if let Some(slot) = outgoing.digests.get_mut(index as usize) {
            *slot = Some(digest);
        }
        if !outgoing.scheduler.bitmap().contains(index) {
            outgoing.loaded.insert(index, Arc::from(bytes));
        }
        self.maybe_send_root(object, now_micros)?;
        self.wake_bulk_lanes();
        Ok(())
    }

    /// What to persist so an incoming object can continue later.
    pub fn resume_state(&self, object: ObjectId) -> Option<ResumeState> {
        self.incoming
            .get(&object)
            .map(|incoming| incoming.resume_state())
    }

    /// Makes sure `lane` has a chunk to slice, if it should have one. Returns whether it has.
    pub(super) fn prepare_bulk(&mut self, lane: LaneId, now_micros: u64) -> bool {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return false;
        };
        if !slot.profile.carries_bulk() || slot.closing {
            return false;
        }
        if let Some(cursor) = &slot.sending {
            let still_needed = self.outgoing.get(&cursor.object).is_some_and(|object| {
                !object.scheduler.bitmap().contains(cursor.chunk)
                    && object.state == OutgoingState::Sending
            });
            if still_needed {
                return true;
            }
            slot.sending = None;
        }
        self.top_up_assignments(lane, now_micros);
        self.start_next_chunk(lane)
    }

    /// Pulls work for `lane` from every sending object, smallest remainder first.
    ///
    /// Serving the object with the least left first minimises the mean time objects take
    /// (shortest remaining processing time): a contact photo does not wait behind a video file.
    fn top_up_assignments(&mut self, lane: LaneId, now_micros: u64) {
        let Some(slot) = self.lanes.get(&lane) else {
            return;
        };
        let ahead = slot.outbox.bytes_ahead_of(TrafficClass::Data) as u64;
        let mut order: Vec<(u64, ObjectId)> = self
            .outgoing
            .iter()
            .filter(|(_, object)| object.state == OutgoingState::Sending)
            .map(|(id, object)| (object.scheduler.remaining_bytes(), *id))
            .collect();
        order.sort_unstable();
        for (_, id) in order {
            let Some(object) = self.outgoing.get_mut(&id) else {
                continue;
            };
            object.scheduler.set_ahead_bytes(lane, ahead);
            while let Some(assignment) = object.scheduler.next_assignment(lane, now_micros) {
                if let Some(slot) = self.lanes.get_mut(&lane) {
                    slot.assigned.push_back((id, assignment.index));
                }
                request_load(object, id, assignment.index, &mut self.outputs);
            }
        }
    }

    /// Starts the first assigned chunk whose bytes are loaded, dropping any no longer needed.
    fn start_next_chunk(&mut self, lane: LaneId) -> bool {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return false;
        };
        slot.assigned.retain(|(id, index)| {
            self.outgoing.get(id).is_some_and(|object| {
                object.state == OutgoingState::Sending
                    && !object.scheduler.bitmap().contains(*index)
            })
        });
        let ready = slot.assigned.iter().position(|(id, index)| {
            self.outgoing
                .get(id)
                .is_some_and(|object| object.loaded.contains_key(index))
        });
        let Some((id, index)) = ready.and_then(|position| slot.assigned.remove(position)) else {
            return false;
        };
        let Some(object) = self.outgoing.get(&id) else {
            return false;
        };
        let (Some(data), Some(Some(digest))) = (
            object.loaded.get(&index),
            object.digests.get(index as usize),
        ) else {
            return false;
        };
        slot.sending = Some(SliceCursor {
            object: id,
            chunk: index,
            offset: 0,
            digest: *digest,
            data: Arc::clone(data),
        });
        true
    }

    /// Seals the next slice of the chunk `lane` is sending.
    pub(super) fn next_slice(&mut self, lane: LaneId) -> Result<Option<Vec<u8>>, MultipathError> {
        let target = self.tuning.slice_target_micros;
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return Ok(None);
        };
        let slice_len = slot.slice_len(target);
        let Some(cursor) = slot.sending.as_mut() else {
            return Ok(None);
        };
        let start = cursor.offset;
        let end = start.saturating_add(slice_len).min(cursor.data.len());
        let header = SliceHeader {
            object: cursor.object,
            chunk: cursor.chunk,
            offset: u32::try_from(start).unwrap_or(u32::MAX),
            digest: (start == 0).then_some(cursor.digest),
        };
        let payload = cursor.data.get(start..end).unwrap_or_default();
        let mut frame =
            Vec::with_capacity(FrameHeader::LEN + header.encoded_len() + payload.len() + 16);
        frame.resize(FrameHeader::LEN, 0);
        header.write_into(&mut frame);
        frame.extend_from_slice(payload);
        cursor.offset = end;
        if end >= cursor.data.len() {
            slot.sending = None;
        }
        slot.sealer
            .seal(FrameKind::Slice, TrafficClass::Bulk, &mut frame)?;
        slot.count_sent(frame.len());
        Ok(Some(frame))
    }

    pub(super) fn on_slice(
        &mut self,
        lane: LaneId,
        body: &[u8],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let (header, payload) = SliceHeader::parse(body)?;
        let Some(incoming) = self.incoming.get_mut(&header.object) else {
            return Ok(());
        };
        if !incoming.accepted {
            return Ok(());
        }
        incoming.layout.check_index(header.chunk)?;
        if incoming.bitmap.contains(header.chunk) {
            incoming.drop_copies_of(header.chunk);
            return Ok(());
        }
        let expected = incoming.layout.len_at(header.chunk).unwrap_or_default() as usize;
        let key = (header.chunk, lane);
        if let Some(digest) = header.digest {
            incoming.partial.insert(
                key,
                PartialChunk {
                    digest,
                    bytes: Vec::with_capacity(expected),
                },
            );
        }
        let Some(copy) = incoming.partial.get_mut(&key) else {
            return Ok(());
        };
        let fits = copy.bytes.len() == header.offset as usize
            && copy.bytes.len().saturating_add(payload.len()) <= expected;
        if !fits {
            incoming.partial.remove(&key);
            return Ok(());
        }
        copy.bytes.extend_from_slice(payload);
        if copy.bytes.len() < expected {
            return Ok(());
        }
        let Some(copy) = incoming.partial.remove(&key) else {
            return Ok(());
        };
        incoming.drop_copies_of(header.chunk);
        let digest = chunk_digest(&incoming.layout, header.chunk, &copy.bytes)?;
        if digest != copy.digest {
            return Ok(());
        }
        incoming.bitmap.insert(header.chunk);
        if let Some(slot) = incoming.digests.get_mut(header.chunk as usize) {
            *slot = digest;
        }
        incoming.delivered_bytes = incoming.delivered_bytes.saturating_add(expected as u64);
        let offset = incoming
            .layout
            .byte_offset(header.chunk)
            .unwrap_or_default();
        let progress = Output::ObjectProgress {
            object: header.object,
            direction: ObjectDirection::Incoming,
            delivered_bytes: incoming.delivered_bytes,
            total_bytes: incoming.layout.total_len(),
        };
        self.outputs.push_back(Output::StoreChunk {
            object: header.object,
            index: header.chunk,
            offset,
            bytes: copy.bytes,
        });
        self.outputs.push_back(progress);
        self.queue_ack(
            header.object,
            Delivery {
                chunk: header.chunk,
                lane,
            },
            now_micros,
        )?;
        self.try_finish_incoming(header.object, now_micros)
    }

    fn queue_ack(
        &mut self,
        object: ObjectId,
        delivery: Delivery,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let pending = self.pending_acks.entry(object).or_default();
        pending.push(delivery);
        if pending.len() >= self.tuning.ack_batch {
            return self.flush_acks(now_micros);
        }
        if self.ack_due_micros.is_none() {
            self.ack_due_micros = Some(now_micros.saturating_add(self.tuning.ack_delay_micros));
        }
        Ok(())
    }

    pub(super) fn flush_acks(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        self.ack_due_micros = None;
        let pending = std::mem::take(&mut self.pending_acks);
        for (object, deliveries) in pending {
            self.send_control(
                &ControlMessage::ObjectAck { object, deliveries },
                now_micros,
            )?;
        }
        Ok(())
    }

    pub(super) fn on_accept(
        &mut self,
        object: ObjectId,
        held: Option<&[u8]>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let bulk_lanes: Vec<(LaneId, crate::medium::LaneProfile)> = self
            .lanes
            .iter()
            .filter(|(_, slot)| slot.profile.carries_bulk())
            .map(|(lane, slot)| (*lane, slot.profile))
            .collect();
        let outgoing = self
            .outgoing
            .get_mut(&object)
            .ok_or(MultipathError::UnknownObject(object))?;
        if let Some(held) = held {
            let bitmap = crate::object::ChunkBitmap::from_bytes(held, outgoing.layout.count())?;
            outgoing.scheduler = crate::schedule::ChunkScheduler::resuming(outgoing.layout, bitmap);
            for index in 0..outgoing.layout.count() {
                if outgoing.scheduler.bitmap().contains(index) {
                    request_load(outgoing, object, index, &mut self.outputs);
                }
            }
        }
        outgoing.state = OutgoingState::Sending;
        outgoing
            .scheduler
            .set_max_inflight_per_lane(self.tuning.max_inflight_per_lane);
        outgoing
            .scheduler
            .set_max_bulk_lanes(self.tuning.max_bulk_lanes);
        for (lane, profile) in &bulk_lanes {
            outgoing.scheduler.add_lane(*lane, profile);
        }
        self.maybe_send_root(object, now_micros)?;
        self.wake_bulk_lanes();
        Ok(())
    }

    pub(super) fn on_ack(
        &mut self,
        object: ObjectId,
        deliveries: &[Delivery],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        for delivery in deliveries {
            outgoing
                .scheduler
                .on_delivered(delivery.chunk, delivery.lane, now_micros);
            outgoing.loaded.remove(&delivery.chunk);
        }
        let measured: Vec<(LaneId, u32)> = outgoing
            .scheduler
            .lane_stats()
            .filter(|stats| stats.delivered_chunks > 0)
            .map(|stats| (stats.lane, stats.bandwidth_kbps))
            .collect();
        let progress = Output::ObjectProgress {
            object,
            direction: ObjectDirection::Outgoing,
            delivered_bytes: outgoing.scheduler.delivered_bytes(),
            total_bytes: outgoing.layout.total_len(),
        };
        for (lane, kbps) in measured {
            if let Some(slot) = self.lanes.get_mut(&lane) {
                slot.estimator.set_bandwidth(kbps);
            }
        }
        self.outputs.push_back(progress);
        self.wake_bulk_lanes();
        Ok(())
    }

    pub(super) fn on_root(
        &mut self,
        object: ObjectId,
        root: [u8; 32],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if let Some(incoming) = self.incoming.get_mut(&object) {
            incoming.sender_root = Some(root);
        }
        self.try_finish_incoming(object, now_micros)
    }

    pub(super) fn on_done(&mut self, object: ObjectId, verified: bool) {
        if self.outgoing.remove(&object).is_some() {
            let outcome = if verified {
                ObjectOutcome::Verified
            } else {
                ObjectOutcome::Corrupt
            };
            self.finish(object, ObjectDirection::Outgoing, outcome);
        }
    }

    pub(super) fn finish(
        &mut self,
        object: ObjectId,
        direction: ObjectDirection,
        outcome: ObjectOutcome,
    ) {
        self.outputs.push_back(Output::ObjectFinished {
            object,
            direction,
            outcome,
        });
    }

    fn maybe_send_root(&mut self, object: ObjectId, now_micros: u64) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        if outgoing.root_sent || outgoing.state != OutgoingState::Sending {
            return Ok(());
        }
        let Some(root) = outgoing.root() else {
            return Ok(());
        };
        outgoing.root_sent = true;
        self.send_control(&ControlMessage::ObjectRoot { object, root }, now_micros)
    }

    fn try_finish_incoming(
        &mut self,
        object: ObjectId,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(verified) = self
            .incoming
            .get(&object)
            .and_then(|incoming| incoming.verdict())
        else {
            return Ok(());
        };
        self.incoming.remove(&object);
        self.flush_acks(now_micros)?;
        self.send_control(&ControlMessage::ObjectDone { object, verified }, now_micros)?;
        let outcome = if verified {
            ObjectOutcome::Verified
        } else {
            ObjectOutcome::Corrupt
        };
        self.finish(object, ObjectDirection::Incoming, outcome);
        Ok(())
    }

    /// Moves stalled chunks off lanes that have not started them.
    pub(super) fn service_stalls(&mut self, now_micros: u64) {
        let mut any = false;
        for (id, object) in &mut self.outgoing {
            for (index, lane) in object.scheduler.detect_stalls(now_micros) {
                any = true;
                if let Some(slot) = self.lanes.get_mut(&lane) {
                    slot.assigned.retain(|entry| *entry != (*id, index));
                }
            }
        }
        if any {
            self.wake_bulk_lanes();
        }
    }

    /// Runs each object's marginal-contribution probe.
    pub(super) fn service_probes(&mut self, now_micros: u64) {
        let mut changed = false;
        for (id, object) in &mut self.outgoing {
            if object.state != OutgoingState::Sending {
                continue;
            }
            let candidate = object.scheduler.weakest_working_lane();
            let delivered = object.scheduler.delivered_bytes();
            let taken_back = match object.probe.poll(now_micros, delivered, candidate) {
                ProbeAction::Wait => continue,
                ProbeAction::SuspendForMeasurement(lane) => {
                    (lane, object.scheduler.set_suspended(lane, true))
                }
                ProbeAction::Restore(lane) => (lane, object.scheduler.set_suspended(lane, false)),
                ProbeAction::Park(lane) => {
                    object.scheduler.set_parked(lane, true);
                    (lane, object.scheduler.set_suspended(lane, false))
                }
            };
            changed = true;
            let (lane, chunks) = taken_back;
            if let Some(slot) = self.lanes.get_mut(&lane) {
                slot.assigned
                    .retain(|(object_id, index)| *object_id != *id || !chunks.contains(index));
            }
        }
        if changed {
            self.wake_bulk_lanes();
        }
    }
}

fn request_load(
    object: &mut OutgoingObject,
    id: ObjectId,
    index: u32,
    outputs: &mut std::collections::VecDeque<Output>,
) {
    if object.loaded.contains_key(&index) || !object.loading.insert(index) {
        return;
    }
    let (Some(offset), Some(len)) = (
        object.layout.byte_offset(index),
        object.layout.len_at(index),
    ) else {
        return;
    };
    outputs.push_back(Output::LoadChunk {
        object: id,
        index,
        offset,
        len,
    });
}
