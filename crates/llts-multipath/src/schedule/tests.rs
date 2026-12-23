#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use std::collections::VecDeque;

use super::{ChunkScheduler, MarginalContributionProbe, ProbeAction};
use crate::medium::LaneProfile;
use crate::object::{AttemptId, ChunkLayout};
use crate::wire::LaneId;

/// A lane in the simulation: sends its queue one chunk at a time at `kbps`, then the
/// acknowledgement takes `rtt_micros / 2` to come back.
struct SimLane {
    id: LaneId,
    profile: LaneProfile,
    kbps: u64,
    rtt_micros: u64,
    queue: VecDeque<(u32, u32, AttemptId)>,
    busy_until: u64,
    acks: Vec<(u64, u32, AttemptId)>,
    alive: bool,
}

impl SimLane {
    fn new(id: u16, profile: LaneProfile, kbps: u64, rtt_micros: u64) -> Self {
        Self {
            id: LaneId::new(id),
            profile,
            kbps,
            rtt_micros,
            queue: VecDeque::new(),
            busy_until: 0,
            acks: Vec::new(),
            alive: true,
        }
    }
}

struct Outcome {
    finished_at: u64,
    delivered_by: Vec<u64>,
}

fn run(layout: ChunkLayout, lanes: &mut [SimLane], step_micros: u64) -> Outcome {
    let mut scheduler = ChunkScheduler::new(layout);
    for lane in lanes.iter() {
        scheduler.add_lane(lane.id, &lane.profile);
    }
    let mut now = 0;
    while !scheduler.is_complete() {
        assert!(now < 600_000_000, "the simulation did not finish");
        for lane in lanes.iter_mut() {
            while let Some(assignment) = scheduler.next_assignment(lane.id, now) {
                lane.queue
                    .push_back((assignment.index, assignment.len, assignment.attempt));
            }
            lane.queue
                .retain(|(index, _, attempt)| scheduler.is_live(*index, lane.id, *attempt));
            if lane.busy_until <= now
                && let Some((index, len, attempt)) = lane.queue.pop_front()
            {
                scheduler.attempt_started(index, lane.id, attempt, now);
                let sending = u64::from(len) * 8_000 / lane.kbps;
                lane.busy_until = now + sending;
                if lane.alive {
                    lane.acks
                        .push((lane.busy_until + lane.rtt_micros / 2, index, attempt));
                }
            }
            let (due, later): (Vec<_>, Vec<_>) =
                lane.acks.drain(..).partition(|(at, _, _)| *at <= now);
            lane.acks = later;
            for (_, index, attempt) in due {
                scheduler.on_delivered(index, lane.id, Some(attempt), now);
            }
        }
        scheduler.detect_stalls(now);
        now += step_micros;
    }
    let delivered_by = lanes
        .iter()
        .map(|lane| {
            scheduler
                .lane_stats()
                .find(|stats| stats.lane == lane.id)
                .map_or(0, |stats| stats.delivered_bytes)
        })
        .collect();
    Outcome {
        finished_at: now,
        delivered_by,
    }
}

const MIB: u64 = 1 << 20;

#[test]
fn one_lane_carries_everything() {
    let layout = ChunkLayout::for_len(8 * MIB).unwrap();
    let mut lanes = [SimLane::new(1, LaneProfile::USB_ACCESSORY, 280_000, 500)];
    let outcome = run(layout, &mut lanes, 1_000);
    assert_eq!(outcome.delivered_by, vec![8 * MIB]);
}

#[test]
fn a_slow_lane_helps_but_never_holds_up_the_tail() {
    let layout = ChunkLayout::for_len(64 * MIB).unwrap();
    let mut alone = [SimLane::new(1, LaneProfile::WIFI_STREAM, 200_000, 4_000)];
    let fast_alone = run(layout, &mut alone, 1_000).finished_at;

    let mut lanes = [
        SimLane::new(1, LaneProfile::WIFI_STREAM, 200_000, 4_000),
        SimLane::new(2, LaneProfile::USB_ACCESSORY, 280_000, 500),
        SimLane::new(3, LaneProfile::BLUETOOTH_RFCOMM, 1_600, 30_000),
    ];
    let outcome = run(layout, &mut lanes, 1_000);
    assert!(
        outcome.finished_at * 100 < fast_alone * 50,
        "three lanes took {} µs, Wi-Fi alone {fast_alone} µs",
        outcome.finished_at
    );
    let ideal = 64 * MIB * 8_000 / (200_000 + 280_000 + 1_600);
    assert!(
        outcome.finished_at < ideal * 115 / 100,
        "took {} µs against an ideal of {ideal} µs",
        outcome.finished_at
    );
}

#[test]
fn a_dead_lane_hands_its_chunks_to_the_others() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut lanes = [
        SimLane::new(1, LaneProfile::USB_ACCESSORY, 280_000, 500),
        SimLane::new(2, LaneProfile::WIFI_STREAM, 200_000, 4_000),
    ];
    lanes[0].alive = false;
    let outcome = run(layout, &mut lanes, 1_000);
    assert_eq!(outcome.delivered_by[1], 16 * MIB);
}

#[test]
fn a_stalled_lane_is_suspect_and_its_chunk_goes_first() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let usb = LaneId::new(1);
    let wifi = LaneId::new(2);
    scheduler.add_lane(usb, &LaneProfile::USB_ACCESSORY);
    scheduler.add_lane(wifi, &LaneProfile::WIFI_STREAM);

    let first = scheduler.next_assignment(usb, 0).unwrap();
    scheduler.attempt_started(first.index, usb, first.attempt, 0);
    let stalled = scheduler.detect_stalls(10_000_000);
    assert_eq!(stalled, vec![(first.index, usb)]);
    assert!(scheduler.next_assignment(usb, 10_000_000).is_none());
    assert_eq!(
        scheduler.next_assignment(wifi, 10_000_000).unwrap().index,
        first.index
    );
    let usb_stats = |scheduler: &ChunkScheduler| {
        scheduler
            .lane_stats()
            .find(|stats| stats.lane == usb)
            .unwrap()
    };
    assert!(usb_stats(&scheduler).suspect);
    scheduler.observe_rtt(usb, 500);
    assert!(!usb_stats(&scheduler).suspect);
    assert!(
        usb_stats(&scheduler).bandwidth_kbps < 1_000,
        "the stall caps the estimate, so the tail guard keeps USB off for now"
    );
}

#[test]
fn only_the_fastest_lane_of_a_radio_takes_bulk() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    scheduler.add_lane(LaneId::new(1), &LaneProfile::WIFI_STREAM);
    scheduler.add_lane(LaneId::new(2), &LaneProfile::WIFI_DIRECT_STREAM);
    assert!(scheduler.next_assignment(LaneId::new(2), 0).is_none());
    assert!(scheduler.next_assignment(LaneId::new(1), 0).is_some());
}

#[test]
fn the_tail_is_duplicated_onto_a_faster_idle_lane() {
    let layout = ChunkLayout::for_len(2 * 64 * 1024).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let slow = LaneId::new(1);
    let fast = LaneId::new(2);
    scheduler.add_lane(slow, &LaneProfile::BLUETOOTH_RFCOMM);
    scheduler.add_lane(fast, &LaneProfile::USB_ACCESSORY);
    let held = scheduler.next_assignment(fast, 0).unwrap();
    let other = scheduler.next_assignment(fast, 0);
    assert!(other.is_none(), "an unmeasured lane holds one chunk");
    scheduler.on_delivered(held.index, fast, Some(held.attempt), 2_000);
    let second = scheduler.next_assignment(fast, 2_000).unwrap();
    assert!(!second.duplicate);
    let copy = scheduler.next_assignment(slow, 2_000);
    assert!(copy.is_none(), "Bluetooth would finish later than USB");
}

#[test]
fn the_probe_parks_a_lane_after_two_harmful_windows() {
    let lane = LaneId::new(3);
    let mut probe = MarginalContributionProbe::new(0);
    let mut delivered = 0;
    let mut now = 0;
    let mut parked = false;
    for _ in 0..200 {
        now += 100_000;
        delivered += if probe.is_measuring() { 2_000 } else { 1_000 };
        if let ProbeAction::Park(parked_lane) = probe.poll(now, delivered, Some(lane)) {
            assert_eq!(parked_lane, lane);
            parked = true;
            break;
        }
    }
    assert!(parked);
}

#[test]
fn a_suspended_lane_keeps_the_chunk_it_started_and_gives_back_the_rest() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let usb = LaneId::new(1);
    scheduler.add_lane(usb, &LaneProfile::USB_ACCESSORY);
    let first = scheduler.next_assignment(usb, 0).unwrap();
    scheduler.attempt_started(first.index, usb, first.attempt, 100);
    scheduler.on_delivered(first.index, usb, Some(first.attempt), 4_000);
    let started = scheduler.next_assignment(usb, 4_000).unwrap();
    let queued = scheduler.next_assignment(usb, 4_000).unwrap();
    scheduler.attempt_started(started.index, usb, started.attempt, 4_100);
    assert_eq!(scheduler.set_suspended(usb, true), vec![queued.index]);
    assert!(scheduler.is_live(started.index, usb, started.attempt));
    assert!(!scheduler.is_live(queued.index, usb, queued.attempt));
}

#[test]
fn a_late_ack_for_an_old_attempt_does_not_time_the_new_one() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let usb = LaneId::new(1);
    scheduler.add_lane(usb, &LaneProfile::USB_ACCESSORY);
    let old = scheduler.next_assignment(usb, 0).unwrap();
    scheduler.set_available(usb, false);
    scheduler.set_available(usb, true);
    let new = scheduler.next_assignment(usb, 0).unwrap();
    assert_eq!(new.index, old.index);
    assert_ne!(new.attempt, old.attempt);
    scheduler.on_delivered(old.index, usb, Some(old.attempt), 10);
    let stats = scheduler.lane_stats().next().unwrap();
    assert_eq!(
        stats.bandwidth_kbps,
        LaneProfile::USB_ACCESSORY.bandwidth_hint_kbps
    );
    assert_eq!(stats.inflight_chunks, 0);
}

/// A scheduler for an object of `len` bytes whose USB lane has one measurement of 280 Mbit/s.
fn measured_usb_for(len: u64) -> (ChunkScheduler, LaneId) {
    let layout = ChunkLayout::for_len(len).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let usb = LaneId::new(1);
    scheduler.add_lane(usb, &LaneProfile::USB_ACCESSORY);
    let first = scheduler.next_assignment(usb, 0).unwrap();
    scheduler.attempt_started(first.index, usb, first.attempt, 0);
    let micros = u64::from(first.len) * 8_000 / 280_000;
    scheduler.on_delivered(first.index, usb, Some(first.attempt), micros);
    (scheduler, usb)
}

fn measured_usb() -> (ChunkScheduler, LaneId) {
    measured_usb_for(16 * MIB)
}

#[test]
fn other_objects_on_a_lane_count_against_its_limit() {
    let (mut scheduler, usb) = measured_usb();
    scheduler.set_lane_load(usb, 0, 64 * MIB);
    assert!(
        scheduler.next_assignment(usb, 0).is_some(),
        "each object keeps one chunk on a lane"
    );
    assert!(scheduler.next_assignment(usb, 0).is_none());
    scheduler.set_lane_load(usb, 0, 0);
    assert!(scheduler.next_assignment(usb, 0).is_some());
}

#[test]
fn small_chunks_get_room_next_to_large_ones() {
    let taken_beside = |other_bytes: u64| {
        let (mut scheduler, usb) = measured_usb_for(MIB);
        scheduler.set_lane_load(usb, 0, other_bytes);
        let mut taken = 0;
        while scheduler.next_assignment(usb, 0).is_some() {
            taken += 1;
        }
        taken
    };
    assert!(
        taken_beside(4 * MIB) > 1,
        "4 MiB of large chunks leave room in the lane's byte budget"
    );
    assert_eq!(
        taken_beside(6 * MIB),
        1,
        "a full lane still gives each object one chunk"
    );
}

#[test]
fn the_probe_lets_go_when_no_other_lane_works() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let usb = LaneId::new(1);
    let wifi = LaneId::new(2);
    scheduler.add_lane(usb, &LaneProfile::USB_ACCESSORY);
    scheduler.add_lane(wifi, &LaneProfile::WIFI_STREAM);
    scheduler.set_suspended(wifi, true);
    assert!(!scheduler.lift_probe_holds());
    scheduler.remove_lane(usb);
    assert!(scheduler.next_assignment(wifi, 0).is_none());
    assert!(scheduler.lift_probe_holds());
    assert!(scheduler.next_assignment(wifi, 0).is_some());
}

#[test]
fn the_window_caps_distinct_chunks_out() {
    let (mut scheduler, usb) = measured_usb();
    scheduler.set_window(2);
    let first = scheduler.next_assignment(usb, 0).unwrap();
    assert!(scheduler.next_assignment(usb, 0).is_some());
    assert!(
        scheduler.next_assignment(usb, 0).is_none(),
        "the lane has room, the window does not"
    );
    scheduler.on_delivered(first.index, usb, Some(first.attempt), 4_000);
    assert!(scheduler.next_assignment(usb, 4_000).is_some());
}

#[test]
fn a_chunk_overdue_on_a_lane_does_not_go_back_to_it() {
    let (mut scheduler, usb) = measured_usb();
    let late = scheduler.next_assignment(usb, 0).unwrap();
    scheduler.attempt_started(late.index, usb, late.attempt, 0);
    scheduler.detect_stalls(10_000_000);
    scheduler.observe_rtt(usb, 500);
    let next = scheduler.next_assignment(usb, 10_000_000).unwrap();
    assert_ne!(next.index, late.index);
    assert!(scheduler.is_live(late.index, usb, late.attempt));
}
