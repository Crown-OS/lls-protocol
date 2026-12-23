use crate::MultipathError;
use crate::control::ControlMessage;
use crate::crypto::{LaneOpener, LaneSealer, Role};
use crate::lane::{OutgoingFrame, Turn};
use crate::medium::{LaneProfile, Medium};
use crate::route::TrafficClass;
use crate::session::MultipathSession;
use crate::session::lane_slot::{LaneSlot, PendingPing};
use crate::wire::{FrameHeader, FrameKind, LaneId};

impl MultipathSession {
    /// The longest a ping may go unanswered before its lane is suspect.
    const MIN_PING_DEADLINE_MICROS: u64 = 500_000;

    /// Allocates a lane over `medium` and asks the peer to bring it up. Initiator only.
    ///
    /// Attach the connection with [`Self::attach_lane`] at the returned identifier once it
    /// is up on this end.
    pub fn invite_lane(
        &mut self,
        medium: Medium,
        endpoint: String,
        now_micros: u64,
    ) -> Result<LaneId, MultipathError> {
        if self.role != Role::Initiator {
            return Err(MultipathError::NotInitiator);
        }
        let lane = self.allocator.allocate()?;
        self.send_control(
            &ControlMessage::LaneInvite {
                lane,
                medium,
                endpoint,
            },
            now_micros,
        )?;
        Ok(lane)
    }

    /// Asks the initiator to invite a lane over `medium`. Responder only.
    pub fn request_lane(
        &mut self,
        medium: Medium,
        endpoint: String,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        self.send_control(
            &ControlMessage::LaneRequest { medium, endpoint },
            now_micros,
        )
    }

    /// Joins a connected medium to the session as `lane`.
    ///
    /// Both peers have proved the connection transcript. The first sealed frame is a hello.
    pub(super) fn install_lane(
        &mut self,
        lane: LaneId,
        profile: LaneProfile,
        keys: &crate::crypto::SessionSecret,
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        if self.retired.contains(&lane) {
            return Err(MultipathError::LaneRetired(lane));
        }
        if !self.allocator.was_issued(lane) {
            return Err(MultipathError::UnknownLane(lane));
        }
        if self.lanes.contains_key(&lane) {
            return Err(MultipathError::LaneAlreadyIssued(lane));
        }
        let sealer = LaneSealer::new(&keys.lane_key(self.role, lane), lane);
        let opener = LaneOpener::new(
            &keys.lane_key(self.role.peer(), lane),
            lane,
            profile.delivery,
        );
        self.lanes
            .insert(lane, LaneSlot::new(profile, sealer, opener, now_micros));
        self.drain_held(now_micros);
        if let Err(error) = self.bulk_lane_attached(now_micros) {
            self.detach_lane(lane);
            return Err(error);
        }
        self.wake(lane);
        self.wake_bulk_lanes();
        Ok(())
    }

    /// Use every live ordered medium for the small control packets that keep a parent
    /// connection alive during a UDP outage. The parent filters duplicate packets.
    pub fn send_backup_control(&mut self, packet: &[u8]) {
        let frame = OutgoingFrame::new(FrameKind::Packet, TrafficClass::Control, packet);
        let lanes: Vec<_> = self
            .lanes
            .iter()
            .filter(|(_, slot)| {
                !slot.closing && slot.profile.is_ordered() && slot.profile.carries_control()
            })
            .map(|(lane, _)| *lane)
            .collect();
        for lane in lanes {
            self.enqueue(lane, frame.clone());
        }
    }

    /// Tells the peer this lane is going away, so it stops routing to it.
    pub fn close_lane(&mut self, lane: LaneId) {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return;
        };
        if slot.closing {
            return;
        }
        // Reserve one final frame even if normal control traffic filled its budget.
        if let Ok(bytes) = (ControlMessage::LaneClosing { lane }).to_bytes() {
            slot.closing = true;
            slot.outbox.push(
                OutgoingFrame::new(FrameKind::Control, TrafficClass::Control, &bytes),
                0,
            );
            self.wake(lane);
        }
    }

    /// Forgets a lane whose connection ended. Its chunks go to the other lanes at once.
    ///
    /// Losing every lane suspends objects rather than failing them: their bitmaps are intact,
    /// and the next lane attached carries on from there.
    pub fn detach_lane(&mut self, lane: LaneId) {
        let Some(mut slot) = self.lanes.remove(&lane) else {
            return;
        };
        self.retired.insert(lane);
        for object in self.outgoing.values_mut() {
            object.scheduler.remove_lane(lane);
        }
        for object in self.incoming.values_mut() {
            object
                .partial
                .retain(|(_, copy_lane), _| *copy_lane != lane);
        }
        for frame in slot.outbox.take_class(TrafficClass::Control) {
            self.reroute_control(&frame);
        }
        self.wake_bulk_lanes();
    }

    /// Sends again, on another lane, a control frame that a dead lane did not write. Pings and
    /// pongs measure the lane they were queued on, so they go with it.
    fn reroute_control(&mut self, frame: &OutgoingFrame) {
        if frame.kind != FrameKind::Control {
            return;
        }
        let body = frame.frame.get(FrameHeader::LEN..).unwrap_or_default();
        match ControlMessage::parse(body) {
            Ok(ControlMessage::Ping { .. } | ControlMessage::Pong { .. }) | Err(_) => {}
            Ok(message) => {
                let _ = self.send_control(&message, 0);
            }
        }
    }

    /// The next whole frame to write on `lane`, sealed, or `None` when it has nothing to send.
    pub fn poll_transmit(
        &mut self,
        lane: LaneId,
        now_micros: u64,
    ) -> Result<Option<Vec<u8>>, MultipathError> {
        let tag = self.tag;
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return Ok(None);
        };
        if !slot.profile.is_ordered() && slot.sealer.frames_sealed() >= 1 << 31 {
            return Err(MultipathError::NonceSpaceExhausted(lane));
        }
        if !slot.hello_sent {
            let hello = slot.sealer.seal_hello(&tag)?;
            slot.hello_sent = true;
            slot.count_sent(hello.len());
            return Ok(Some(hello));
        }
        let bulk_waiting = self.prepare_bulk(lane, now_micros);
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return Ok(None);
        };
        match slot.outbox.next(bulk_waiting) {
            Some(Turn::Frame(mut outgoing)) => {
                slot.sealer
                    .seal(outgoing.kind, outgoing.class, &mut outgoing.frame)?;
                slot.count_sent(outgoing.frame.len());
                if outgoing.class == TrafficClass::Control && !self.held_control.is_empty() {
                    self.drain_held(now_micros);
                }
                Ok(Some(outgoing.frame))
            }
            Some(Turn::Bulk) => self.next_slice(lane, now_micros),
            None => {
                slot.wake_requested = false;
                Ok(None)
            }
        }
    }

    pub(super) fn send_on_lane(&mut self, lane: LaneId, message: &ControlMessage) {
        if let Ok(bytes) = message.to_bytes() {
            self.enqueue(
                lane,
                OutgoingFrame::new(FrameKind::Control, TrafficClass::Control, &bytes),
            );
        }
    }

    pub(super) fn on_pong(&mut self, lane: LaneId, nonce: u64, now_micros: u64) {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return;
        };
        let Some(ping) = slot.ping.filter(|ping| ping.nonce == nonce) else {
            return;
        };
        let rtt = u32::try_from(now_micros.saturating_sub(ping.sent_at_micros)).unwrap_or(u32::MAX);
        slot.estimator.observe_rtt(rtt);
        slot.ping = None;
        slot.suspect = false;
        for object in self.outgoing.values_mut() {
            object.scheduler.observe_rtt(lane, rtt);
        }
        self.wake_bulk_lanes();
    }

    /// Pings each lane on its interval, and marks a lane suspect once a ping is overdue.
    ///
    /// The ping measures the lane's own round trip. Chunk timings cannot: a chunk on Bluetooth
    /// measures throughput, and charging that as latency would count serialisation twice.
    pub(super) fn service_pings(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        let interval = self.tuning.ping_interval_micros;
        let mut due = Vec::new();
        for (lane, slot) in &mut self.lanes {
            if let Some(ping) = slot.ping {
                if now_micros
                    >= ping
                        .sent_at_micros
                        .saturating_add(Self::ping_deadline(slot))
                {
                    slot.suspect = true;
                    slot.ping = None;
                }
                continue;
            }
            if now_micros >= slot.next_ping_micros && slot.hello_sent {
                due.push(*lane);
            }
        }
        for lane in due {
            let nonce = self.next_ping_nonce;
            self.next_ping_nonce = self.next_ping_nonce.wrapping_add(1);
            if let Some(slot) = self.lanes.get_mut(&lane) {
                slot.ping = Some(PendingPing {
                    nonce,
                    sent_at_micros: now_micros,
                });
                slot.next_ping_micros = now_micros.saturating_add(interval);
            }
            self.send_on_lane(lane, &ControlMessage::Ping { nonce });
        }
        Ok(())
    }

    pub(super) fn ping_deadline(slot: &LaneSlot) -> u64 {
        (u64::from(slot.estimator.rtt_micros()) * 4).max(Self::MIN_PING_DEADLINE_MICROS)
    }
}
