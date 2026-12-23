use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::MultipathError;
use crate::control::{ControlMessage, Delivery};
use crate::crypto::{Role, SessionSecret, SessionTag};
use crate::lane::OutgoingFrame;
use crate::medium::Delivery as LaneDelivery;
use crate::medium::LaneIdAllocator;
use crate::object::ObjectId;
use crate::route::{LaneView, Route, Router, TrafficClass};
use crate::session::incoming::IncomingObject;
use crate::session::lane_slot::{LaneReport, LaneSlot};
use crate::session::outgoing::OutgoingObject;
use crate::session::{Output, SessionConfig, Tuning};
use crate::util::rate::bytes_in;
use crate::wire::{FrameHeader, FrameKind, LaneId};

/// The multipath session with one peer.
///
/// Takes `(now, event)` and yields frames and [`Output`]s. It reads no clock, owns no socket and
/// spawns no thread, so a run is exactly reproducible and Linux and Android run the same logic.
///
/// The runtime's duties:
/// - for each connected lane, give every whole frame read to [`Self::receive_frame`]
///   (a [`StreamFramer`](crate::wire::StreamFramer) cuts a byte stream into frames);
/// - when [`Output::LaneHasData`] names a lane, write what [`Self::poll_transmit`] returns until
///   it returns `None` or the lane would block. Exactly one writer per lane, because frames are
///   sealed in the order they are taken;
/// - call [`Self::handle_timeout`] once [`Self::next_timeout`] passes;
/// - carry out every other [`Output`].
#[derive(Debug)]
pub struct MultipathSession {
    pub(super) role: Role,
    pub(super) secret: SessionSecret,
    pub(super) tag: SessionTag,
    pub(super) tuning: Tuning,
    pub(super) allocator: LaneIdAllocator,
    pub(super) lanes: BTreeMap<LaneId, LaneSlot>,
    /// Lanes that were detached. Their keys have used nonces, so they are never attached again.
    pub(super) retired: BTreeSet<LaneId>,
    pub(super) router: Router,
    pub(super) outgoing: BTreeMap<ObjectId, OutgoingObject>,
    pub(super) incoming: BTreeMap<ObjectId, IncomingObject>,
    /// The last message sent for each recently finished incoming object, replayed when the
    /// peer shows it did not hear it.
    pub(super) finished_incoming: BTreeMap<ObjectId, ControlMessage>,
    pub(super) cancellations: BTreeMap<ObjectId, (crate::control::EndReason, u64)>,
    pub(super) next_object: u32,
    pub(super) pending_acks: BTreeMap<ObjectId, Vec<Delivery>>,
    pub(super) ack_due_micros: Option<u64>,
    pub(super) next_probe_micros: u64,
    pub(super) next_ping_nonce: u64,
    /// Control messages sent while no lane was attached, flushed to the first lane that comes.
    pub(super) held_control: VecDeque<OutgoingFrame>,
    pub(super) held_bytes: usize,
    /// Chunk buffers the runtime gave back after storing them, reused for incoming copies.
    pub(super) spare_buffers: Vec<Vec<u8>>,
    pub(super) outputs: VecDeque<Output>,
}

impl MultipathSession {
    const PROBE_TICK_MICROS: u64 = 100_000;
    /// The shortest window of traffic an input, audio or video queue may hold before it drops
    /// its oldest frames.
    const MIN_DROP_WINDOW_BYTES: usize = 32 * 1024;
    const DROP_WINDOW_MICROS: u64 = 100_000;

    pub fn new(config: SessionConfig) -> Self {
        let mut allocator = LaneIdAllocator::new();
        let first = match config.role {
            Role::Initiator => allocator.allocate().map(drop),
            Role::Responder => allocator.adopt(LaneId::FIRST),
        };
        debug_assert!(
            first.is_ok(),
            "a fresh allocator always issues the first lane"
        );
        Self {
            role: config.role,
            tag: config.secret.session_tag(),
            secret: config.secret,
            tuning: config.tuning,
            allocator,
            lanes: BTreeMap::new(),
            retired: BTreeSet::new(),
            router: Router::default(),
            outgoing: BTreeMap::new(),
            incoming: BTreeMap::new(),
            finished_incoming: BTreeMap::new(),
            cancellations: BTreeMap::new(),
            next_object: match config.role {
                Role::Initiator => 1,
                Role::Responder => 2,
            },
            pending_acks: BTreeMap::new(),
            ack_due_micros: None,
            next_probe_micros: 0,
            next_ping_nonce: 1,
            held_control: VecDeque::new(),
            held_bytes: 0,
            spare_buffers: Vec::new(),
            outputs: VecDeque::new(),
        }
    }

    /// Drop queued bytes and pending objects when the application withdraws access.
    /// Keep all identifier high-water marks until the next Noise exchange.
    pub fn revoke(&mut self) {
        self.retired.extend(self.lanes.keys().copied());
        self.lanes.clear();
        self.router = Router::default();
        // The control session announces the permission change. Keep only terminal
        // replies so an old offer cannot restart when permission returns.
        let reason = crate::control::EndReason::Cancelled;
        for object in std::mem::take(&mut self.incoming).into_keys() {
            self.remember_finished(object, ControlMessage::ObjectCancel { object, reason });
            self.cancellations.insert(object, (reason, 0));
        }
        for object in std::mem::take(&mut self.outgoing).into_keys() {
            self.cancellations.insert(object, (reason, 0));
        }
        while self.cancellations.len() > 256 {
            self.cancellations.pop_first();
        }
        self.pending_acks.clear();
        self.ack_due_micros = None;
        self.held_control.clear();
        self.held_bytes = 0;
        self.spare_buffers.clear();
        self.outputs.clear();
    }

    pub const fn role(&self) -> Role {
        self.role
    }

    /// The public name a lane hello carries, for matching fresh connections to this session.
    pub const fn session_tag(&self) -> SessionTag {
        self.tag
    }

    pub fn poll_output(&mut self) -> Option<Output> {
        self.outputs.pop_front()
    }

    /// Sends one llts packet, on the lane or lanes its class's route picks.
    pub fn send_packet(
        &mut self,
        class: TrafficClass,
        packet: &[u8],
        now_micros: u64,
    ) -> Result<Route, MultipathError> {
        if class == TrafficClass::Bulk {
            return Err(MultipathError::BulkNeedsObject);
        }
        if packet.len() > crate::medium::MAX_STREAM_FRAME_LEN {
            return Err(MultipathError::FrameTooLong {
                len: packet.len(),
                max: crate::medium::MAX_STREAM_FRAME_LEN,
            });
        }
        let frame = OutgoingFrame::new(FrameKind::Packet, class, packet);
        let views = self.lane_views(class);
        let route = self
            .router
            .route(class, frame.sealed_len(), &views, now_micros)
            .ok_or(MultipathError::NoLane)?;
        if let Route::One(lane) = route
            && !self.has_room(lane, &frame)
        {
            return Err(MultipathError::Backpressure);
        }
        match route {
            Route::One(lane) => self.enqueue(lane, frame),
            Route::Two(first, second) => {
                self.enqueue(first, frame.clone());
                self.enqueue(second, frame);
            }
        }
        Ok(route)
    }

    /// Authenticates, decrypts and acts on one whole frame read from `lane`.
    ///
    /// An error means the lane can no longer be trusted to stay in step: close it. A datagram
    /// lane drops a frame that fails to open, as a network drops a packet, and returns `Ok`.
    pub fn receive_frame(
        &mut self,
        lane: LaneId,
        frame: &mut [u8],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let tag = self.tag;
        let slot = self
            .lanes
            .get_mut(&lane)
            .ok_or(MultipathError::UnknownLane(lane))?;
        slot.frames_received = slot.frames_received.saturating_add(1);
        slot.bytes_received = slot.bytes_received.saturating_add(frame.len() as u64);
        let is_datagram = slot.profile.delivery == LaneDelivery::Datagram;
        if frame.len() > slot.profile.max_frame_len {
            return if is_datagram {
                Ok(())
            } else {
                Err(MultipathError::FrameTooLong {
                    len: frame.len(),
                    max: slot.profile.max_frame_len,
                })
            };
        }
        let is_hello = match FrameHeader::parse(frame) {
            Ok(header) => header.kind() == FrameKind::Hello,
            Err(_) if is_datagram => return Ok(()),
            Err(error) => return Err(error),
        };
        if is_hello && is_datagram {
            if !slot.authenticated && slot.opener.open_hello(frame, &tag).is_ok() {
                slot.authenticated = true;
                self.outputs.push_back(Output::LaneAuthenticated(lane));
            }
            return Ok(());
        }
        if !slot.authenticated && is_hello {
            slot.opener.open_hello(frame, &tag)?;
            slot.authenticated = true;
            self.outputs.push_back(Output::LaneAuthenticated(lane));
            return Ok(());
        }
        // A hello on a datagram lane can be lost, so there any frame that opens under the lane
        // key proves the peer holds it. An ordered lane delivers the hello first or not at all.
        if !slot.authenticated && slot.profile.delivery == LaneDelivery::Ordered {
            return Err(MultipathError::HelloRequired(lane));
        }
        let (header, body) = match slot.opener.open(frame) {
            Ok(opened) => opened,
            Err(_) if is_datagram => return Ok(()),
            Err(error) => return Err(error),
        };
        if !slot.authenticated {
            slot.authenticated = true;
            self.outputs.push_back(Output::LaneAuthenticated(lane));
        }
        slot.suspect = false;
        match header.kind() {
            FrameKind::Packet => self.outputs.push_back(Output::Packet {
                lane,
                class: header.class(),
                bytes: body.to_vec(),
            }),
            FrameKind::Control => {
                let message = ControlMessage::parse(body)?;
                self.on_control(lane, message, now_micros)?;
            }
            FrameKind::Slice => self.on_slice(lane, body, now_micros)?,
            FrameKind::Hello | FrameKind::Handshake => {}
        }
        Ok(())
    }

    /// Pace only bulk slices when real-time traffic uses the same Wi-Fi radio.
    pub fn set_wifi_bulk_limit(&mut self, kbps: Option<u32>) {
        for slot in self
            .lanes
            .values_mut()
            .filter(|slot| slot.profile.radio_group == crate::medium::RadioGroup::WifiChipset)
        {
            slot.bulk_limit_kbps = kbps;
            if kbps.is_none() {
                slot.bulk_deadline = None;
            }
        }
        self.wake_bulk_lanes();
    }

    /// The earliest time [`Self::handle_timeout`] has work to do.
    pub fn next_timeout(&self) -> Option<u64> {
        let pings = self.lanes.values().map(|slot| match slot.ping {
            Some(ping) => ping
                .sent_at_micros
                .saturating_add(Self::ping_deadline(slot)),
            None => slot.next_ping_micros,
        });
        let stalls = self
            .outgoing
            .values()
            .filter_map(|object| object.scheduler.next_deadline());
        let probe = self.is_probing().then_some(self.next_probe_micros);
        let resends = self
            .outgoing
            .values()
            .filter_map(|object| object.next_resend_micros);
        pings
            .chain(self.lanes.values().filter_map(|slot| slot.bulk_deadline))
            .chain(
                self.incoming
                    .values()
                    .filter(|object| !self.lanes.is_empty() && object.is_receiving())
                    .filter_map(|object| object.credit_due_micros),
            )
            .chain(stalls)
            .chain(resends)
            .chain(self.cancellations.values().map(|(_, due)| *due))
            .chain(self.ack_due_micros)
            .chain(probe)
            .min()
    }

    pub fn handle_timeout(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        if self.ack_due_micros.is_some_and(|due| due <= now_micros) {
            self.flush_acks(now_micros)?;
        }
        let mut ready = Vec::new();
        for (id, slot) in &mut self.lanes {
            if slot
                .bulk_deadline
                .is_some_and(|deadline| deadline <= now_micros)
            {
                slot.bulk_deadline = None;
                ready.push(*id);
            }
        }
        for id in ready {
            self.wake(id);
        }
        self.service_pings(now_micros)?;
        self.service_stalls(now_micros);
        self.service_resends(now_micros)?;
        if self.is_probing() && self.next_probe_micros <= now_micros {
            self.next_probe_micros = now_micros.saturating_add(Self::PROBE_TICK_MICROS);
            self.service_probes(now_micros);
        }
        Ok(())
    }

    pub fn lane_reports(&self) -> Vec<LaneReport> {
        self.lanes
            .iter()
            .map(|(lane, slot)| slot.report(*lane))
            .collect()
    }

    pub(super) fn lane_views(&self, class: TrafficClass) -> Vec<LaneView> {
        self.lanes
            .iter()
            .filter(|(_, slot)| !slot.closing)
            .map(|(lane, slot)| slot.view(*lane, class, self.tuning.slice_target_micros))
            .collect()
    }

    const CLASS_BUDGET: usize = 512 * 1024;

    pub(super) fn has_room(&self, lane: LaneId, frame: &OutgoingFrame) -> bool {
        self.lanes.get(&lane).is_some_and(|slot| {
            frame.sealed_len() <= slot.profile.max_frame_len
                && (matches!(
                    frame.class,
                    TrafficClass::Input | TrafficClass::Audio | TrafficClass::Video
                ) || slot
                    .outbox
                    .queued_bytes(frame.class)
                    .saturating_add(frame.len())
                    <= Self::CLASS_BUDGET)
        })
    }

    pub(super) fn enqueue(&mut self, lane: LaneId, frame: OutgoingFrame) {
        if !self.has_room(lane, &frame) {
            return;
        }
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return;
        };
        let window = usize::try_from(bytes_in(
            slot.estimator.bandwidth_kbps(),
            Self::DROP_WINDOW_MICROS,
        ))
        .unwrap_or(usize::MAX)
        .clamp(Self::MIN_DROP_WINDOW_BYTES, Self::CLASS_BUDGET);
        slot.outbox.push(frame, window);
        self.wake(lane);
    }

    pub(super) fn wake(&mut self, lane: LaneId) {
        if let Some(slot) = self.lanes.get_mut(&lane)
            && !slot.wake_requested
        {
            slot.wake_requested = true;
            self.outputs.push_back(Output::LaneHasData(lane));
        }
    }

    pub(super) fn wake_bulk_lanes(&mut self) {
        let bulk: Vec<LaneId> = self
            .lanes
            .iter()
            .filter(|(_, slot)| slot.profile.carries_bulk() && !slot.closing)
            .map(|(lane, _)| *lane)
            .collect();
        for lane in bulk {
            self.wake(lane);
        }
    }

    fn is_probing(&self) -> bool {
        self.tuning.probing
            && self
                .outgoing
                .values()
                .any(|object| object.scheduler.working_lane_count() > 1)
    }
}
