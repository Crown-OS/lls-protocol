use std::collections::BTreeMap;

use crate::MultipathError;
use crate::control::{ControlMessage, Delivery, EndReason};
use crate::object::{ChunkLayout, ObjectId, ResumeState, chunk_digest};
use crate::session::incoming::{IncomingPhase, PartialChunk};
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::{LaneId, SliceHeader};

/// Claimed chunks read back from storage at once while a resume is checked.
const MAX_CHECK_READS: usize = 4;
/// Spare chunk buffers kept for incoming copies.
const MAX_SPARE_BUFFERS: usize = 8;
/// Complete copies that may fail their digest before the object ends as corrupt. The lanes
/// are authenticated, so a bad copy means the sender read or hashed its source wrongly, and
/// sending the chunk again does not help.
const MAX_BAD_COPIES: u32 = 4;

impl MultipathSession {
    /// Accepts an offered object, continuing from `resume` if an earlier attempt left one.
    ///
    /// The chunks `resume` claims are read back first, through [`Output::ReadStoredChunk`].
    /// Only those that still match their digest count as held, so a file that changed on disk
    /// since the last attempt costs a resend, not a corrupt object.
    pub fn accept_object(
        &mut self,
        object: ObjectId,
        resume: Option<&ResumeState>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let window_bytes = self.tuning.receive_window_bytes;
        let incoming = self
            .incoming
            .get_mut(&object)
            .ok_or(MultipathError::UnknownObject(object))?;
        if !matches!(incoming.phase, IncomingPhase::Offered) {
            return Ok(());
        }
        incoming.accept(resume, window_chunks(window_bytes, &incoming.layout));
        if incoming.is_receiving() {
            self.announce_accept(object, now_micros)
        } else {
            self.pump_checks(object, now_micros)
        }
    }

    /// Wait for the runtime to publish verified bytes before reporting success to the peer.
    pub fn accept_for_publication(
        &mut self,
        object: ObjectId,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let incoming = self
            .incoming
            .get_mut(&object)
            .ok_or(MultipathError::UnknownObject(object))?;
        if matches!(incoming.phase, IncomingPhase::Offered) {
            incoming.requires_publish = true;
        }
        self.accept_object(object, None, now_micros)
    }

    pub fn decline_object(
        &mut self,
        object: ObjectId,
        reason: EndReason,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if !self.forget_incoming(object) {
            return Err(MultipathError::UnknownObject(object));
        }
        let decline = ControlMessage::ObjectDecline { object, reason };
        self.send_control_or_later(&decline, now_micros)?;
        self.remember_finished(object, decline);
        Ok(())
    }

    /// What to persist so an incoming object can continue later. `None` until the held chunks
    /// of an earlier attempt are checked.
    pub fn resume_state(&self, object: ObjectId) -> Option<ResumeState> {
        self.incoming.get(&object)?.resume_state()
    }

    /// Hands over the bytes an [`Output::ReadStoredChunk`] asked for.
    pub fn stored_chunk_read(
        &mut self,
        object: ObjectId,
        index: u32,
        bytes: &[u8],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(incoming) = self.incoming.get_mut(&object) else {
            return Ok(());
        };
        let digest = chunk_digest(&incoming.layout, index, bytes).ok();
        if incoming.checked(index, digest) {
            self.pump_checks(object, now_micros)?;
        }
        Ok(())
    }

    /// Reports that an [`Output::ReadStoredChunk`] could not be read. The chunk is sent again.
    pub fn stored_chunk_missing(
        &mut self,
        object: ObjectId,
        index: u32,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(incoming) = self.incoming.get_mut(&object) else {
            return Ok(());
        };
        if incoming.checked(index, None) {
            self.pump_checks(object, now_micros)?;
        }
        Ok(())
    }

    /// Asks for the next claimed chunks, and tells the sender what is held once all are in.
    fn pump_checks(&mut self, object: ObjectId, now_micros: u64) -> Result<(), MultipathError> {
        let Some(incoming) = self.incoming.get_mut(&object) else {
            return Ok(());
        };
        let IncomingPhase::Checking(check) = &mut incoming.phase else {
            return Ok(());
        };
        let count = incoming.layout.count();
        while check.reading.len() < MAX_CHECK_READS && check.next < count {
            let index = check.next;
            check.next += 1;
            if !check.claimed.contains(index) {
                continue;
            }
            let (Some(offset), Some(len)) = (
                incoming.layout.byte_offset(index),
                incoming.layout.len_at(index),
            ) else {
                continue;
            };
            check.reading.insert(index);
            self.outputs.push_back(Output::ReadStoredChunk {
                object,
                index,
                offset,
                len,
            });
        }
        if check.next < count || !check.reading.is_empty() {
            return Ok(());
        }
        incoming.phase = IncomingPhase::Receiving;
        self.outputs.push_back(Output::ObjectProgress {
            object,
            direction: ObjectDirection::Incoming,
            delivered_bytes: incoming.delivered_bytes,
            total_bytes: incoming.layout.total_len(),
        });
        self.announce_accept(object, now_micros)
    }

    /// Sends the accept and the pages of held chunks. Sent again whenever the offer comes
    /// again, so a lost page costs one resend interval.
    pub(super) fn announce_accept(
        &mut self,
        object: ObjectId,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(incoming) = self.incoming.get_mut(&object) else {
            return Ok(());
        };
        incoming.credit_due_micros = Some(now_micros.saturating_add(CREDIT_RESEND_MICROS));
        let pages: Vec<(u32, Vec<u8>)> = (0..incoming.bitmap.page_count())
            .filter_map(|page| incoming.bitmap.page(page).map(|bits| (page, bits)))
            .collect();
        let accept = ControlMessage::ObjectAccept {
            object,
            window_chunks: incoming.window_chunks,
            held_pages: u32::try_from(pages.len()).unwrap_or(u32::MAX),
        };
        self.send_control_or_later(&accept, now_micros)?;
        for (page, bits) in pages {
            let held = ControlMessage::ObjectHeld { object, page, bits };
            self.send_control_or_later(&held, now_micros)?;
        }
        self.try_finish_incoming(object, now_micros)
    }

    pub(super) fn on_slice(
        &mut self,
        lane: LaneId,
        body: &[u8],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let (header, payload) = SliceHeader::parse(body)?;
        let first_slice = header.digest.is_some();
        if first_slice {
            // A lane sends one chunk at a time, whatever its object, so a new chunk on a lane
            // ends any copy it left unfinished. This keeps one partial copy for each lane.
            for incoming in self.incoming.values_mut() {
                incoming
                    .partial
                    .retain(|(_, copy_lane), _| *copy_lane != lane);
            }
        }
        let Some(incoming) = self.incoming.get_mut(&header.object) else {
            if first_slice
                && !self.is_own_object(header.object)
                && !self.replay_finished(header.object, now_micros)?
            {
                self.cancel_unknown(header.object, now_micros)?;
            }
            return Ok(());
        };
        if !incoming.is_receiving() {
            return Ok(());
        }
        incoming.layout.check_index(header.chunk)?;
        incoming.credit_due_micros = Some(now_micros.saturating_add(CREDIT_RESEND_MICROS));
        if incoming.storing.contains_key(&header.chunk) || incoming.bitmap.contains(header.chunk) {
            incoming.drop_copies_of(header.chunk);
            if first_slice {
                // The sender still thinks this chunk is missing: the first ack went down with
                // a lane. Acknowledge it again, without an attempt to time.
                let delivery = Delivery {
                    chunk: header.chunk,
                    lane,
                    attempt: None,
                };
                return self.queue_ack(header.object, Some(delivery), now_micros);
            }
            return Ok(());
        }
        let expected = incoming.layout.len_at(header.chunk).unwrap_or_default() as usize;
        let key = (header.chunk, lane);
        if let Some(digest) = header.digest {
            // The sender keeps at most the window out, and a chunk waiting for storage is
            // still out, so a sender that keeps to it never meets this limit.
            if incoming.storing.len() >= incoming.window_chunks as usize {
                return Ok(());
            }
            let mut bytes = self
                .spare_buffers
                .pop()
                .filter(|spare| spare.capacity() >= expected)
                .unwrap_or_else(|| Vec::with_capacity(expected));
            bytes.clear();
            incoming.partial.insert(
                key,
                PartialChunk {
                    attempt: header.attempt,
                    digest,
                    bytes,
                },
            );
        }
        let Some(copy) = incoming.partial.get_mut(&key) else {
            return Ok(());
        };
        let fits = copy.attempt == header.attempt
            && copy.bytes.len() == header.offset as usize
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
        let delivery = Delivery {
            chunk: header.chunk,
            lane,
            attempt: Some(header.attempt),
        };
        if incoming.requires_publish {
            // The disk worker checks the digest. A copy that fails there ends the object, so
            // acknowledging it as landed now never stops a resend that was needed.
            incoming.drop_copies_of(header.chunk);
            incoming.storing.insert(header.chunk, copy.digest);
            self.outputs.push_back(Output::VerifyAndStore {
                object: header.object,
                index: header.chunk,
                offset: incoming
                    .layout
                    .byte_offset(header.chunk)
                    .unwrap_or_default(),
                layout: incoming.layout,
                expected: copy.digest,
                bytes: copy.bytes,
            });
            return self.queue_ack(header.object, Some(delivery), now_micros);
        }
        let digest = chunk_digest(&incoming.layout, header.chunk, &copy.bytes)?;
        if digest != copy.digest {
            incoming.bad_copies += 1;
            let corrupt = incoming.bad_copies >= MAX_BAD_COPIES;
            self.recycle_buffer(copy.bytes);
            if corrupt {
                return self.abort_incoming(header.object, EndReason::Corrupt, now_micros);
            }
            return Ok(());
        }
        incoming.drop_copies_of(header.chunk);
        incoming.storing.insert(header.chunk, digest);
        let offset = incoming
            .layout
            .byte_offset(header.chunk)
            .unwrap_or_default();
        self.outputs.push_back(Output::StoreChunk {
            object: header.object,
            index: header.chunk,
            offset,
            bytes: copy.bytes,
        });
        self.queue_ack(header.object, Some(delivery), now_micros)
    }

    /// Reports that the bytes of an [`Output::StoreChunk`] are written. Only then does the
    /// chunk count as held: the resume state includes it, the verdict can use it, and the
    /// sender gets its window credit back.
    pub fn chunk_stored(
        &mut self,
        object: ObjectId,
        index: u32,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(incoming) = self.incoming.get_mut(&object) else {
            return Ok(());
        };
        let Some(digest) = incoming.storing.remove(&index) else {
            return Ok(());
        };
        incoming.bitmap.insert(index);
        if let Some(slot) = incoming.digests.get_mut(index as usize) {
            *slot = digest;
        }
        let len = incoming.layout.len_at(index).unwrap_or_default();
        incoming.delivered_bytes = incoming.delivered_bytes.saturating_add(u64::from(len));
        self.outputs.push_back(Output::ObjectProgress {
            object,
            direction: ObjectDirection::Incoming,
            delivered_bytes: incoming.delivered_bytes,
            total_bytes: incoming.layout.total_len(),
        });
        self.queue_ack(object, None, now_micros)?;
        self.try_finish_incoming(object, now_micros)
    }

    /// Reports that an [`Output::StoreChunk`] could not be written. The object ends on both
    /// ends with [`EndReason::StorageFailed`].
    pub fn chunk_store_failed(
        &mut self,
        object: ObjectId,
        index: u32,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let storing = self
            .incoming
            .get(&object)
            .is_some_and(|incoming| incoming.storing.contains_key(&index));
        if storing {
            self.abort_incoming(object, EndReason::StorageFailed, now_micros)?;
        }
        Ok(())
    }

    /// Gives back a buffer from [`Output::StoreChunk`] once it is written, so the next chunk
    /// does not allocate.
    pub fn recycle_buffer(&mut self, buffer: Vec<u8>) {
        if self.spare_buffers.len() < MAX_SPARE_BUFFERS
            && buffer.capacity() >= ChunkLayout::MIN_CHUNK_LEN as usize
        {
            self.spare_buffers.push(buffer);
        }
    }

    /// Queues an acknowledgement for `object`, with a delivery or only to return credit.
    fn queue_ack(
        &mut self,
        object: ObjectId,
        delivery: Option<Delivery>,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let pending = self.pending_acks.entry(object).or_default();
        pending.extend(delivery);
        if pending.len() >= self.tuning.ack_batch {
            return self.flush_acks(now_micros);
        }
        if self.ack_due_micros.is_none() {
            self.ack_due_micros = Some(now_micros.saturating_add(self.tuning.ack_delay_micros));
        }
        Ok(())
    }

    /// Sends the credit again for every object that has had no slice for a while.
    pub(super) fn refresh_credit(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        let due: Vec<ObjectId> = self
            .incoming
            .iter_mut()
            .filter(|(_, incoming)| incoming.is_receiving())
            .filter(|(_, incoming)| {
                incoming
                    .credit_due_micros
                    .is_some_and(|at| at <= now_micros)
            })
            .map(|(object, incoming)| {
                incoming.credit_due_micros = Some(now_micros.saturating_add(CREDIT_RESEND_MICROS));
                *object
            })
            .collect();
        for object in due {
            self.queue_ack(object, None, now_micros)?;
        }
        Ok(())
    }

    /// Sends every waiting acknowledgement. Those the control queue has no room for wait for
    /// the next flush.
    pub(super) fn flush_acks(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        self.ack_due_micros = None;
        let mut unsent = BTreeMap::new();
        for (object, deliveries) in std::mem::take(&mut self.pending_acks) {
            if !unsent.is_empty() {
                unsent.insert(object, deliveries);
                continue;
            }
            let (sequence, unstored) = self.incoming.get_mut(&object).map_or((0, 0), |incoming| {
                incoming.acks_sent = incoming.acks_sent.wrapping_add(1).max(1);
                (incoming.acks_sent, incoming.storing.len())
            });
            let ack = ControlMessage::ObjectAck {
                object,
                sequence,
                deliveries,
                unstored_chunks: u32::try_from(unstored).unwrap_or(u32::MAX),
            };
            match self.send_control(&ack, now_micros) {
                Ok(()) => {}
                Err(MultipathError::Backpressure) => {
                    if let ControlMessage::ObjectAck {
                        object, deliveries, ..
                    } = ack
                    {
                        unsent.insert(object, deliveries);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if !unsent.is_empty() {
            self.pending_acks = unsent;
            self.ack_due_micros = Some(now_micros.saturating_add(self.tuning.ack_delay_micros));
        }
        Ok(())
    }

    /// Takes the sender's root. A root for an object this end no longer knows ends it on the
    /// sender: the verdict went out long ago and was lost, and is not remembered any more.
    pub(super) fn on_root(
        &mut self,
        object: ObjectId,
        root: [u8; 32],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let Some(incoming) = self.incoming.get_mut(&object) else {
            return self.cancel_unknown(object, now_micros);
        };
        incoming.sender_root.get_or_insert(root);
        self.try_finish_incoming(object, now_micros)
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
        if verified
            && let Some(incoming) = self.incoming.get_mut(&object)
            && incoming.requires_publish
        {
            incoming.phase = IncomingPhase::Publishing;
            self.outputs.push_back(Output::PublishObject(object));
            return Ok(());
        }
        self.send_verdict(object, verified, now_micros)
    }

    pub fn object_published(
        &mut self,
        object: ObjectId,
        published: bool,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if !self
            .incoming
            .get(&object)
            .is_some_and(|state| matches!(state.phase, IncomingPhase::Publishing))
        {
            return Ok(());
        }
        if published {
            self.send_verdict(object, true, now_micros)
        } else {
            self.abort_incoming(object, EndReason::StorageFailed, now_micros)
        }
    }

    fn send_verdict(
        &mut self,
        object: ObjectId,
        verified: bool,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        self.incoming.remove(&object);
        self.flush_acks(now_micros)?;
        let done = ControlMessage::ObjectDone { object, verified };
        self.send_control_or_later(&done, now_micros)?;
        self.remember_finished(object, done);
        let outcome = if verified {
            ObjectOutcome::Verified
        } else {
            ObjectOutcome::Corrupt
        };
        self.finish(object, ObjectDirection::Incoming, outcome);
        Ok(())
    }
}

/// How long a receiving object goes without a slice before its credit is sent again.
const CREDIT_RESEND_MICROS: u64 = 1_000_000;

/// The receive credit for one object: what `window_bytes` holds, and never less than two
/// chunks, so a lane always has the next chunk ready.
fn window_chunks(window_bytes: u64, layout: &ChunkLayout) -> u32 {
    let chunks = window_bytes / u64::from(layout.chunk_len().max(1));
    u32::try_from(chunks).unwrap_or(u32::MAX).max(2)
}
