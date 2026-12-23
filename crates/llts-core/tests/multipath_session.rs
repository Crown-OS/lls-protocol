//! Several paths between two sessions at once: each path its own delay, rate and loss.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::cast_possible_truncation,
    reason = "a test that fails a precondition should fail loudly"
)]

mod support;

use core::time::Duration;

use llts_core::CoreError;
use llts_core::clock::Instant;
use llts_core::repair::RepairMode;
use llts_core::send::EncodedSlice;
use llts_core::session::{Action, Event, PathId, PeerSession, Role};
use llts_core::stream::{MediaStreamConfig, StreamKey};
use llts_core::units::Bitrate;
use llts_wire::packet::{PacketHeader, PacketKind};
use llts_wire::{MediaTimestamp, SessionTag, StreamClass};
use support::{Lcg, ramp, session};

const SCREEN: StreamKey = StreamKey::new(StreamClass::Video, 0);
const CAMERA: StreamKey = StreamKey::new(StreamClass::Video, 1);
const RIGHT_TAG: SessionTag = SessionTag::new(0x2222);
const FRAME: Duration = Duration::from_micros(16_667);
const FRAME_BYTES: usize = 20_000;

#[derive(Debug, Clone, Copy)]
struct PathSpec {
    left_to_right: Duration,
    right_to_left: Duration,
    /// Zero means no bottleneck.
    bits_per_second: u64,
    loss_per_mille: u32,
    up: bool,
}

impl PathSpec {
    const fn symmetric(one_way_micros: u64) -> Self {
        Self {
            left_to_right: Duration::from_micros(one_way_micros),
            right_to_left: Duration::from_micros(one_way_micros),
            bits_per_second: 0,
            loss_per_mille: 0,
            up: true,
        }
    }

    const fn limited(self, bits_per_second: u64) -> Self {
        Self {
            bits_per_second,
            ..self
        }
    }

    const fn lossy(self, loss_per_mille: u32) -> Self {
        Self {
            loss_per_mille,
            ..self
        }
    }
}

#[derive(Debug)]
struct Flight {
    at: Instant,
    /// Order of sending, so datagrams that land in the same instant keep their order.
    order: u64,
    to_right: bool,
    path: PathId,
    bytes: Vec<u8>,
}

/// What one side did and received.
#[derive(Debug, Default)]
struct Seen {
    received: Vec<(PathId, PacketHeader)>,
    sent: Vec<(Instant, PathId, PacketHeader)>,
    presented: Vec<(Instant, StreamKey)>,
    bitrates: Vec<(StreamKey, Bitrate)>,
    frame_budgets: Vec<(StreamKey, u32)>,
    path_changes: Vec<PathId>,
    clock_offsets: Vec<i64>,
    keyframe_wanted: Vec<StreamKey>,
    peer_dead: u32,
}

struct Net {
    left: PeerSession,
    right: PeerSession,
    now: Instant,
    paths: Vec<PathSpec>,
    busy_until: Vec<[Instant; 2]>,
    left_seen: Seen,
    right_seen: Seen,
    flights: Vec<Flight>,
    sent: u64,
    random: Lcg,
    tick: u32,
}

impl Net {
    fn new(paths: &[PathSpec], max_paths: usize) -> Self {
        let mut left = session(0x1111, 0x2222);
        let mut right = session(0x2222, 0x1111);
        left.set_max_paths(max_paths);
        right.set_max_paths(max_paths);
        Self {
            left,
            right,
            now: Instant::SESSION_START,
            busy_until: vec![[Instant::SESSION_START; 2]; paths.len()],
            paths: paths.to_vec(),
            left_seen: Seen::default(),
            right_seen: Seen::default(),
            flights: Vec::new(),
            sent: 0,
            random: Lcg::new(0x00C0_FFEE),
            tick: 0,
        }
    }

    fn open_video(&mut self, key: StreamKey) {
        let mut config = MediaStreamConfig::screen_share(Role::Sender);
        config.repair = RepairMode::Off;
        self.left.open_media(key, config).unwrap();
        config.role = Role::Receiver;
        self.right.open_media(key, config).unwrap();
    }

    /// Both ends end up validating the path: the left asks, and the right answers the
    /// challenge it hears there with one of its own.
    fn join(&mut self, path: PathId) {
        self.left
            .handle(self.now, &Event::PathCandidate(path))
            .unwrap();
        self.run_for(Duration::from_millis(300));
    }

    /// Sends one frame on each stream per frame period, keyframes when the receiver asks. Like a
    /// real encoder, a frame stays inside the byte budget the session last gave its stream.
    fn stream(&mut self, keys: &[StreamKey], frames: u32) {
        for _ in 0..frames {
            for key in keys {
                let budget = self
                    .left_seen
                    .frame_budgets
                    .iter()
                    .rev()
                    .find(|(stream, _)| stream == key)
                    .map_or(FRAME_BYTES, |(_, bytes)| *bytes as usize);
                let payload = ramp(FRAME_BYTES.min(budget), self.tick.to_le_bytes()[0]);
                let timestamp = MediaTimestamp::new(1_500 * self.tick);
                let mut slice = EncodedSlice::new(&payload, timestamp).ending_frame();
                let wanted = self.left_seen.keyframe_wanted.contains(key);
                if self.tick == 0 || wanted {
                    slice = slice.as_keyframe();
                    self.left_seen
                        .keyframe_wanted
                        .retain(|wanted| wanted != key);
                }
                self.left
                    .handle(
                        self.now,
                        &Event::SliceEncoded {
                            stream: *key,
                            slice,
                        },
                    )
                    .unwrap();
            }
            self.tick += 1;
            self.run_for(FRAME);
        }
    }

    fn run_for(&mut self, span: Duration) {
        let until = self.now.saturating_add(span);
        loop {
            self.collect();
            if self.deliver_due() {
                continue;
            }
            let next = self
                .flights
                .iter()
                .map(|flight| flight.at)
                .chain(self.left.next_timeout(self.now))
                .chain(self.right.next_timeout(self.now))
                .filter(|instant| instant.is_after(self.now))
                .min();
            self.now = match next {
                Some(next) if !next.is_after(until) => next,
                _ => until,
            };
            self.left.poll(self.now).unwrap();
            self.right.poll(self.now).unwrap();
            if self.now == until {
                self.collect();
                return;
            }
        }
    }

    fn collect(&mut self) {
        while let Some(action) = self.left.poll_action() {
            self.record(action, false);
        }
        while let Some(action) = self.right.poll_action() {
            self.record(action, true);
        }
    }

    fn record(&mut self, action: Action, from_right: bool) {
        let now = self.now;
        let seen = if from_right {
            &mut self.right_seen
        } else {
            &mut self.left_seen
        };
        match action {
            Action::Transmit { path, datagram } => {
                seen.sent.push((now, path, *datagram.header()));
                self.transmit(from_right, path, datagram.bytes().to_vec());
            }
            Action::PresentFrame { stream, .. } => seen.presented.push((now, stream)),
            Action::SetTargetBitrate { stream, bitrate } => seen.bitrates.push((stream, bitrate)),
            Action::SetFrameByteBudget { stream, bytes } => {
                seen.frame_budgets.push((stream, bytes))
            }
            Action::PathChanged(path) => seen.path_changes.push(path),
            Action::PeerClockUpdated { offset_micros, .. } => {
                seen.clock_offsets.push(offset_micros);
            }
            Action::RequestKeyframe { stream } => seen.keyframe_wanted.push(stream),
            Action::PeerDead => seen.peer_dead += 1,
            _ => {}
        }
    }

    fn transmit(&mut self, from_right: bool, path: PathId, bytes: Vec<u8>) {
        let index = link_of(path, from_right);
        let Some(spec) = self.paths.get(index).copied() else {
            return;
        };
        if !spec.up || self.random.chance(spec.loss_per_mille) {
            return;
        }
        let direction = usize::from(from_right);
        let on_wire = Duration::from_micros(
            (bytes.len() as u64 * 8_000_000)
                .checked_div(spec.bits_per_second)
                .unwrap_or(0),
        );
        let busy = &mut self.busy_until[index][direction];
        let start = (*busy).max(self.now);
        *busy = start.saturating_add(on_wire);
        let one_way = if from_right {
            spec.right_to_left
        } else {
            spec.left_to_right
        };
        self.sent += 1;
        self.flights.push(Flight {
            at: busy.saturating_add(one_way),
            order: self.sent,
            to_right: !from_right,
            path: if from_right {
                PathId(index as u8)
            } else {
                right(PathId(index as u8))
            },
            bytes,
        });
    }

    fn deliver_due(&mut self) -> bool {
        let now = self.now;
        let mut due = Vec::new();
        let mut index = 0;
        while index < self.flights.len() {
            if self.flights[index].at.is_after(now) {
                index += 1;
            } else {
                due.push(self.flights.swap_remove(index));
            }
        }
        due.sort_by_key(|flight| (flight.at, flight.order));
        let delivered = !due.is_empty();
        for flight in due {
            let (session, seen) = if flight.to_right {
                (&mut self.right, &mut self.right_seen)
            } else {
                (&mut self.left, &mut self.left_seen)
            };
            if let Ok((header, _)) = PacketHeader::read_from(&flight.bytes) {
                seen.received.push((flight.path, header));
            }
            let _ = session.handle(
                now,
                &Event::DatagramReceived {
                    path: flight.path,
                    bytes: &flight.bytes,
                    arrived_at: now.wire_micros(),
                },
            );
        }
        delivered
    }

    fn last_bitrate(&self, key: StreamKey) -> Bitrate {
        self.left_seen
            .bitrates
            .iter()
            .rev()
            .find(|(stream, _)| *stream == key)
            .map(|(_, bitrate)| *bitrate)
            .unwrap()
    }
}

/// The right end names the left end's path `n` as `n + 10`, except the path both start on:
/// path names are local to each end, and the session must never mix the two.
const fn right(path: PathId) -> PathId {
    if path.0 == 0 {
        path
    } else {
        PathId(path.0 + 10)
    }
}

const fn link_of(path: PathId, from_right: bool) -> usize {
    if from_right && path.0 >= 10 {
        (path.0 - 10) as usize
    } else {
        path.0 as usize
    }
}

fn is_media_of(header: &PacketHeader, key: StreamKey) -> bool {
    header.kind == PacketKind::Media && header.stream == key.with_tag(RIGHT_TAG)
}

#[test]
fn new_paths_join_beside_the_active_path() {
    let mut net = Net::new(
        &[
            PathSpec::symmetric(500),
            PathSpec::symmetric(1_000),
            PathSpec::symmetric(2_000),
        ],
        3,
    );
    net.open_video(SCREEN);
    net.stream(&[SCREEN], 60);
    let before = net.left.target_bitrate();

    net.join(PathId(1));
    net.join(PathId(2));
    net.stream(&[SCREEN], 120);

    assert!(net.left.is_path_validated(PathId(1)) && net.left.is_path_validated(PathId(2)));
    assert!(net.right.is_path_validated(right(PathId(1))));
    assert!(net.right.is_path_validated(right(PathId(2))));
    assert_eq!(net.left.active_path(), PathId(0));
    assert_eq!(net.right.active_path(), PathId(0));
    assert!(net.left_seen.path_changes.is_empty());
    assert!(net.right_seen.path_changes.is_empty());
    assert!(
        net.left.target_bitrate() >= before,
        "the estimate fell from {before:?} to {:?}",
        net.left.target_bitrate()
    );
    let probed = |path| {
        net.right_seen
            .received
            .iter()
            .any(|(arrival, header)| *arrival == path && header.kind == PacketKind::Probe)
    };
    assert!(
        probed(right(PathId(1))) && probed(right(PathId(2))),
        "secondary paths are probed"
    );
}

#[test]
fn a_single_path_session_still_migrates_to_a_new_path() {
    let mut net = Net::new(&[PathSpec::symmetric(500), PathSpec::symmetric(1_000)], 1);
    net.open_video(SCREEN);
    net.stream(&[SCREEN], 30);

    let climbed = net.last_bitrate(SCREEN);
    let before = net.left_seen.bitrates.len();
    net.join(PathId(1));

    assert_eq!(net.left_seen.path_changes, vec![PathId(1)]);
    assert_eq!(net.right_seen.path_changes, vec![right(PathId(1))]);
    assert_eq!(net.left.active_path(), PathId(1));
    let after_switch = net.left_seen.bitrates[before..]
        .iter()
        .filter(|(stream, _)| *stream == SCREEN)
        .map(|(_, bitrate)| *bitrate)
        .min()
        .unwrap();
    assert!(
        climbed > Bitrate::STANDARD && after_switch <= Bitrate::STANDARD,
        "the estimate did not restart: {climbed:?} then {after_switch:?}"
    );
    net.stream(&[SCREEN], 10);
    let media_after = net
        .left_seen
        .sent
        .iter()
        .rev()
        .filter(|(_, _, header)| header.kind == PacketKind::Media)
        .take(20);
    assert!(
        media_after
            .into_iter()
            .all(|(_, path, _)| *path == PathId(1))
    );
}

#[test]
fn each_path_runs_its_own_congestion_control() {
    let mut net = Net::new(
        &[
            PathSpec::symmetric(1_000).limited(4_000_000),
            PathSpec::symmetric(1_000),
        ],
        2,
    );
    net.open_video(SCREEN);
    net.open_video(CAMERA);
    net.join(PathId(1));
    net.left.assign_stream(CAMERA, PathId(1), net.now).unwrap();

    net.stream(&[SCREEN, CAMERA], 360);

    let slow = net.left.path_metrics(PathId(0), net.now).unwrap();
    let fast = net.left.path_metrics(PathId(1), net.now).unwrap();
    assert!(
        slow.target_bitrate.bits_per_second() <= 6_000_000,
        "the 4 Mbit/s path kept {:?}",
        slow.target_bitrate
    );
    assert!(
        fast.target_bitrate >= Bitrate::STANDARD,
        "the clean path was dragged down to {:?}",
        fast.target_bitrate
    );
    assert!(net.last_bitrate(CAMERA) > net.last_bitrate(SCREEN));
}

#[test]
fn a_stream_moved_to_a_faster_path_arrives_in_order() {
    let mut net = Net::new(
        &[PathSpec::symmetric(30_000), PathSpec::symmetric(1_000)],
        2,
    );
    net.open_video(SCREEN);
    net.join(PathId(1));
    net.run_for(Duration::from_secs(1));
    net.stream(&[SCREEN], 60);

    let moved_at = net.now;
    net.left.assign_stream(SCREEN, PathId(1), net.now).unwrap();
    assert_eq!(net.left.stream_path(SCREEN), Some(PathId(1)));
    net.stream(&[SCREEN], 60);
    net.run_for(Duration::from_millis(200));

    let first_on_new_path = net
        .left_seen
        .sent
        .iter()
        .find(|(_, path, header)| *path == PathId(1) && header.kind == PacketKind::Media)
        .map(|(at, _, _)| *at)
        .unwrap();
    assert!(
        first_on_new_path.saturating_elapsed_since(moved_at) >= Duration::from_millis(25),
        "the new path did not wait for the old one to drain"
    );
    let arrivals: Vec<_> = net
        .right_seen
        .received
        .iter()
        .filter(|(_, header)| is_media_of(header, SCREEN))
        .map(|(_, header)| header.sequence)
        .collect();
    assert!(
        arrivals
            .windows(2)
            .all(|pair| pair[0].distance_to(pair[1]) > 0),
        "media overtook itself during the handoff"
    );
    let nacks = net
        .right_seen
        .sent
        .iter()
        .filter(|(_, _, header)| header.kind == PacketKind::Nack)
        .count();
    assert_eq!(
        nacks, 0,
        "the receiver asked for datagrams that were only late"
    );
    let presented = net
        .right_seen
        .presented
        .iter()
        .filter(|(at, _)| at.is_after(moved_at))
        .count();
    assert!(presented >= 55, "only {presented} frames after the handoff");
}

#[test]
fn a_quiet_active_path_hands_over_to_a_live_one() {
    let mut net = Net::new(&[PathSpec::symmetric(1_000), PathSpec::symmetric(2_000)], 2);
    net.open_video(SCREEN);
    net.join(PathId(1));
    net.stream(&[SCREEN], 60);

    net.paths[0].up = false;
    let outage = net.now;
    net.stream(&[SCREEN], 300);

    assert_eq!(net.left.active_path(), PathId(1));
    assert_eq!(net.right.active_path(), right(PathId(1)));
    assert!(!net.left.is_path_validated(PathId(0)));
    assert!(!net.right.is_path_validated(PathId(0)));
    assert_eq!(net.left_seen.path_changes, vec![PathId(1)]);
    assert_eq!(net.right_seen.path_changes, vec![right(PathId(1))]);
    assert_eq!(net.left_seen.peer_dead + net.right_seen.peer_dead, 0);
    let recovered = outage.saturating_add(PeerSession::PATH_SILENCE + Duration::from_secs(1));
    assert!(
        net.right_seen
            .presented
            .iter()
            .any(|(at, _)| at.is_after(recovered)),
        "no frame arrived after the handover"
    );
}

#[test]
fn closing_the_active_path_hands_over_at_once() {
    let mut net = Net::new(&[PathSpec::symmetric(1_000), PathSpec::symmetric(2_000)], 2);
    net.open_video(SCREEN);
    net.join(PathId(1));

    net.stream(&[SCREEN], 30);
    let version = net.left.path_set_version();
    assert!(net.left.close_path(PathId(0), net.now).unwrap());
    net.collect();
    assert_eq!(net.left.active_path(), PathId(1));
    assert_eq!(net.left_seen.path_changes, vec![PathId(1)]);
    assert_eq!(net.left.stream_path(SCREEN), Some(PathId(1)));
    assert!(net.left.path_set_version() != version);

    // The right end still uses path 0 for a while; the left end must not take it back.
    let closed_at = net.now;
    net.stream(&[SCREEN], 120);
    assert!(!net.left.is_path_validated(PathId(0)));
    assert!(
        net.right_seen
            .presented
            .iter()
            .filter(|(at, _)| at.is_after(closed_at))
            .count()
            >= 100
    );

    let mut alone = Net::new(&[PathSpec::symmetric(1_000)], 2);
    assert!(!alone.left.close_path(PathId(0), alone.now).unwrap());
    assert_eq!(alone.left.active_path(), PathId(0));
}

#[test]
fn only_the_active_path_moves_the_peer_clock() {
    // The secondary path has the shorter round trip, which the clock filter would prefer, and
    // its one-way delays differ by 3.6 ms, which would read as a 1.8 ms clock offset.
    let lopsided = PathSpec {
        left_to_right: Duration::from_micros(200),
        right_to_left: Duration::from_micros(3_800),
        ..PathSpec::symmetric(0)
    };
    let mut net = Net::new(&[PathSpec::symmetric(5_000), lopsided], 2);
    net.open_video(SCREEN);
    net.join(PathId(1));
    net.stream(&[SCREEN], 180);

    assert!(!net.left_seen.clock_offsets.is_empty());
    assert!(
        net.left_seen
            .clock_offsets
            .iter()
            .all(|offset| offset.abs() < 900),
        "a lopsided secondary path skewed the clock: {:?}",
        net.left_seen.clock_offsets
    );
}

#[test]
fn metrics_describe_each_path_on_its_own() {
    let mut net = Net::new(
        &[
            PathSpec::symmetric(1_000),
            PathSpec::symmetric(5_000).lossy(50),
            PathSpec::symmetric(500),
        ],
        3,
    );
    net.open_video(SCREEN);
    net.open_video(CAMERA);
    net.join(PathId(1));
    net.join(PathId(2));
    net.left.assign_stream(CAMERA, PathId(1), net.now).unwrap();
    net.stream(&[SCREEN, CAMERA], 180);

    let metrics: Vec<_> = net.left.paths(net.now).collect();
    assert_eq!(metrics.len(), 3);
    assert!(metrics[0].active && !metrics[1].active && !metrics[2].active);
    let clean = net.left.path_metrics(PathId(0), net.now).unwrap();
    let lossy = net.left.path_metrics(PathId(1), net.now).unwrap();
    let idle = net.left.path_metrics(PathId(2), net.now).unwrap();

    let millis = |duration: Duration| duration.as_micros();
    assert!(
        (1_500..4_000).contains(&millis(clean.round_trip)),
        "{clean:?}"
    );
    assert!(
        (9_000..14_000).contains(&millis(lossy.round_trip)),
        "{lossy:?}"
    );
    assert!(clean.loss_rate.proportion().get() < 10, "{clean:?}");
    assert!(
        (20..120).contains(&lossy.loss_rate.proportion().get()),
        "{lossy:?}"
    );
    assert!(clean.sent_bitrate.is_some() && lossy.sent_bitrate.is_some());
    assert_eq!(idle.sent_bitrate, None, "probes are not paced media");
}

#[test]
fn a_ceiling_caps_a_path_at_once_and_reaches_the_encoder() {
    let mut net = Net::new(&[PathSpec::symmetric(500)], 1);
    net.open_video(SCREEN);
    net.stream(&[SCREEN], 60);
    let cap = Bitrate::from_kilobits_per_second(4_000).unwrap();

    assert!(net.left.set_path_rate_ceiling(PathId(0), Some(cap)));
    assert!(net.left.target_bitrate() <= cap);
    net.collect();
    assert!(net.last_bitrate(SCREEN) <= cap);
    net.stream(&[SCREEN], 120);
    assert!(net.left.target_bitrate() <= cap);

    assert!(net.left.set_path_rate_ceiling(PathId(0), None));
    net.stream(&[SCREEN], 240);
    assert!(
        net.left.target_bitrate() > cap,
        "lifting the cap let nothing climb"
    );
    assert!(!net.left.set_path_rate_ceiling(PathId(9), Some(cap)));
}

#[test]
fn a_stream_can_only_move_to_a_validated_path() {
    let mut net = Net::new(&[PathSpec::symmetric(500)], 2);
    net.open_video(SCREEN);

    assert!(matches!(
        net.left.assign_stream(SCREEN, PathId(4), net.now),
        Err(CoreError::UnknownPath { path: 4 })
    ));
    assert!(matches!(
        net.left.assign_stream(CAMERA, PathId(0), net.now),
        Err(CoreError::UnknownStream { .. })
    ));
}

#[test]
fn lost_feedback_does_not_count_as_loss_on_a_clean_path() {
    // Every report travels on the lossy active path; the clean path's own packets all arrive.
    let mut net = Net::new(
        &[
            PathSpec::symmetric(1_000).lossy(80),
            PathSpec::symmetric(1_000),
        ],
        2,
    );
    net.open_video(SCREEN);
    net.open_video(CAMERA);
    net.join(PathId(1));
    net.left.assign_stream(CAMERA, PathId(1), net.now).unwrap();
    net.stream(&[SCREEN, CAMERA], 240);

    let clean = net.left.path_metrics(PathId(1), net.now).unwrap();
    let lossy = net.left.path_metrics(PathId(0), net.now).unwrap();
    assert!(
        clean.loss_rate.proportion().get() < 10,
        "lost reports read as loss: {clean:?}"
    );
    assert!(lossy.loss_rate.proportion().get() > 30, "{lossy:?}");
}

#[test]
fn a_closed_path_can_come_back_with_clean_figures() {
    let mut net = Net::new(&[PathSpec::symmetric(1_000), PathSpec::symmetric(2_000)], 2);
    net.open_video(SCREEN);
    net.open_video(CAMERA);
    net.join(PathId(1));
    net.left.assign_stream(CAMERA, PathId(1), net.now).unwrap();
    net.stream(&[SCREEN, CAMERA], 60);

    assert!(net.left.close_path(PathId(1), net.now).unwrap());
    assert_eq!(net.left.stream_path(CAMERA), Some(PathId(0)));
    net.stream(&[SCREEN, CAMERA], 30);
    net.join(PathId(1));
    net.left.assign_stream(CAMERA, PathId(1), net.now).unwrap();
    net.stream(&[SCREEN, CAMERA], 120);

    let back = net.left.path_metrics(PathId(1), net.now).unwrap();
    assert!(back.loss_rate.proportion().get() < 10, "{back:?}");
    assert!(back.sent_bitrate.is_some());
}

#[test]
fn an_assignment_returns_with_its_path_after_a_silence() {
    let mut net = Net::new(&[PathSpec::symmetric(1_000), PathSpec::symmetric(2_000)], 2);
    net.open_video(SCREEN);
    net.join(PathId(1));
    net.left.assign_stream(SCREEN, PathId(1), net.now).unwrap();
    net.stream(&[SCREEN], 30);

    net.paths[1].up = false;
    net.stream(&[SCREEN], 240);
    assert!(!net.left.is_path_validated(PathId(1)));
    assert_eq!(net.left.stream_path(SCREEN), Some(PathId(0)));

    net.paths[1].up = true;
    let version = net.left.path_set_version();
    net.join(PathId(1));
    assert_eq!(net.left.stream_path(SCREEN), Some(PathId(1)));
    assert!(net.left.path_set_version() != version);
    let returned_at = net.now;
    net.stream(&[SCREEN], 60);
    assert!(
        net.right_seen
            .presented
            .iter()
            .filter(|(at, _)| at.is_after(returned_at))
            .count()
            >= 55
    );
}

#[test]
fn lowering_the_limit_brings_streams_back_to_the_active_path() {
    let mut net = Net::new(&[PathSpec::symmetric(1_000), PathSpec::symmetric(2_000)], 2);
    net.open_video(SCREEN);
    net.join(PathId(1));
    net.left.assign_stream(SCREEN, PathId(1), net.now).unwrap();
    net.stream(&[SCREEN], 30);

    net.left.set_max_paths(1);
    net.right.set_max_paths(1);
    assert!(!net.left.is_path_validated(PathId(1)));
    assert_eq!(net.left.stream_path(SCREEN), Some(PathId(0)));
    let lowered_at = net.now;
    net.stream(&[SCREEN], 60);
    assert!(
        net.right_seen
            .presented
            .iter()
            .filter(|(at, _)| at.is_after(lowered_at))
            .count()
            >= 50
    );
}

#[test]
fn a_slow_secondary_path_still_gets_a_round_trip() {
    let mut net = Net::new(
        &[
            PathSpec::symmetric(1_000),
            PathSpec::symmetric(1_000),
            PathSpec::symmetric(1_000),
            PathSpec::symmetric(300_000),
        ],
        4,
    );
    net.open_video(SCREEN);
    for path in 1..=3 {
        net.join(PathId(path));
    }
    net.run_for(Duration::from_millis(700));
    net.stream(&[SCREEN], 180);

    let slow = net.left.path_metrics(PathId(3), net.now).unwrap();
    assert!(
        (590_000..700_000).contains(&slow.round_trip.as_micros()),
        "{slow:?}"
    );
}
