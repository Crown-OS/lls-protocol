#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{LaneEstimator, Outbox, OutgoingFrame, Turn};
use crate::medium::LaneProfile;
use crate::route::TrafficClass;
use crate::wire::FrameKind;

fn frame(class: TrafficClass, len: usize) -> OutgoingFrame {
    OutgoingFrame::new(FrameKind::Packet, class, &vec![0; len])
}

fn class_of(turn: Option<Turn>) -> Option<TrafficClass> {
    match turn? {
        Turn::Frame(frame) => Some(frame.class),
        Turn::Bulk => Some(TrafficClass::Bulk),
    }
}

#[test]
fn urgent_classes_go_first() {
    let mut outbox = Outbox::default();
    outbox.push(frame(TrafficClass::Video, 1_000), usize::MAX);
    outbox.push(frame(TrafficClass::Data, 100), usize::MAX);
    outbox.push(frame(TrafficClass::Input, 10), usize::MAX);
    outbox.push(frame(TrafficClass::Control, 10), usize::MAX);
    assert_eq!(class_of(outbox.next(true)), Some(TrafficClass::Control));
    assert_eq!(class_of(outbox.next(true)), Some(TrafficClass::Input));
    assert_eq!(class_of(outbox.next(true)), Some(TrafficClass::Video));
    assert_eq!(class_of(outbox.next(true)), Some(TrafficClass::Data));
    assert_eq!(class_of(outbox.next(true)), Some(TrafficClass::Bulk));
    assert_eq!(class_of(outbox.next(false)), None);
}

#[test]
fn bulk_gets_a_turn_under_steady_video() {
    let mut outbox = Outbox::default();
    let mut bulk_turns = 0;
    for _ in 0..1_000 {
        outbox.push(frame(TrafficClass::Video, 1_200), usize::MAX);
        if outbox.next(true) == Some(Turn::Bulk) {
            bulk_turns += 1;
        }
    }
    assert!(bulk_turns >= 1_000 * 1_200 / Outbox::LOW_PRIORITY_TURN_BYTES - 1);
}

#[test]
fn stale_video_is_dropped_oldest_first() {
    let mut outbox = Outbox::default();
    for _ in 0..10 {
        outbox.push(frame(TrafficClass::Video, 1_000), 4_100);
    }
    assert_eq!(outbox.dropped(), 6);
    assert!(outbox.queued_bytes(TrafficClass::Video) <= 4_100);
}

#[test]
fn the_first_delivery_replaces_the_hint_and_a_stall_caps_it() {
    let mut estimator = LaneEstimator::from_profile(&LaneProfile::BLUETOOTH_RFCOMM);
    assert!(!estimator.is_measured());
    estimator.observe_delivery(1 << 20, 4_000_000);
    assert!(estimator.is_measured());
    assert_eq!(estimator.bandwidth_kbps(), 2_097);
    estimator.cap_delivery(1 << 20, 8_000_000);
    assert_eq!(estimator.bandwidth_kbps(), 1_048);
}
