use crate::MultipathError;
use crate::control::{ControlMessage, EndReason};
use crate::crypto::Role;
use crate::lane::OutgoingFrame;
use crate::object::{ObjectId, ObjectOffer};
use crate::route::{Route, TrafficClass};
use crate::session::incoming::IncomingObject;
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::{FrameKind, LaneId};

/// The most objects this end holds before it answers their offers, so a peer cannot fill
/// memory with offers.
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
        let mut views = self.lane_views(TrafficClass::Control);
        // This layer's control has no retransmission of its own for most messages, so an
        // ordered lane, which cannot lose a frame, wins over a faster datagram lane.
        if views.iter().any(|view| view.profile.is_ordered()) {
            views.retain(|view| view.profile.is_ordered());
        }
        match self.router.route(
            TrafficClass::Control,
            frame.sealed_len(),
            &views,
            now_micros,
        ) {
            Some(Route::One(lane) | Route::Two(lane, _)) => self.enqueue(lane, frame),
            None => self.held_control.push_back(bytes),
        }
        Ok(())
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
            ControlMessage::ObjectAccept { object, held } => {
                self.on_accept(object, held.as_deref(), now_micros)?;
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
                if self.outgoing.remove(&object).is_some() {
                    self.finish(
                        object,
                        ObjectDirection::Outgoing,
                        ObjectOutcome::Cancelled(reason),
                    );
                }
                if self.incoming.remove(&object).is_some() {
                    self.finish(
                        object,
                        ObjectDirection::Incoming,
                        ObjectOutcome::Cancelled(reason),
                    );
                }
            }
            ControlMessage::ObjectAck { object, deliveries } => {
                self.on_ack(object, &deliveries, now_micros)?;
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
            if incoming.accepted {
                let held = Some(incoming.bitmap.to_bytes());
                self.send_control(&ControlMessage::ObjectAccept { object, held }, now_micros)?;
            }
            return Ok(());
        }
        offer.check()?;
        if object.is_initiators() == (self.role == Role::Initiator) {
            return Err(MultipathError::ForeignObjectId(object));
        }
        if self.incoming.len() >= MAX_PENDING_OFFERS {
            let reason = EndReason::Declined;
            return self.send_control(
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
        self.send_control(&message, now_micros)?;
        Ok(true)
    }

    pub(super) fn remember_finished(&mut self, object: ObjectId, message: ControlMessage) {
        self.finished_incoming.insert(object, message);
        while self.finished_incoming.len() > FINISHED_MEMORY {
            self.finished_incoming.pop_first();
        }
    }
}
