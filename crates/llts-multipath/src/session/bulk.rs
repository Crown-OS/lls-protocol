use std::collections::BTreeMap;

use crate::MultipathError;
use crate::control::{ControlMessage, EndReason};
use crate::crypto::Role;
use crate::object::ObjectId;
use crate::schedule::{DeliveryCounter, LaneEstimate, MarginalContributionProbe, ProbeAction};
use crate::session::lane_slot::LaneSlot;
use crate::session::outgoing::{OutgoingObject, OutgoingState};
use crate::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};
use crate::wire::LaneId;

impl MultipathSession {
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
            ObjectDirection::Outgoing => self.outgoing.contains_key(&object),
            ObjectDirection::Incoming => self.incoming.contains_key(&object),
        };
        if !known {
            return Err(MultipathError::UnknownObject(object));
        }
        let cancel = ControlMessage::ObjectCancel { object, reason };
        self.send_cancel(object, reason, now_micros)?;
        match direction {
            ObjectDirection::Outgoing => {
                self.outgoing.remove(&object);
            }
            ObjectDirection::Incoming => {
                self.forget_incoming(object);
                self.remember_finished(object, cancel);
            }
        }
        Ok(())
    }

    /// Ends an outgoing object for a reason this end found, and tells both the peer and the
    /// application.
    pub(super) fn abort_outgoing(
        &mut self,
        object: ObjectId,
        reason: EndReason,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if self.outgoing.remove(&object).is_none() {
            return Ok(());
        }
        self.finish(
            object,
            ObjectDirection::Outgoing,
            ObjectOutcome::Cancelled(reason),
        );
        self.send_cancel(object, reason, now_micros)
    }

    /// Ends an incoming object for a reason this end found, and tells both the peer and the
    /// application. The cancel is replayed if the sender keeps asking.
    pub(super) fn abort_incoming(
        &mut self,
        object: ObjectId,
        reason: EndReason,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if !self.forget_incoming(object) {
            return Ok(());
        }
        self.finish(
            object,
            ObjectDirection::Incoming,
            ObjectOutcome::Cancelled(reason),
        );
        let cancel = ControlMessage::ObjectCancel { object, reason };
        self.remember_finished(object, cancel);
        self.send_cancel(object, reason, now_micros)
    }

    fn send_cancel(
        &mut self,
        object: ObjectId,
        reason: EndReason,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if self.cancellations.len() >= 256 {
            self.cancellations.pop_first();
        }
        self.cancellations.insert(
            object,
            (
                reason,
                now_micros.saturating_add(OutgoingObject::RESEND_MICROS),
            ),
        );
        self.send_control_or_later(&ControlMessage::ObjectCancel { object, reason }, now_micros)
    }

    /// Answers a message about an object this end does not know with a cancel, so the peer
    /// does not wait for ever for an object this end forgot, for example after a revoke. The
    /// cancel is sent once per message: the peer only confirms it.
    pub(super) fn cancel_unknown(
        &mut self,
        object: ObjectId,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let reason = EndReason::Cancelled;
        self.send_control_or_later(&ControlMessage::ObjectCancel { object, reason }, now_micros)
    }

    /// Drops an incoming object that ends without a verdict, with the acknowledgements still
    /// waiting for it: the sender no longer wants them. Returns whether the object was known.
    pub(super) fn forget_incoming(&mut self, object: ObjectId) -> bool {
        self.pending_acks.remove(&object);
        self.incoming.remove(&object).is_some()
    }

    /// Whether `object` is one this end numbered, as opposed to the peer.
    pub(super) fn is_own_object(&self, object: ObjectId) -> bool {
        object.is_initiators() == (self.role == Role::Initiator)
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

    /// Sends a control message that has its own way back if it is lost: a resend timer, or a
    /// replay when the peer asks again. A full control queue then only delays it.
    pub(super) fn send_control_or_later(
        &mut self,
        message: &ControlMessage,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        match self.send_control(message, now_micros) {
            Err(MultipathError::Backpressure) => Ok(()),
            other => other,
        }
    }

    /// Brings every sending object's lanes in line with the session's lanes. This is the one
    /// place that decides which lanes take bulk work: an attached lane that carries bulk and is
    /// not closing is in the scheduler, and it takes new work while it answers its pings. The
    /// scheduler adds its own rules: no stall, not stopped by the probe, best of its radio,
    /// among the fastest, and room in flight. When the probe stopped the only lanes left, they
    /// come back and the probe starts again. Returns whether work moved.
    pub(super) fn sync_bulk_lanes(&mut self, now_micros: u64) -> bool {
        let known: BTreeMap<LaneId, LaneEstimate> = self
            .lanes
            .iter()
            .map(|(lane, slot)| {
                let measured = self
                    .outgoing
                    .values()
                    .filter_map(|object| object.scheduler.lane_estimate(*lane))
                    .max_by_key(|estimate| estimate.delivery);
                let estimate = measured.unwrap_or(LaneEstimate {
                    estimator: slot.estimator,
                    delivery: DeliveryCounter::NONE,
                });
                (*lane, estimate)
            })
            .collect();
        let mut taken_back = false;
        for object in self.outgoing.values_mut() {
            if !object.is_sending() {
                continue;
            }
            let gone: Vec<LaneId> = object
                .scheduler
                .lanes()
                .filter(|lane| !self.lanes.get(lane).is_some_and(takes_bulk))
                .collect();
            for lane in gone {
                taken_back |= !object.scheduler.remove_lane(lane).is_empty();
            }
            for (lane, slot) in self.lanes.iter().filter(|(_, slot)| takes_bulk(slot)) {
                if object.scheduler.add_lane(*lane, &slot.profile)
                    && let Some(estimate) = known.get(lane)
                {
                    object.scheduler.adopt_estimate(*lane, *estimate);
                }
                taken_back |= !object
                    .scheduler
                    .set_available(*lane, !slot.suspect)
                    .is_empty();
            }
            if object.scheduler.lift_probe_holds() {
                object.probe = MarginalContributionProbe::new(now_micros);
                taken_back = true;
            }
        }
        taken_back
    }

    /// Gives every object, and the lane itself, what one object just learned about a lane.
    pub(super) fn share_estimate(&mut self, from: ObjectId, lane: LaneId) {
        let Some(estimate) = self
            .outgoing
            .get(&from)
            .and_then(|object| object.scheduler.lane_estimate(lane))
        else {
            return;
        };
        for (id, object) in &mut self.outgoing {
            if *id != from {
                object.scheduler.adopt_estimate(lane, estimate);
            }
        }
        if let Some(slot) = self.lanes.get_mut(&lane) {
            slot.estimator = estimate.estimator;
        }
    }

    /// Call when a lane joins. When it is the only lane, every lane before it was lost, and
    /// control sent on them may be gone with them: the offers, roots, cancels and receive
    /// credit still waiting for an answer go out on it now, not at their next resend.
    pub(super) fn bulk_lane_attached(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        if self.lanes.len() != 1 {
            return Ok(());
        }
        for (_, due) in self.cancellations.values_mut() {
            *due = now_micros;
        }
        for object in self.outgoing.values_mut() {
            if let Some(due) = &mut object.next_resend_micros {
                *due = now_micros;
            }
        }
        for incoming in self.incoming.values_mut() {
            if let Some(due) = &mut incoming.credit_due_micros {
                *due = now_micros;
            }
        }
        self.service_resends(now_micros)
    }

    /// Sends again an offer the peer has not answered, a root the peer has not answered with
    /// a verdict, a cancel the peer has not confirmed, and receive credit the sender may have
    /// lost. With no lane, the timers move on and nothing is queued.
    pub(super) fn service_resends(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        let reachable = !self.lanes.is_empty();
        if reachable {
            self.refresh_credit(now_micros)?;
        }
        let mut due = Vec::new();
        for (&object, (reason, deadline)) in &mut self.cancellations {
            if *deadline <= now_micros {
                *deadline = now_micros.saturating_add(OutgoingObject::RESEND_MICROS);
                if reachable {
                    due.push(ControlMessage::ObjectCancel {
                        object,
                        reason: *reason,
                    });
                }
            }
        }
        for (id, object) in &mut self.outgoing {
            if object.next_resend_micros.is_none_or(|at| at > now_micros) {
                continue;
            }
            object.next_resend_micros =
                Some(now_micros.saturating_add(OutgoingObject::RESEND_MICROS));
            if !reachable {
                continue;
            }
            match &object.state {
                OutgoingState::Offered | OutgoingState::Collecting(_) => {
                    due.push(ControlMessage::ObjectOffer(object.offer.clone()));
                }
                OutgoingState::Sending => {
                    if let Some(root) = object.root.filter(|_| object.root_sent) {
                        due.push(ControlMessage::ObjectRoot { object: *id, root });
                    }
                }
            }
        }
        for message in &due {
            self.send_control_or_later(message, now_micros)?;
        }
        Ok(())
    }

    /// Moves stalled chunks to other lanes, and takes work back from lanes that stopped
    /// answering.
    pub(super) fn service_stalls(&mut self, now_micros: u64) {
        let mut changed = self.sync_bulk_lanes(now_micros);
        let mut stalled = Vec::new();
        for (id, object) in &mut self.outgoing {
            for (_, lane) in object.scheduler.detect_stalls(now_micros) {
                stalled.push((*id, lane));
            }
        }
        stalled.sort_unstable();
        stalled.dedup();
        for (object, lane) in &stalled {
            self.share_estimate(*object, *lane);
        }
        changed |= !stalled.is_empty();
        if changed {
            self.wake_bulk_lanes();
        }
    }

    /// Runs each object's marginal-contribution probe.
    pub(super) fn service_probes(&mut self, now_micros: u64) {
        let mut changed = false;
        for object in self.outgoing.values_mut() {
            if !object.is_sending() {
                continue;
            }
            let candidate = object.scheduler.weakest_working_lane();
            let delivered = object.scheduler.delivered_bytes();
            match object.probe.poll(now_micros, delivered, candidate) {
                ProbeAction::Wait => continue,
                ProbeAction::SuspendForMeasurement(lane) => {
                    object.scheduler.set_suspended(lane, true);
                }
                ProbeAction::Restore(lane) => {
                    object.scheduler.set_suspended(lane, false);
                }
                ProbeAction::Park(lane) => {
                    object.scheduler.set_parked(lane, true);
                    object.scheduler.set_suspended(lane, false);
                }
            }
            changed = true;
        }
        if changed {
            self.wake_bulk_lanes();
        }
    }
}

const fn takes_bulk(slot: &LaneSlot) -> bool {
    slot.profile.carries_bulk() && !slot.closing
}
