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
    let attached = rig.a.challenge_lane(USB, LaneProfile::USB_ACCESSORY);
    assert!(matches!(attached, Err(MultipathError::LaneRetired(USB))));
}

/// Runs until the receiver has sent its verdict, then cuts USB. With `on_the_wire`, the verdict
/// has already left the outbox for the socket, so the cut loses it.
///
/// The receiver holds every write until the sender has heard that every chunk arrived, so the
/// verdict is the only message the cut can lose, and no chunk needs sending again.
fn cut_after_the_verdict(on_the_wire: bool) -> (Rig, u64) {
    let mut rig = usb_and_wifi();
    rig.side_b.unwritten = Some(Vec::new());
    let object = rig.offer(payload(2 * MIB));
    rig.run_until(5_000_000, 100, |rig| {
        rig.side_b
            .unwritten
            .as_ref()
            .is_some_and(|unwritten| unwritten.len() == 32)
    });
    for _ in 0..100 {
        rig.step();
        rig.now += 100;
    }
    for chunk in rig.side_b.unwritten.take().unwrap() {
        let start = chunk.offset as usize;
        rig.side_b.received.get_mut(&chunk.object).unwrap()[start..start + chunk.bytes.len()]
            .copy_from_slice(&chunk.bytes);
        rig.b
            .chunk_stored(chunk.object, chunk.index, rig.now)
            .unwrap();
    }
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
    support::join(&mut initiator, &mut responder, USB, profile, 0).unwrap();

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

#[test]
fn recorded_proof_cannot_claim_a_new_connection() -> Result<(), MultipathError> {
    let mut rig = Rig::new(Tuning::default());
    let profile = LaneProfile::USB_ACCESSORY;
    let sender = rig.a.challenge_lane(USB, profile)?;
    let recorded = *sender.bytes();
    let old = rig.b.challenge_lane(USB, profile)?;
    let proof = rig.a.prove_lane(sender, old.bytes())?;
    let candidate = rig.b.challenge_lane(USB, profile)?;
    let verification = rig.b.prove_lane(candidate, &recorded)?;
    assert!(matches!(
        rig.b.attach_lane(verification, proof.bytes(), 0),
        Err(MultipathError::NotAuthentic)
    ));
    assert!(rig.b.lane_reports().is_empty());
    support::join(&mut rig.a, &mut rig.b, USB, profile, 1)
}

#[test]
fn a_new_connection_recovers_with_no_surviving_lane() -> Result<(), MultipathError> {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    let bytes = payload(8 * MIB);
    let object = rig.offer(bytes.clone());
    rig.run_until(2_000_000, 100, |rig| {
        rig.side_b
            .received
            .get(&object)
            .is_some_and(|received| received.starts_with(&bytes[..MIB]))
    });
    rig.cut(USB);
    rig.now += 3_000_000;
    rig.step();
    let next = rig.a.allocate_lane()?;
    assert_ne!(next, USB);
    rig.connect(next, LaneProfile::WIFI_STREAM, 200_000, 2000);
    rig.run_until(10_000_000, 100, |rig| {
        verified(&rig.side_a.finished) == 1 && verified(&rig.side_b.finished) == 1
    });
    assert_eq!(rig.side_b.received.get(&object), Some(&bytes));
    Ok(())
}

#[test]
fn stalled_writer_applies_backpressure_then_recovers() -> Result<(), MultipathError> {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    let bytes = vec![0; 65536];
    for _ in 0..7 {
        rig.a.send_packet(TrafficClass::Data, &bytes, 0)?;
    }
    assert!(matches!(
        rig.a.send_packet(TrafficClass::Data, &bytes, 0),
        Err(MultipathError::Backpressure)
    ));
    while rig.a.poll_transmit(USB, 1)?.is_some() {}
    rig.a.send_packet(TrafficClass::Data, &bytes, 2)?;
    Ok(())
}

#[test]
fn oversized_held_control_waits_for_a_suitable_lane() -> Result<(), MultipathError> {
    let mut rig = Rig::new(Tuning::default());
    rig.a.offer_object(0, vec![1; 4096], None, 0)?;
    rig.connect(USB, LaneProfile::WIFI_DATAGRAM, 200_000, 2000);
    assert!(rig.a.poll_transmit(USB, 0)?.is_some());
    assert!(rig.a.poll_transmit(USB, 0)?.is_none());
    let stream = rig.a.allocate_lane()?;
    rig.connect(stream, LaneProfile::WIFI_STREAM, 200_000, 2000);
    assert!(rig.a.poll_transmit(stream, 0)?.is_some());
    assert!(
        rig.a
            .poll_transmit(stream, 0)?
            .is_some_and(|frame| frame.len() > 4096)
    );
    Ok(())
}

#[test]
fn datagram_loss_reordering_and_invalid_headers_do_not_close_the_lane() -> Result<(), MultipathError>
{
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::WIFI_DATAGRAM, 200_000, 2000);
    let _lost = rig.a.poll_transmit(USB, 0)?;
    rig.b.receive_frame(USB, &mut [0; 3], 0)?;
    rig.b.receive_frame(USB, &mut [0; 1500], 0)?;
    let mut packets = Vec::new();
    for value in 0..8 {
        rig.a.send_packet(TrafficClass::Data, &[value], 0)?;
        if let Some(frame) = rig.a.poll_transmit(USB, 0)? {
            packets.push(frame);
        }
    }
    for frame in packets.iter_mut().rev().step_by(2) {
        rig.b.receive_frame(USB, frame, 1)?;
    }
    let payloads: Vec<Vec<u8>> = std::iter::from_fn(|| rig.b.poll_output())
        .filter_map(|output| match output {
            Output::Packet { bytes, .. } => Some(bytes),
            _ => None,
        })
        .collect();
    assert_eq!(payloads, [vec![7], vec![5], vec![3], vec![1]]);
    Ok(())
}

#[test]
fn a_cancel_lost_with_the_last_lane_is_replayed_on_reconnect() -> Result<(), MultipathError> {
    use llts_multipath::control::EndReason;
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    let object = rig.offer(payload(MIB));
    rig.run_until(1_000_000, 100, |rig| {
        rig.side_b.received.contains_key(&object)
    });
    rig.a.cancel_object(
        object,
        ObjectDirection::Outgoing,
        EndReason::Cancelled,
        rig.now,
    )?;
    assert!(rig.a.poll_transmit(USB, rig.now)?.is_some());
    rig.cut(USB);
    let next = rig.a.allocate_lane()?;
    rig.connect(next, LaneProfile::WIFI_STREAM, 200_000, 2_000);
    rig.run_until(500_000, 100, |rig| !rig.side_b.finished.is_empty());
    assert_eq!(
        rig.side_b.finished,
        vec![(
            object,
            ObjectDirection::Incoming,
            ObjectOutcome::Cancelled(EndReason::Cancelled)
        )]
    );
    Ok(())
}

#[test]
fn reserving_wifi_for_media_delays_only_bulk() -> Result<(), MultipathError> {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(LaneId::FIRST, LaneProfile::WIFI_STREAM, 200_000, 500);
    rig.a.set_wifi_bulk_limit(Some(1024));
    rig.offer(payload(MIB));
    for _ in 0..1000 {
        rig.step();
        rig.now += 100;
    }
    let total: u64 = rig
        .a
        .lane_reports()
        .iter()
        .map(|lane| lane.bytes_sent)
        .sum();
    assert!((4096..20_000).contains(&total), "sent {total} bytes");
    rig.a.send_packet(TrafficClass::Input, b"urgent", rig.now)?;
    rig.run_until(5_000, 100, |rig| !rig.side_b.packets.is_empty());
    rig.a.set_wifi_bulk_limit(None);
    rig.run_until(1_000_000, 100, |rig| verified(&rig.side_a.finished) == 1);
    Ok(())
}

#[test]
fn frame_limit_is_the_smaller_of_both_offers() -> Result<(), MultipathError> {
    let mut rig = Rig::new(Tuning::default());
    let left = rig.a.challenge_lane(USB, LaneProfile::USB_ACCESSORY)?;
    let right = rig.b.challenge_lane(
        USB,
        LaneProfile {
            max_frame_len: 1024,
            ..LaneProfile::USB_ACCESSORY
        },
    )?;
    let greeting = *left.bytes();
    let first = rig.a.prove_lane(left, right.bytes())?;
    let second = rig.b.prove_lane(right, &greeting)?;
    let reply = *first.bytes();
    rig.a.attach_lane(first, second.bytes(), 0)?;
    rig.b.attach_lane(second, &reply, 0)?;
    assert!(matches!(
        rig.a.send_packet(TrafficClass::Data, &[0; 1024], 0),
        Err(MultipathError::NoLane)
    ));
    assert!(rig.a.send_packet(TrafficClass::Data, &[0; 900], 0).is_ok());
    Ok(())
}

#[test]
fn a_cancel_can_pass_the_offer_on_a_faster_lane() -> Result<(), MultipathError> {
    use llts_multipath::control::EndReason;
    let mut rig = Rig::new(Tuning {
        ping_interval_micros: 10_000_000,
        ..Tuning::default()
    });
    rig.connect(USB, LaneProfile::BLUETOOTH_RFCOMM, 1600, 80_000);
    rig.run_until(500_000, 100, |rig| rig.now >= 300_000);
    let object = rig.offer(payload(32));
    let before = rig.bytes_sent_on(USB);
    rig.run_until(20_000, 100, |rig| rig.bytes_sent_on(USB) > before);
    let fast = rig.a.allocate_lane()?;
    rig.connect(fast, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig.run_until(10_000, 100, |rig| rig.side_a.authenticated.contains(&fast));
    rig.a.cancel_object(
        object,
        ObjectDirection::Outgoing,
        EndReason::Cancelled,
        rig.now,
    )?;
    rig.run_until(500_000, 100, |rig| rig.now >= 600_000);
    let traffic =
        |r: &Rig| [USB, fast].map(|lane| (r.bytes_sent_on(lane), r.bytes_sent_back_on(lane)));
    let settled = traffic(&rig);
    rig.run_until(2_500_000, 500, |rig| rig.now >= 2_900_000);
    assert_eq!(traffic(&rig), settled);
    assert!(rig.side_b.received.is_empty());
    assert!(rig.side_b.finished.is_empty());
    Ok(())
}
