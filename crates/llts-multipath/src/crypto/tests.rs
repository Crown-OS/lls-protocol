#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::nonce::extend_counter;
use super::{LaneOpener, LaneSealer, ReplayWindow, Role, SessionSecret};
use crate::MultipathError;
use crate::medium::Delivery;
use crate::route::TrafficClass;
use crate::wire::{FrameHeader, FrameKind, LaneId};

fn pair(delivery: Delivery) -> (LaneSealer, LaneOpener) {
    let secret = SessionSecret::from_bytes([7; 32]);
    let lane = LaneId::new(3);
    let key = secret.lane_key(Role::Initiator, lane);
    (
        LaneSealer::new(&key, lane),
        LaneOpener::new(&key, lane, delivery),
    )
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut frame = vec![0; FrameHeader::LEN];
    frame.extend_from_slice(body);
    frame
}

#[test]
fn a_sealed_frame_opens_once_on_an_ordered_lane() {
    let (mut sealer, mut opener) = pair(Delivery::Ordered);
    let mut sealed = frame(b"keypress");
    sealer
        .seal(FrameKind::Packet, TrafficClass::Input, &mut sealed)
        .unwrap();
    let mut replay = sealed.clone();
    let (header, body) = opener.open(&mut sealed).unwrap();
    assert_eq!(header.class(), TrafficClass::Input);
    assert_eq!(body, b"keypress");
    assert!(matches!(
        opener.open(&mut replay),
        Err(MultipathError::SequenceDesync { .. })
    ));
}

#[test]
fn a_tampered_header_fails_authentication() {
    let (mut sealer, mut opener) = pair(Delivery::Ordered);
    let mut sealed = frame(b"payload");
    sealer
        .seal(FrameKind::Packet, TrafficClass::Video, &mut sealed)
        .unwrap();
    sealed[6] = TrafficClass::Control.as_byte();
    assert!(matches!(
        opener.open(&mut sealed),
        Err(MultipathError::NotAuthentic)
    ));
}

#[test]
fn datagrams_open_out_of_order_but_never_twice() {
    let (mut sealer, mut opener) = pair(Delivery::Datagram);
    let mut frames: Vec<Vec<u8>> = (0..4u8)
        .map(|index| {
            let mut sealed = frame(&[index]);
            sealer
                .seal(FrameKind::Packet, TrafficClass::Video, &mut sealed)
                .unwrap();
            sealed
        })
        .collect();
    let replay = frames[2].clone();
    for index in [3usize, 0, 2, 1] {
        let (_, body) = opener.open(&mut frames[index]).unwrap();
        assert_eq!(body, &[u8::try_from(index).unwrap()]);
    }
    let mut replay = replay;
    assert!(matches!(
        opener.open(&mut replay),
        Err(MultipathError::Replayed { .. })
    ));
}

#[test]
fn directions_and_lanes_get_distinct_keys() {
    let secret = SessionSecret::from_bytes([1; 32]);
    let lane = LaneId::new(1);
    assert_ne!(
        secret.lane_key(Role::Initiator, lane),
        secret.lane_key(Role::Responder, lane)
    );
    assert_ne!(
        secret.lane_key(Role::Initiator, lane),
        secret.lane_key(Role::Initiator, LaneId::new(2))
    );
}

#[test]
fn a_hello_proves_the_key_and_names_the_session() {
    let secret = SessionSecret::from_bytes([9; 32]);
    let lane = LaneId::new(4);
    let key = secret.lane_key(Role::Responder, lane);
    let mut sealer = LaneSealer::new(&key, lane);
    let mut hello = sealer.seal_hello(&secret.session_tag()).unwrap();

    let (named_lane, tag) = LaneOpener::peek_hello(&hello).unwrap();
    assert_eq!(named_lane, lane);
    assert_eq!(tag, secret.session_tag());

    let mut opener = LaneOpener::new(&key, lane, Delivery::Ordered);
    opener
        .open_hello(&mut hello, &secret.session_tag())
        .unwrap();

    let stranger = SessionSecret::from_bytes([10; 32]);
    let mut forged = LaneSealer::new(&stranger.lane_key(Role::Responder, lane), lane)
        .seal_hello(&secret.session_tag())
        .unwrap();
    let mut opener = LaneOpener::new(&key, lane, Delivery::Ordered);
    assert!(matches!(
        opener.open_hello(&mut forged, &secret.session_tag()),
        Err(MultipathError::NotAuthentic)
    ));
}

#[test]
fn counters_extend_across_the_32_bit_boundary() {
    assert_eq!(extend_counter(0, 5), 5);
    assert_eq!(extend_counter(0xFFFF_FFF0, 3), 0x1_0000_0003);
    assert_eq!(extend_counter(0x1_0000_0003, 0xFFFF_FFF0), 0xFFFF_FFF0);
}

#[test]
fn the_replay_window_accepts_each_counter_once() {
    let mut window = ReplayWindow::new();
    for counter in [0, 5, 3, 900, 4] {
        assert!(window.admits(counter));
        window.record(counter);
        assert!(!window.admits(counter));
    }
    window.record(10_000);
    assert!(!window.admits(10_000 - ReplayWindow::DEPTH - 1));
}
