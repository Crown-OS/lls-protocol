use crate::MultipathError;
use crate::control::ControlMessage;
use crate::crypto::Role;
use crate::lane::OutgoingFrame;
use crate::route::{Route, TrafficClass};
use crate::session::incoming::IncomingObject;
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::{FrameKind, LaneId};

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
        let views = self.lane_views(TrafficClass::Control);
        match self
            .router
            .route(TrafficClass::Control, frame.len(), &views, now_micros)
        {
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
            ControlMessage::ObjectOffer(offer) => {
                offer.check()?;
                let layout = offer.layout()?;
                self.incoming
                    .insert(offer.object, IncomingObject::new(offer.clone(), layout));
                self.outputs.push_back(Output::ObjectOffered(offer));
            }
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
                self.on_root(object, root, now_micros)?
            }
            ControlMessage::ObjectDone { object, verified } => self.on_done(object, verified),
        }
        Ok(())
    }
}
