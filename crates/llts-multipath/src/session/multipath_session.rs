use std::collections::{BTreeMap, VecDeque};

use crate::MultipathError;
use crate::control::{ControlMessage, Delivery};
use crate::crypto::{Role, SessionSecret, SessionTag};
use crate::lane::OutgoingFrame;
use crate::medium::LaneIdAllocator;
use crate::object::ObjectId;
use crate::route::{LaneView, Route, Router, TrafficClass};
use crate::session::incoming::IncomingObject;
use crate::session::lane_slot::{LaneReport, LaneSlot};
use crate::session::outgoing::OutgoingObject;
use crate::session::{Output, SessionConfig, Tuning};
use crate::util::rate::bytes_in;
use crate::wire::{FrameKind, LaneId};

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
    pub(super) router: Router,
    pub(super) outgoing: BTreeMap<ObjectId, OutgoingObject>,
    pub(super) incoming: BTreeMap<ObjectId, IncomingObject>,
    pub(super) next_object: u32,
    pub(super) pending_acks: BTreeMap<ObjectId, Vec<Delivery>>,
    pub(super) ack_due_micros: Option<u64>,
    pub(super) next_probe_micros: u64,
    pub(super) next_ping_nonce: u64,
    /// Control messages sent while no lane was attached, flushed to the first lane that comes.
    pub(super) held_control: VecDeque<Vec<u8>>,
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
            router: Router::default(),
            outgoing: BTreeMap::new(),
            incoming: BTreeMap::new(),
            next_object: 1,
            pending_acks: BTreeMap::new(),
            ack_due_micros: None,
            next_probe_micros: 0,
            next_ping_nonce: 1,
            held_control: VecDeque::new(),
            outputs: VecDeque::new(),
        }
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
        let frame = OutgoingFrame::new(FrameKind::Packet, class, packet);
        let views = self.lane_views(class);
        let route = self
            .router
            .route(class, frame.len(), &views, now_micros)
            .ok_or(MultipathError::NoLane)?;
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
    /// An error means the lane can no longer be trusted to stay in step: close it.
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
        if !slot.authenticated {
            slot.opener.open_hello(frame, &tag)?;
            slot.authenticated = true;
            self.outputs.push_back(Output::LaneAuthenticated(lane));
            return Ok(());
        }
        let (header, body) = slot.opener.open(frame)?;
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
        pings
            .chain(stalls)
            .chain(self.ack_due_micros)
            .chain(probe)
            .min()
    }

    pub fn handle_timeout(&mut self, now_micros: u64) -> Result<(), MultipathError> {
        if self.ack_due_micros.is_some_and(|due| due <= now_micros) {
            self.flush_acks(now_micros)?;
        }
        self.service_pings(now_micros)?;
        self.service_stalls(now_micros);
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

    pub(super) fn enqueue(&mut self, lane: LaneId, frame: OutgoingFrame) {
        let Some(slot) = self.lanes.get_mut(&lane) else {
            return;
        };
        let window = usize::try_from(bytes_in(
            slot.estimator.bandwidth_kbps(),
            Self::DROP_WINDOW_MICROS,
        ))
        .unwrap_or(usize::MAX)
        .max(Self::MIN_DROP_WINDOW_BYTES);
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
