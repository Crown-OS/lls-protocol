use crate::MultipathError;
use crate::control::{ControlMessage, EndReason};
use crate::crypto::Role;
use crate::lane::OutgoingFrame;
use crate::object::{ObjectId, ObjectOffer};
use crate::route::{Route, TrafficClass};
use crate::session::incoming::IncomingObject;
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::{FrameKind, LaneId};

/// The most incoming objects this end holds, offered or accepted. Past this, offers are
/// declined, so a peer cannot fill memory with them.
const MAX_PENDING_OFFERS: usize = 256;
/// How many finished incoming objects keep their last message, to send again on request.
const FINISHED_MEMORY: usize = 256;

impl MultipathSession {
    /// Sends one of this layer's control messages on the lane that would deliver it first, or
    /// holds it until a lane attaches.
    pub(super) fn send_control(
        &mut self,
        message: &ControlMessage,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let bytes = message.to_bytes()?;
        let frame = OutgoingFrame::new(FrameKind::Control, TrafficClass::Control, &bytes);
        if frame.sealed_len() > crate::medium::MAX_STREAM_FRAME_LEN {
            return Err(MultipathError::FrameTooLong {
                len: frame.sealed_len(),
                max: crate::medium::MAX_STREAM_FRAME_LEN,
            });
        }
        if let Some(lane) = self.control_lane(&frame, now_micros) {
            self.enqueue(lane, frame);
        } else if !self.held_control.contains(&frame) {
            if self.held_bytes.saturating_add(frame.len()) > 4 * 1024 * 1024
                || self.held_control.len() >= 4096
            {
                return Err(MultipathError::Backpressure);
            }
            self.held_bytes += frame.len();
            self.held_control.push_back(frame);
        }
        Ok(())
    }

    fn control_lane(&mut self, frame: &OutgoingFrame, now_micros: u64) -> Option<LaneId> {
        let mut views = self.lane_views(TrafficClass::Control);
        views.retain(|v| v.profile.carries_control() && self.has_room(v.lane, frame));
        if views.iter().any(|v| v.profile.is_ordered()) {
            views.retain(|v| v.profile.is_ordered());
        }
        let (Route::One(lane) | Route::Two(lane, _)) = self.router.route(
            TrafficClass::Control,
            frame.sealed_len(),
            &views,
            now_micros,
        )?;
        Some(lane)
    }

    pub(super) fn drain_held(&mut self, now_micros: u64) {
        for _ in 0..self.held_control.len() {
            let Some(frame) = self.held_control.pop_front() else {
                break;
            };
            if let Some(lane) = self.control_lane(&frame, now_micros) {
                self.held_bytes -= frame.len();
                self.enqueue(lane, frame);
            } else {
                self.held_control.push_back(frame);
            }
        }
    }

    pub(super) fn on_control(
        &mut self,
        lane: LaneId,
        message: ControlMessage,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        match message {
            ControlMessage::LaneInvite {
                lane: invited,
                medium,
                endpoint,
            } => {
                if self.role == Role::Initiator {
                    return Err(MultipathError::NotInitiator);
                }
                if self.allocator.was_issued(invited) {
                    return Ok(());
                }
                self.allocator.adopt(invited)?;
                self.outputs.push_back(Output::LaneInvited {
                    lane: invited,
                    medium,
                    endpoint,
                });
            }
            ControlMessage::LaneRequest { medium, endpoint } => {
                self.outputs
                    .push_back(Output::LaneRequested { medium, endpoint });
            }
            ControlMessage::LaneClosing { lane: closing } => {
                if let Some(slot) = self.lanes.get_mut(&closing) {
                    slot.closing = true;
                }
                self.outputs.push_back(Output::PeerClosingLane(closing));
            }
            ControlMessage::Ping { nonce } => {
                self.send_on_lane(lane, &ControlMessage::Pong { nonce });
            }
            ControlMessage::Pong { nonce } => self.on_pong(lane, nonce, now_micros),
            ControlMessage::ObjectOffer(offer) => self.on_offer(offer, now_micros)?,
            ControlMessage::ObjectAccept {
                object,
                window_chunks,
                held_pages,
            } => self.on_accept(object, window_chunks, held_pages, now_micros)?,
            ControlMessage::ObjectHeld { object, page, bits } => {
                self.on_held_page(object, page, &bits, now_micros)?;
            }
            ControlMessage::ObjectDecline { object, reason } => {
                if self.outgoing.remove(&object).is_some() {
                    self.finish(
                        object,
                        ObjectDirection::Outgoing,
                        ObjectOutcome::Declined(reason),
                    );
                }
            }
            ControlMessage::ObjectCancel { object, reason } => {
                let direction = if object.is_initiators() == (self.role == Role::Initiator) {
                    ObjectDirection::Outgoing
                } else {
                    ObjectDirection::Incoming
                };
                let mut announced = match direction {
                    ObjectDirection::Outgoing => self.outgoing.remove(&object).is_some(),
                    ObjectDirection::Incoming => self.forget_incoming(object),
                };
                let ack = ControlMessage::ObjectCancelAck { object };
                if direction == ObjectDirection::Incoming {
                    // The cancellation may cross the original offer on a faster lane.
                    if !self.finished_incoming.contains_key(&object) {
                        self.remember_finished(object, ack.clone());
                    }
                    self.outputs.retain(|event| match event {
                        Output::PublishObject(id) if *id == object => false,
                        Output::ObjectOffered(offer) if offer.object == object => {
                            announced = false;
                            false
                        }
                        _ => true,
                    });
                }
                if announced {
                    self.finish(object, direction, ObjectOutcome::Cancelled(reason));
                }
                self.send_control_or_later(&ack, now_micros)?;
            }
            ControlMessage::ObjectCancelAck { object } => {
                self.cancellations.remove(&object);
            }
            ControlMessage::ObjectAck {
                object,
                sequence,
                deliveries,
                unstored_chunks,
            } => {
                self.on_ack(object, sequence, &deliveries, unstored_chunks, now_micros)?;
            }
            ControlMessage::ObjectRoot { object, root } => {
                if !self.replay_finished(object, now_micros)? {
                    self.on_root(object, root, now_micros)?;
                }
            }
            ControlMessage::ObjectDone { object, verified } => self.on_done(object, verified),
        }
        Ok(())
    }

    fn on_offer(&mut self, offer: ObjectOffer, now_micros: u64) -> Result<(), MultipathError> {
        let object = offer.object;
        if self.replay_finished(object, now_micros)? {
            return Ok(());
        }
        if let Some(incoming) = self.incoming.get(&object) {
            if incoming.is_receiving() {
                self.announce_accept(object, now_micros)?;
            }
            return Ok(());
        }
        offer.check()?;
        if object.is_initiators() == (self.role == Role::Initiator) {
            return Err(MultipathError::ForeignObjectId(object));
        }
        if self.incoming.len() >= MAX_PENDING_OFFERS {
            let reason = EndReason::Declined;
            return self.send_control_or_later(
                &ControlMessage::ObjectDecline { object, reason },
                now_micros,
            );
        }
        let layout = offer.layout()?;
        self.incoming
            .insert(object, IncomingObject::new(offer.clone(), layout));
        self.outputs.push_back(Output::ObjectOffered(offer));
        Ok(())
    }

    /// Sends again the last message of an object this end has already finished, because the
    /// peer asks as if it never arrived. Returns whether there was one.
    pub(super) fn replay_finished(
        &mut self,
        object: ObjectId,
        now_micros: u64,
    ) -> Result<bool, MultipathError> {
        let Some(message) = self.finished_incoming.get(&object).cloned() else {
            return Ok(false);
        };
        self.send_control_or_later(&message, now_micros)?;
        Ok(true)
    }

    pub(super) fn remember_finished(&mut self, object: ObjectId, message: ControlMessage) {
        self.finished_incoming.insert(object, message);
        while self.finished_incoming.len() > FINISHED_MEMORY {
            self.finished_incoming.pop_first();
        }
    }
}

#[cfg(test)]
mod tests;
