#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{LaneView, Route, Router, TrafficClass};
use crate::medium::LaneProfile;
use crate::wire::LaneId;

fn view(lane: u16, profile: LaneProfile, rtt_micros: u32, kbps: u32) -> LaneView {
    LaneView {
        lane: LaneId::new(lane),
        profile,
        rtt_micros,
        bandwidth_kbps: kbps,
        backlog_bytes: 0,
        suspect: false,
    }
}

fn wifi_udp() -> LaneView {
    view(1, LaneProfile::WIFI_DATAGRAM, 3_000, 300_000)
}
fn usb() -> LaneView {
    view(2, LaneProfile::USB_ACCESSORY, 500, 280_000)
}
fn bluetooth() -> LaneView {
    view(3, LaneProfile::BLUETOOTH_RFCOMM, 30_000, 1_600)
}

#[test]
fn control_takes_the_lane_that_delivers_first_counting_its_queue() {
    let mut router = Router::default();
    let lanes = [wifi_udp(), usb(), bluetooth()];
    assert_eq!(
        router.route(TrafficClass::Control, 64, &lanes, 0),
        Some(Route::One(LaneId::new(2)))
    );
    let busy_usb = LaneView {
        backlog_bytes: 1 << 20,
        ..usb()
    };
    assert_eq!(
        router.route(
            TrafficClass::Control,
            64,
            &[wifi_udp(), busy_usb, bluetooth()],
            0
        ),
        Some(Route::One(LaneId::new(1)))
    );
}

#[test]
fn input_is_doubled_only_when_the_best_lane_can_lose_it() {
    let mut router = Router::default();
    assert_eq!(
        router.route(TrafficClass::Input, 32, &[wifi_udp(), usb()], 0),
        Some(Route::One(LaneId::new(2)))
    );
    assert_eq!(
        router.route(TrafficClass::Input, 32, &[wifi_udp(), bluetooth()], 0),
        Some(Route::Two(LaneId::new(1), LaneId::new(3)))
    );
}

#[test]
fn video_stays_pinned_until_a_better_lane_has_held_for_the_dwell() {
    let mut router = Router::default();
    let lanes = [wifi_udp(), bluetooth()];
    assert_eq!(
        router.route(TrafficClass::Video, 1_200, &lanes, 0),
        Some(Route::One(LaneId::new(1)))
    );
    let with_usb = [wifi_udp(), bluetooth(), usb()];
    assert_eq!(
        router.route(TrafficClass::Video, 1_200, &with_usb, 1_000),
        Some(Route::One(LaneId::new(1)))
    );
    assert_eq!(
        router.route(
            TrafficClass::Video,
            1_200,
            &with_usb,
            1_000 + Router::SWITCH_DWELL_MICROS
        ),
        Some(Route::One(LaneId::new(2)))
    );
    assert_eq!(
        router.pinned_lane(TrafficClass::Video),
        Some(LaneId::new(2))
    );
}

#[test]
fn video_leaves_a_lane_that_disappears_at_once() {
    let mut router = Router::default();
    router.route(TrafficClass::Video, 1_200, &[usb(), wifi_udp()], 0);
    assert_eq!(
        router.route(TrafficClass::Video, 1_200, &[wifi_udp()], 10),
        Some(Route::One(LaneId::new(1)))
    );
}

#[test]
fn a_classifier_reads_llts_headers() {
    use llts_wire::packet::{PacketFlags, PacketHeader, PacketKind};
    use llts_wire::{
        FrameId, MediaTimestamp, MonotonicMicros, ProtocolVersion, SequenceNumber, SessionTag,
        StreamClass, StreamId,
    };
    let header = |kind, class| PacketHeader {
        version: ProtocolVersion::CURRENT,
        kind,
        flags: PacketFlags::empty(),
        stream: StreamId::compose(SessionTag::new(1), class, 0),
        sequence: SequenceNumber::new(0),
        frame: FrameId::new(0),
        timestamp: MediaTimestamp::new(0),
        packet_index: 0,
        packet_count: 1,
        departure: MonotonicMicros::new(0),
        payload_offset: 0,
    };
    let classify = |kind, class| {
        let mut bytes = [0u8; 64];
        header(kind, class).write_into(&mut bytes).unwrap();
        TrafficClass::of_llts_datagram(&bytes).unwrap()
    };
    assert_eq!(
        classify(PacketKind::Media, StreamClass::Video),
        TrafficClass::Video
    );
    assert_eq!(
        classify(PacketKind::Repair, StreamClass::Video),
        TrafficClass::Video
    );
    assert_eq!(
        classify(PacketKind::Control, StreamClass::Input),
        TrafficClass::Input
    );
    assert_eq!(
        classify(PacketKind::Control, StreamClass::Data),
        TrafficClass::Data
    );
    assert_eq!(
        classify(PacketKind::Nack, StreamClass::Video),
        TrafficClass::Control
    );
}
