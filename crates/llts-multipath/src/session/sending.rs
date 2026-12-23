use std::collections::BTreeSet;
use std::sync::Arc;

use crate::MultipathError;
use crate::control::{ControlMessage, Delivery, EndReason};
use crate::object::{
    ChunkBitmap, ChunkLayout, MAX_METADATA_LEN, ObjectId, ObjectOffer, chunk_digest,
};
use crate::route::TrafficClass;
use crate::schedule::ChunkScheduler;
use crate::session::lane_slot::{QueuedAttempt, SliceCursor};
use crate::session::outgoing::{AcceptTerms, HeldCollection, OutgoingObject, OutgoingState};
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::{FrameHeader, FrameKind, LaneId, SliceHeader, TAG_LEN};

impl MultipathSession {
    /// Offers an object of `total_len` bytes. `metadata` is the application's description of
    /// it, opaque here. `root` is its BLAKE3 hash if already known.
    ///
    /// Nothing is read until the peer accepts: there is no pre-pass over the object. Each chunk
    /// is hashed as it is read for sending, and the root follows once every chunk has been read.
    /// With a `root`, the session also checks the bytes it reads against it, and ends the object
    /// with [`EndReason::SourceChanged`] when they differ.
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
        let next_object = self
            .next_object
            .checked_add(2)
            .ok_or(MultipathError::ObjectIdsExhausted)?;
        let offer = ObjectOffer {
            object,
            total_len,
            chunk_len: layout.chunk_len(),
            root,
            metadata,
        };
        self.send_control(&ControlMessage::ObjectOffer(offer.clone()), now_micros)?;
        self.next_object = next_object;
        self.outgoing
            .insert(object, OutgoingObject::new(offer, layout, now_micros));
        Ok(object)
    }

    /// Hands over bytes asked for by [`Output::LoadChunk`].
    ///
    /// A load nobody waits for any more is ignored: the object ended, or another copy of the
    /// chunk was acknowledged first. Pass an `Arc<[u8]>` to hand the bytes over without a copy.
    pub fn chunk_loaded(
        &mut self,
        object: ObjectId,
        index: u32,
        bytes: impl Into<Arc<[u8]>>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let bytes = bytes.into();
        let Some(outgoing) = self.outgoing.get(&object).filter(|outgoing| {
            outgoing.loading.contains(&index) || outgoing.rehashing.contains(&index)
        }) else {
            return Ok(());
        };
        let digest = chunk_digest(&outgoing.layout, index, &bytes);
        self.take_load(object, index, bytes, digest, now_micros)
    }

    /// The same as [`Self::chunk_loaded`], for a runtime that hashes chunks on a worker thread
    /// with [`chunk_digest`](crate::object::chunk_digest).
    pub fn chunk_loaded_hashed(
        &mut self,
        object: ObjectId,
        index: u32,
        bytes: impl Into<Arc<[u8]>>,
        digest: [u8; 32],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        self.take_load(object, index, bytes.into(), Ok(digest), now_micros)
    }

    /// Reports that an [`Output::LoadChunk`] could not be read. The object ends on both ends
    /// with [`EndReason::SourceFailed`].
    pub fn chunk_load_failed(
        &mut self,
        object: ObjectId,
        index: u32,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let waited_for = self.outgoing.get(&object).is_some_and(|outgoing| {
            outgoing.loading.contains(&index) || outgoing.rehashing.contains(&index)
        });
        if waited_for {
            self.abort_outgoing(object, EndReason::SourceFailed, now_micros)?;
        }
        Ok(())
    }

    fn take_load(
        &mut self,
        object: ObjectId,
        index: u32,
        bytes: Arc<[u8]>,
        digest: Result<[u8; 32], MultipathError>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        let for_sending = outgoing.loading.remove(&index);
        let for_rehash = outgoing.rehashing.remove(&index);
        if !for_sending && !for_rehash {
            return Ok(());
        }
        let expected = outgoing.layout.len_at(index).unwrap_or_default();
        let digest = match digest {
            Ok(digest) if bytes.len() == expected as usize => digest,
            Ok(_) => {
                self.abort_outgoing(object, EndReason::SourceFailed, now_micros)?;
                return Err(MultipathError::ChunkLengthMismatch {
                    index,
                    expected,
                    actual: bytes.len(),
                });
            }
            Err(error) => {
                self.abort_outgoing(object, EndReason::SourceFailed, now_micros)?;
                return Err(error);
            }
        };
        outgoing.record_digest(index, digest);
        if for_sending && !outgoing.scheduler.bitmap().contains(index) {
            outgoing.loaded.insert(index, bytes);
        }
        if for_rehash {
            self.pump_rehash(object);
        }
        self.maybe_send_root(object, now_micros)?;
        self.wake_bulk_lanes();
        Ok(())
    }

    /// Asks for the held chunks the root still needs, a few at a time. The bytes are hashed
    /// and dropped: the receiver already has them.
    fn pump_rehash(&mut self, object: ObjectId) {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return;
        };
        while outgoing.rehashing.len() < OutgoingObject::MAX_REHASH_LOADS
            && outgoing.rehash_next < outgoing.layout.count()
        {
            let index = outgoing.rehash_next;
            outgoing.rehash_next += 1;
            let needs_digest = outgoing
                .digests
                .get(index as usize)
                .is_some_and(Option::is_none);
            if outgoing.scheduler.bitmap().contains(index)
                && needs_digest
                && !outgoing.loading.contains(&index)
                && let Some(load) = load_request(&outgoing.layout, object, index)
            {
                outgoing.rehashing.insert(index);
                self.outputs.push_back(load);
            }
        }
    }

    /// Makes sure `lane` has a chunk to slice, if it should have one. Returns whether it has.
    pub(super) fn prepare_bulk(&mut self, lane: LaneId, now_micros: u64) -> bool {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return false;
        };
        if !slot.profile.carries_bulk()
            || slot.closing
            || slot.bulk_deadline.is_some_and(|at| at > now_micros)
        {
            return false;
        }
        if let Some(cursor) = &slot.sending {
            let live = self.outgoing.get(&cursor.object).is_some_and(|object| {
                object.is_sending() && object.scheduler.is_live(cursor.chunk, lane, cursor.attempt)
            });
            if live {
                return true;
            }
            slot.sending = None;
        }
        if self.sync_bulk_lanes(now_micros) {
            self.wake_bulk_lanes();
        }
        self.top_up_assignments(lane, now_micros);
        self.start_next_chunk(lane)
    }

    /// Pulls work for `lane` from every sending object, smallest remainder first.
    ///
    /// Serving the object with the least left first minimises the mean time objects take
    /// (shortest remaining processing time): a contact photo does not wait behind a video file.
    /// Each object sees the bytes the others already have on the lane, so the lane's in-flight
    /// limit holds over all of them together.
    fn top_up_assignments(&mut self, lane: LaneId, now_micros: u64) {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return;
        };
        let ahead = slot.outbox.bytes_ahead_of(TrafficClass::Data) as u64;
        let mut order: Vec<(u64, ObjectId)> = self
            .outgoing
            .iter()
            .filter(|(_, object)| object.is_sending())
            .map(|(id, object)| (object.scheduler.remaining_bytes(), *id))
            .collect();
        order.sort_unstable();
        let mut lane_bulk: u64 = self
            .outgoing
            .values()
            .map(|object| object.scheduler.lane_bulk_bytes(lane))
            .sum();
        for (_, id) in order {
            let Some(object) = self.outgoing.get_mut(&id) else {
                continue;
            };
            let own = object.scheduler.lane_bulk_bytes(lane);
            object
                .scheduler
                .set_lane_load(lane, ahead, lane_bulk.saturating_sub(own));
            while let Some(assignment) = object.scheduler.next_assignment(lane, now_micros) {
                lane_bulk = lane_bulk.saturating_add(u64::from(assignment.len));
                slot.assigned.push_back(QueuedAttempt {
                    object: id,
                    chunk: assignment.index,
                    attempt: assignment.attempt,
                });
                let wanted = !object.loaded.contains_key(&assignment.index)
                    && object.loading.insert(assignment.index);
                if wanted && let Some(load) = load_request(&object.layout, id, assignment.index) {
                    self.outputs.push_back(load);
                }
            }
        }
    }

    /// Starts the loaded chunk of the object with the least left, dropping attempts the
    /// scheduler took back. Within one object, chunks go in the order they were assigned.
    fn start_next_chunk(&mut self, lane: LaneId) -> bool {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return false;
        };
        let outgoing = &self.outgoing;
        slot.assigned.retain(|queued| {
            outgoing.get(&queued.object).is_some_and(|object| {
                object.is_sending() && object.scheduler.is_live(queued.chunk, lane, queued.attempt)
            })
        });
        let ready = slot
            .assigned
            .iter()
            .enumerate()
            .filter_map(|(position, queued)| {
                let object = outgoing.get(&queued.object)?;
                object
                    .loaded
                    .contains_key(&queued.chunk)
                    .then(|| (object.scheduler.remaining_bytes(), position))
            })
            .min()
            .map(|(_, position)| position);
        let Some(queued) = ready.and_then(|position| slot.assigned.remove(position)) else {
            return false;
        };
        let Some(object) = outgoing.get(&queued.object) else {
            return false;
        };
        let (Some(data), Some(Some(digest))) = (
            object.loaded.get(&queued.chunk),
            object.digests.get(queued.chunk as usize),
        ) else {
            return false;
        };
        slot.sending = Some(SliceCursor {
            object: queued.object,
            chunk: queued.chunk,
            attempt: queued.attempt,
            offset: 0,
            digest: *digest,
            data: Arc::clone(data),
        });
        true
    }

    /// Seals the next slice of the chunk `lane` is sending. The first slice starts the
    /// attempt's clock: until then the chunk only waited in this end's queue.
    pub(super) fn next_slice(
        &mut self,
        lane: LaneId,
        now_micros: u64,
    ) -> Result<Option<Vec<u8>>, MultipathError> {
        let target = self.tuning.slice_target_micros;
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return Ok(None);
        };
        let slice_len = slot.slice_len(target);
        let Some(cursor) = slot.sending.as_mut() else {
            return Ok(None);
        };
        let start = cursor.offset;
        if start == 0
            && let Some(object) = self.outgoing.get_mut(&cursor.object)
        {
            object
                .scheduler
                .attempt_started(cursor.chunk, lane, cursor.attempt, now_micros);
        }
        let end = start.saturating_add(slice_len).min(cursor.data.len());
        let header = SliceHeader {
            object: cursor.object,
            chunk: cursor.chunk,
            attempt: cursor.attempt,
            offset: u32::try_from(start).unwrap_or(u32::MAX),
            digest: (start == 0).then_some(cursor.digest),
        };
        let payload = cursor.data.get(start..end).unwrap_or_default();
        let mut frame =
            Vec::with_capacity(FrameHeader::LEN + header.encoded_len() + payload.len() + TAG_LEN);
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
        if let Some(rate) = slot.bulk_limit_kbps {
            let micros = (frame.len() as u64 * 8000).div_ceil(u64::from(rate.max(1)));
            slot.bulk_deadline = Some(now_micros.saturating_add(micros));
        }
        Ok(Some(frame))
    }

    pub(super) fn on_accept(
        &mut self,
        object: ObjectId,
        window_chunks: u32,
        held_pages: u32,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        let terms = AcceptTerms {
            window_chunks,
            held_pages,
        };
        match &mut outgoing.state {
            OutgoingState::Offered => {
                outgoing.state = OutgoingState::Collecting(HeldCollection {
                    held: ChunkBitmap::new(outgoing.layout.count()),
                    pages: BTreeSet::new(),
                    accept: Some(terms),
                });
            }
            OutgoingState::Collecting(collection) if collection.accept.is_none() => {
                collection.accept = Some(terms);
            }
            OutgoingState::Collecting(_) | OutgoingState::Sending => return Ok(()),
        }
        self.finish_collecting(object, now_micros)
    }

    pub(super) fn on_held_page(
        &mut self,
        object: ObjectId,
        page: u32,
        bits: &[u8],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        if outgoing.state == OutgoingState::Offered {
            outgoing.state = OutgoingState::Collecting(HeldCollection {
                held: ChunkBitmap::new(outgoing.layout.count()),
                pages: BTreeSet::new(),
                accept: None,
            });
        }
        let OutgoingState::Collecting(collection) = &mut outgoing.state else {
            return Ok(());
        };
        if collection.pages.contains(&page) || collection.held.merge_page(page, bits).is_err() {
            return Ok(());
        }
        collection.pages.insert(page);
        outgoing.next_resend_micros =
            Some(now_micros.saturating_add(OutgoingObject::RESEND_MICROS));
        self.finish_collecting(object, now_micros)
    }

    /// Starts sending once the accept and every held page it announced are in. An accept that
    /// announces more pages than the object has can never complete, so it ends the object.
    fn finish_collecting(
        &mut self,
        object: ObjectId,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        let OutgoingState::Collecting(collection) = &mut outgoing.state else {
            return Ok(());
        };
        if collection
            .accept
            .is_some_and(|terms| terms.held_pages > collection.held.page_count())
        {
            return self.abort_outgoing(object, EndReason::Corrupt, now_micros);
        }
        let Some(terms) = collection.complete_terms() else {
            return Ok(());
        };
        let resumed = terms.held_pages > 0;
        if resumed {
            let held = std::mem::replace(&mut collection.held, ChunkBitmap::new(0));
            outgoing.scheduler = ChunkScheduler::resuming(outgoing.layout, held);
        }
        outgoing.scheduler.set_window(terms.window_chunks);
        self.start_sending(object, resumed, now_micros)
    }

    /// Starts sending once the receiver's held chunks are known. `resumed` says the receiver
    /// held some, so their digests must be read again for the root.
    fn start_sending(
        &mut self,
        object: ObjectId,
        resumed: bool,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let max_inflight = self.tuning.max_inflight_per_lane;
        let max_bulk_lanes = self.tuning.max_bulk_lanes;
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        outgoing.state = OutgoingState::Sending;
        outgoing.scheduler.set_max_inflight_per_lane(max_inflight);
        outgoing.scheduler.set_max_bulk_lanes(max_bulk_lanes);
        outgoing.next_resend_micros = outgoing
            .scheduler
            .is_complete()
            .then_some(now_micros.saturating_add(OutgoingObject::RESEND_MICROS));
        self.sync_bulk_lanes(now_micros);
        if resumed {
            self.pump_rehash(object);
        }
        self.maybe_send_root(object, now_micros)?;
        self.wake_bulk_lanes();
        Ok(())
    }

    pub(super) fn on_ack(
        &mut self,
        object: ObjectId,
        sequence: u32,
        deliveries: &[Delivery],
        unstored_chunks: u32,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if !self.outgoing.contains_key(&object) && self.is_own_object(object) {
            return self.cancel_unknown(object, now_micros);
        }
        let Some(outgoing) = self
            .outgoing
            .get_mut(&object)
            .filter(|outgoing| outgoing.is_sending())
        else {
            return Ok(());
        };
        if sequence > outgoing.last_ack_sequence {
            outgoing.last_ack_sequence = sequence;
            outgoing.scheduler.set_unstored(unstored_chunks);
        }
        let mut lanes = BTreeSet::new();
        for delivery in deliveries {
            outgoing.scheduler.on_delivered(
                delivery.chunk,
                delivery.lane,
                delivery.attempt,
                now_micros,
            );
            outgoing.loaded.remove(&delivery.chunk);
            lanes.insert(delivery.lane);
        }
        if outgoing.scheduler.is_complete() && outgoing.next_resend_micros.is_none() {
            outgoing.next_resend_micros =
                Some(now_micros.saturating_add(OutgoingObject::RESEND_MICROS));
        }
        self.outputs.push_back(Output::ObjectProgress {
            object,
            direction: ObjectDirection::Outgoing,
            delivered_bytes: outgoing.scheduler.delivered_bytes(),
            total_bytes: outgoing.layout.total_len(),
        });
        for lane in lanes {
            self.share_estimate(object, lane);
        }
        self.wake_bulk_lanes();
        Ok(())
    }

    /// Takes the receiver's verdict, in any state: a receiver that resumed every chunk can
    /// finish before this end hears its accept.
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

    fn maybe_send_root(&mut self, object: ObjectId, now_micros: u64) -> Result<(), MultipathError> {
        let Some(outgoing) = self.outgoing.get_mut(&object) else {
            return Ok(());
        };
        let Some(root) = outgoing.root.filter(|_| outgoing.is_sending()) else {
            return Ok(());
        };
        if outgoing.offer.root.is_some_and(|promised| promised != root) {
            return self.abort_outgoing(object, EndReason::SourceChanged, now_micros);
        }
        if std::mem::replace(&mut outgoing.root_sent, true) {
            return Ok(());
        }
        self.send_control_or_later(&ControlMessage::ObjectRoot { object, root }, now_micros)
    }
}

fn load_request(layout: &ChunkLayout, object: ObjectId, index: u32) -> Option<Output> {
    Some(Output::LoadChunk {
        object,
        index,
        offset: layout.byte_offset(index)?,
        len: layout.len_at(index)?,
    })
}
