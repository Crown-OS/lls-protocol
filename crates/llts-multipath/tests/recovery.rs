#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

//! Lane loss, lost control messages and misuse: the session recovers or refuses.

mod support;

use llts_multipath::MultipathError;
use llts_multipath::crypto::Role;
use llts_multipath::medium::LaneProfile;
use llts_multipath::route::TrafficClass;
use llts_multipath::session::{
    MultipathSession, ObjectDirection, ObjectOutcome, Output, SessionConfig, Tuning,
};
use llts_multipath::wire::LaneId;
use support::{MIB, Rig, payload, secret};

const USB: LaneId = LaneId::FIRST;

fn verified(
    finished: &[(
        llts_multipath::object::ObjectId,
        ObjectDirection,
        ObjectOutcome,
    )],
) -> usize {
    finished
        .iter()
        .filter(|(_, _, outcome)| *outcome == ObjectOutcome::Verified)
        .count()
}

fn usb_and_wifi() -> Rig {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig.invite(LaneProfile::WIFI_STREAM, 200_000, 2_000);
    rig.run_until(1_000_000, 100, |rig| {
        rig.side_a.authenticated.len() == 2 && rig.side_b.authenticated.len() == 2
    });
    rig
}

#[test]
fn a_detached_lane_never_comes_back() {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig.a.detach_lane(USB);
    let attached = rig.a.attach_lane(USB, LaneProfile::USB_ACCESSORY, rig.now);
    assert!(matches!(attached, Err(MultipathError::LaneRetired(USB))));
}

/// Runs until the receiver has sent its verdict, then cuts USB. With `on_the_wire`, the verdict
/// has already left the outbox for the socket, so the cut loses it.
fn cut_after_the_verdict(on_the_wire: bool) -> (Rig, u64) {
    let mut rig = usb_and_wifi();
    let object = rig.offer(payload(2 * MIB));
    rig.run_until(5_000_000, 100, |rig| verified(&rig.side_b.finished) == 1);
    if on_the_wire {
        rig.step();
        rig.now += 100;
    }
    rig.cut(USB);
    assert_eq!(
        verified(&rig.side_a.finished),
        0,
        "the verdict crossed before the cut"
    );
    let cut_at = rig.now;
    rig.run_until(5_000_000, 100, |rig| verified(&rig.side_a.finished) == 1);
    assert_eq!(rig.side_b.received[&object], payload(2 * MIB));
    (rig, cut_at)
}

#[test]
fn a_verdict_queued_on_a_dying_lane_moves_to_another() {
    let (rig, cut_at) = cut_after_the_verdict(false);
    assert!(rig.now - cut_at < 10_000, "took {} µs", rig.now - cut_at);
}

#[test]
fn a_verdict_lost_on_the_wire_is_sent_again() {
    let (rig, cut_at) = cut_after_the_verdict(true);
    assert!(
        rig.now - cut_at >= 900_000,
        "the sender finished in {} µs, before any resend",
        rig.now - cut_at
    );
}

#[test]
fn acknowledgements_lost_with_a_lane_are_sent_again() {
    let mut rig = usb_and_wifi();
    let bytes = payload(8 * MIB);
    let object = rig.offer(bytes.clone());
    rig.run_until(2_000_000, 100, |rig| {
        rig.side_b
            .received
            .get(&object)
            .is_some_and(|received| received[..MIB] == bytes[..MIB])
    });
    rig.cut(USB);
    rig.run_until(10_000_000, 100, |rig| {
        verified(&rig.side_a.finished) == 1 && verified(&rig.side_b.finished) == 1
    });
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn both_ends_can_offer_at_once() {
    let mut rig = usb_and_wifi();
    let from_initiator = rig.offer(payload(MIB));
    let from_responder = rig.offer_from_responder(payload(3 * MIB / 2));
    assert_ne!(from_initiator, from_responder);
    rig.run_until(5_000_000, 100, |rig| {
        verified(&rig.side_a.finished) == 2 && verified(&rig.side_b.finished) == 2
    });
    assert_eq!(rig.side_b.received[&from_initiator], payload(MIB));
    assert_eq!(rig.side_a.received[&from_responder], payload(3 * MIB / 2));
}

#[test]
fn bulk_packets_are_refused() {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    let sent = rig
        .a
        .send_packet(TrafficClass::Bulk, b"file bytes", rig.now);
    assert!(matches!(sent, Err(MultipathError::BulkNeedsObject)));
}

#[test]
fn a_datagram_lane_survives_a_lost_hello_and_replays() {
    let config = |role| SessionConfig {
        role,
        secret: secret(),
        tuning: Tuning::default(),
    };
    let mut initiator = MultipathSession::new(config(Role::Initiator));
    let mut responder = MultipathSession::new(config(Role::Responder));
    let profile = LaneProfile::WIFI_DATAGRAM;
    initiator.attach_lane(USB, profile, 0).unwrap();
    responder.attach_lane(USB, profile, 0).unwrap();

    let _lost_hello = initiator.poll_transmit(USB, 0).unwrap().unwrap();
    initiator
        .send_packet(TrafficClass::Control, b"llts control", 0)
        .unwrap();
    let packet = initiator.poll_transmit(USB, 0).unwrap().unwrap();

    responder
        .receive_frame(USB, &mut packet.clone(), 0)
        .unwrap();
    responder
        .receive_frame(USB, &mut packet.clone(), 0)
        .unwrap();
    let mut forged = packet;
    if let Some(last) = forged.last_mut() {
        *last ^= 1;
    }
    responder.receive_frame(USB, &mut forged, 0).unwrap();

    let outputs: Vec<Output> = std::iter::from_fn(|| responder.poll_output()).collect();
    let authenticated = outputs
        .iter()
        .filter(|output| matches!(output, Output::LaneAuthenticated(USB)))
        .count();
    let packets = outputs
        .iter()
        .filter(|output| matches!(output, Output::Packet { .. }))
        .count();
    assert_eq!((authenticated, packets), (1, 1));
}
