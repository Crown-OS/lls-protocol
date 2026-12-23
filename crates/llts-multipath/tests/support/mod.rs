#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    dead_code,
    reason = "test support: a failure should panic loudly, and each test uses a different part"
)]

//! Two sessions joined by simulated lanes, each with its own rate and delay.

use std::collections::{BTreeMap, VecDeque};

use llts_multipath::crypto::{Role, SessionSecret};
use llts_multipath::medium::LaneProfile;
use llts_multipath::object::{ObjectId, ResumeState};
use llts_multipath::route::TrafficClass;
use llts_multipath::session::{
    MultipathSession, ObjectDirection, ObjectOutcome, Output, SessionConfig, Tuning,
};
use llts_multipath::wire::LaneId;

pub(crate) const MIB: usize = 1 << 20;

/// One direction of a lane: a serial link at `kbps`, then a fixed one-way delay.
#[derive(Debug)]
struct Direction {
    kbps: u64,
    one_way_micros: u64,
    busy_until: u64,
    in_flight: VecDeque<(u64, Vec<u8>)>,
    wants_write: bool,
    bytes: u64,
}

impl Direction {
    const fn new(kbps: u64, one_way_micros: u64) -> Self {
        Self {
            kbps,
            one_way_micros,
            busy_until: 0,
            in_flight: VecDeque::new(),
            wants_write: false,
            bytes: 0,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SimLane {
    pub(crate) profile: LaneProfile,
    forward: Direction,
    backward: Direction,
    pub(crate) up: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Side {
    pub(crate) sent_objects: BTreeMap<ObjectId, Vec<u8>>,
    pub(crate) received: BTreeMap<ObjectId, Vec<u8>>,
    pub(crate) finished: Vec<(ObjectId, ObjectDirection, ObjectOutcome)>,
    pub(crate) packets: Vec<(u64, LaneId, TrafficClass, Vec<u8>)>,
    pub(crate) resume: Option<ResumeState>,
    pub(crate) invited: Vec<LaneId>,
    pub(crate) authenticated: Vec<LaneId>,
    pub(crate) slice_bytes_loaded: u64,
    /// What storage already holds for an object this side accepts, as an earlier attempt left it.
    pub(crate) disk: Option<Vec<u8>>,
    pub(crate) fail_publish: bool,
    pub(crate) defer_publish: bool,
    pub(crate) publish_requests: Vec<ObjectId>,
    pub(crate) fail_store: Option<u32>,
    pub(crate) fail_load: Option<u32>,
    pub(crate) chunks_read_back: u32,
    /// When set, written chunks wait here instead of being reported, as a slow disk would.
    pub(crate) unwritten: Option<Vec<UnwrittenChunk>>,
}

#[derive(Debug)]
pub(crate) struct UnwrittenChunk {
    pub(crate) object: ObjectId,
    pub(crate) index: u32,
    pub(crate) offset: u64,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) struct Rig {
    pub(crate) now: u64,
    pub(crate) a: MultipathSession,
    pub(crate) b: MultipathSession,
    pub(crate) side_a: Side,
    pub(crate) side_b: Side,
    pub(crate) lanes: BTreeMap<LaneId, SimLane>,
}

pub(crate) const fn secret() -> SessionSecret {
    SessionSecret::from_bytes([42; 32])
}

pub(crate) fn payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

impl Rig {
    pub(crate) fn new(tuning: Tuning) -> Self {
        Self::with_secrets(tuning, secret(), secret())
    }

    pub(crate) fn with_secrets(
        tuning: Tuning,
        secret_a: SessionSecret,
        secret_b: SessionSecret,
    ) -> Self {
        let config = |role, secret| SessionConfig {
            role,
            secret,
            tuning,
        };
        Self {
            now: 0,
            a: MultipathSession::new(config(Role::Initiator, secret_a)),
            b: MultipathSession::new(config(Role::Responder, secret_b)),
            side_a: Side::default(),
            side_b: Side::default(),
            lanes: BTreeMap::new(),
        }
    }

    /// Connects a lane both ends already know, and attaches it on both.
    pub(crate) fn connect(
        &mut self,
        lane: LaneId,
        profile: LaneProfile,
        kbps: u64,
        one_way_micros: u64,
    ) {
        self.add_link(lane, profile, kbps, one_way_micros);
        join(&mut self.a, &mut self.b, lane, profile, self.now).unwrap();
    }

    /// Invites a lane from the initiator, waits for the responder to hear of it, then attaches
    /// it on both ends, the way a runtime would.
    pub(crate) fn invite(
        &mut self,
        profile: LaneProfile,
        kbps: u64,
        one_way_micros: u64,
    ) -> LaneId {
        let lane = self
            .a
            .invite_lane(profile.medium, "endpoint".to_owned(), self.now)
            .unwrap();
        self.add_link(lane, profile, kbps, one_way_micros);
        self.run_until(1_000_000, 100, |rig| rig.side_b.invited.contains(&lane));
        join(&mut self.a, &mut self.b, lane, profile, self.now).unwrap();
        lane
    }

    /// The wire for a lane, with nobody attached yet.
    pub(crate) fn add_link(
        &mut self,
        lane: LaneId,
        profile: LaneProfile,
        kbps: u64,
        one_way_micros: u64,
    ) {
        self.lanes.insert(
            lane,
            SimLane {
                profile,
                forward: Direction::new(kbps, one_way_micros),
                backward: Direction::new(kbps, one_way_micros),
                up: true,
            },
        );
    }

    /// Cuts a lane: nothing more crosses it, and both ends detach it.
    pub(crate) fn cut(&mut self, lane: LaneId) {
        if let Some(sim) = self.lanes.get_mut(&lane) {
            sim.up = false;
        }
        self.a.detach_lane(lane);
        self.b.detach_lane(lane);
    }

    pub(crate) fn offer(&mut self, bytes: Vec<u8>) -> ObjectId {
        let object = self
            .a
            .offer_object(bytes.len() as u64, b"test object".to_vec(), None, self.now)
            .unwrap();
        self.side_a.sent_objects.insert(object, bytes);
        object
    }

    pub(crate) fn offer_from_responder(&mut self, bytes: Vec<u8>) -> ObjectId {
        let object = self
            .b
            .offer_object(bytes.len() as u64, b"test object".to_vec(), None, self.now)
            .unwrap();
        self.side_b.sent_objects.insert(object, bytes);
        object
    }

    pub(crate) fn bytes_sent_on(&self, lane: LaneId) -> u64 {
        self.lanes.get(&lane).map_or(0, |sim| sim.forward.bytes)
    }

    /// Bytes the responder wrote on `lane`.
    pub(crate) fn bytes_sent_back_on(&self, lane: LaneId) -> u64 {
        self.lanes.get(&lane).map_or(0, |sim| sim.backward.bytes)
    }

    /// Runs until `done` holds or `limit_micros` passes, stepping `step_micros` at a time.
    pub(crate) fn run_until(
        &mut self,
        limit_micros: u64,
        step_micros: u64,
        mut done: impl FnMut(&Self) -> bool,
    ) {
        let deadline = self.now + limit_micros;
        while !done(self) {
            assert!(
                self.now < deadline,
                "the rig ran out of time at {} µs",
                self.now
            );
            self.step();
            self.now += step_micros;
        }
    }

    pub(crate) fn step(&mut self) {
        let now = self.now;
        drain_outputs(&mut self.a, &mut self.side_a, &mut self.lanes, true, now);
        drain_outputs(&mut self.b, &mut self.side_b, &mut self.lanes, false, now);
        for (lane, sim) in &mut self.lanes {
            if !sim.up {
                continue;
            }
            transmit(&mut self.a, *lane, &mut sim.forward, now);
            transmit(&mut self.b, *lane, &mut sim.backward, now);
            deliver(&mut self.b, *lane, &mut sim.forward, now);
            deliver(&mut self.a, *lane, &mut sim.backward, now);
        }
        for session in [&mut self.a, &mut self.b] {
            if session.next_timeout().is_some_and(|due| due <= now) {
                session.handle_timeout(now).unwrap();
            }
        }
    }
}

fn transmit(session: &mut MultipathSession, lane: LaneId, link: &mut Direction, now: u64) {
    while link.wants_write && link.busy_until <= now {
        match session.poll_transmit(lane, now).unwrap() {
            Some(frame) => {
                let start = link.busy_until.max(now);
                link.busy_until = start + (frame.len() as u64 * 8_000).div_ceil(link.kbps);
                link.bytes += frame.len() as u64;
                link.in_flight
                    .push_back((link.busy_until + link.one_way_micros, frame));
            }
            None => link.wants_write = false,
        }
    }
}

fn deliver(session: &mut MultipathSession, lane: LaneId, link: &mut Direction, now: u64) {
    while link.in_flight.front().is_some_and(|(at, _)| *at <= now) {
        let (_, mut frame) = link.in_flight.pop_front().unwrap();
        session.receive_frame(lane, &mut frame, now).unwrap();
    }
}

fn drain_outputs(
    session: &mut MultipathSession,
    side: &mut Side,
    lanes: &mut BTreeMap<LaneId, SimLane>,
    is_a: bool,
    now: u64,
) {
    while let Some(output) = session.poll_output() {
        match output {
            Output::LaneHasData(lane) => {
                if let Some(sim) = lanes.get_mut(&lane) {
                    let link = if is_a {
                        &mut sim.forward
                    } else {
                        &mut sim.backward
                    };
                    link.wants_write = true;
                }
            }
            Output::LaneAuthenticated(lane) => side.authenticated.push(lane),
            Output::LaneInvited { lane, .. } => side.invited.push(lane),
            Output::Packet {
                lane, class, bytes, ..
            } => side.packets.push((now, lane, class, bytes)),
            Output::ObjectOffered(offer) => {
                let accepted = if side.fail_publish || side.defer_publish {
                    session.accept_for_publication(offer.object, now)
                } else {
                    session.accept_object(offer.object, side.resume.as_ref(), now)
                };
                assert!(accepted.is_ok());
                let disk = side.disk.clone();
                side.received.insert(
                    offer.object,
                    disk.unwrap_or_else(|| vec![0; offer.total_len as usize]),
                );
            }
            Output::LoadChunk {
                object,
                index,
                offset,
                len,
            } => {
                if side.fail_load == Some(index) {
                    session.chunk_load_failed(object, index, now).unwrap();
                    continue;
                }
                let source = &side.sent_objects[&object];
                let start = offset as usize;
                let bytes = source[start..start + len as usize].to_vec();
                side.slice_bytes_loaded += u64::from(len);
                session.chunk_loaded(object, index, bytes, now).unwrap();
            }
            Output::ReadStoredChunk {
                object,
                index,
                offset,
                len,
            } => {
                side.chunks_read_back += 1;
                let stored = &side.received[&object];
                let start = offset as usize;
                let bytes = stored[start..start + len as usize].to_vec();
                session
                    .stored_chunk_read(object, index, &bytes, now)
                    .unwrap();
            }
            Output::VerifyAndStore {
                object,
                index,
                layout,
                expected,
                bytes,
                ..
            } => {
                assert_eq!(
                    llts_multipath::object::chunk_digest(&layout, index, &bytes).ok(),
                    Some(expected)
                );
                assert!(session.chunk_stored(object, index, now).is_ok());
            }
            Output::StoreChunk {
                object,
                index,
                offset,
                bytes,
            } => {
                if side.fail_store == Some(index) {
                    session.chunk_store_failed(object, index, now).unwrap();
                    continue;
                }
                if let Some(unwritten) = &mut side.unwritten {
                    unwritten.push(UnwrittenChunk {
                        object,
                        index,
                        offset,
                        bytes,
                    });
                    continue;
                }
                let target = side.received.get_mut(&object).unwrap();
                let start = offset as usize;
                target[start..start + bytes.len()].copy_from_slice(&bytes);
                session.chunk_stored(object, index, now).unwrap();
                session.recycle_buffer(bytes);
            }
            Output::PublishObject(object) => {
                side.publish_requests.push(object);
                if side.defer_publish {
                    continue;
                }
                assert!(
                    session
                        .object_published(object, !side.fail_publish, now)
                        .is_ok()
                );
            }
            Output::ObjectFinished {
                object,
                direction,
                outcome,
            } => side.finished.push((object, direction, outcome)),
            Output::LaneRequested { .. }
            | Output::PeerClosingLane(_)
            | Output::ObjectProgress { .. } => {}
        }
    }
}

pub(crate) fn join(
    a: &mut MultipathSession,
    b: &mut MultipathSession,
    lane: LaneId,
    profile: LaneProfile,
    now: u64,
) -> Result<(), llts_multipath::MultipathError> {
    let left = a.challenge_lane(lane, profile)?;
    let right = b.challenge_lane(lane, profile)?;
    let greeting = *left.bytes();
    let first = a.prove_lane(left, right.bytes())?;
    let second = b.prove_lane(right, &greeting)?;
    let reply = *first.bytes();
    a.attach_lane(first, second.bytes(), now)?;
    b.attach_lane(second, &reply, now)
}
