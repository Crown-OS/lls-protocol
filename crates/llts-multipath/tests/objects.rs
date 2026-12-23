#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

//! The object life cycle: receive credit, failed reads and writes, stale loads and a source
//! that changes.

mod support;

use llts_multipath::control::EndReason;
use llts_multipath::medium::LaneProfile;
use llts_multipath::object::{
    ChunkBitmap, ChunkLayout, ObjectId, ResumeState, chunk_digest, fold_root,
};
use llts_multipath::session::{ObjectDirection, ObjectOutcome, Tuning};
use llts_multipath::wire::LaneId;
use support::{MIB, Rig, payload};

const USB: LaneId = LaneId::FIRST;

fn usb_rig(tuning: Tuning) -> Rig {
    let mut rig = Rig::new(tuning);
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig
}

fn outcome(
    finished: &[(ObjectId, ObjectDirection, ObjectOutcome)],
    direction: ObjectDirection,
) -> Option<ObjectOutcome> {
    finished
        .iter()
        .find(|(_, finished_direction, _)| *finished_direction == direction)
        .map(|(_, _, outcome)| *outcome)
}

/// Cuts the only lane while the responder's next replies are on the wire, so they are lost,
/// and joins a new lane three seconds later. The rig writes one frame each step and a frame
/// takes 250 µs to cross, so the cut loses the first three frames.
fn lose_the_next_reply_with_the_last_lane(rig: &mut Rig) {
    let written = rig.bytes_sent_back_on(USB);
    rig.run_until(100_000, 100, |rig| rig.bytes_sent_back_on(USB) > written);
    for _ in 0..2 {
        rig.step();
        rig.now += 100;
    }
    rig.cut(USB);
    rig.now += 3_000_000;
    rig.step();
    let next = rig.a.allocate_lane().unwrap();
    rig.connect(next, LaneProfile::USB_ACCESSORY, 280_000, 250);
}

fn both_finished(rig: &Rig) -> bool {
    outcome(&rig.side_a.finished, ObjectDirection::Outgoing).is_some()
        && outcome(&rig.side_b.finished, ObjectDirection::Incoming).is_some()
}

#[test]
fn a_slow_disk_holds_the_sender_to_the_receive_window() {
    let chunk: usize = 64 * 1024;
    let tuning = Tuning {
        receive_window_bytes: 3 * chunk as u64,
        ..Tuning::default()
    };
    let mut rig = usb_rig(tuning);
    let bytes = payload(4 * MIB);
    let object = rig.offer(bytes.clone());
    rig.run_until(1_000_000, 100, |rig| {
        rig.side_b
            .received
            .get(&object)
            .is_some_and(|received| received[..2 * chunk] == bytes[..2 * chunk])
    });
    rig.side_b.unwritten = Some(Vec::new());
    let sent_before = rig.bytes_sent_on(USB);
    for _ in 0..5_000 {
        rig.step();
        rig.now += 100;
    }
    let waiting = rig.side_b.unwritten.take().unwrap();
    assert_eq!(
        waiting.len(),
        3,
        "the sender kept to a window of three chunks"
    );
    let sent = rig.bytes_sent_on(USB) - sent_before;
    assert!(
        sent < 4 * chunk as u64,
        "sent {sent} bytes while the disk was full"
    );
    for chunk in waiting {
        let start = chunk.offset as usize;
        rig.side_b.received.get_mut(&chunk.object).unwrap()[start..start + chunk.bytes.len()]
            .copy_from_slice(&chunk.bytes);
        rig.b
            .chunk_stored(chunk.object, chunk.index, rig.now)
            .unwrap();
    }
    rig.run_until(5_000_000, 100, both_finished);
    assert_eq!(
        outcome(&rig.side_b.finished, ObjectDirection::Incoming),
        Some(ObjectOutcome::Verified)
    );
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn a_failed_write_ends_the_object_on_both_ends() {
    let mut rig = usb_rig(Tuning::default());
    rig.side_b.fail_store = Some(3);
    rig.offer(payload(2 * MIB));
    rig.run_until(5_000_000, 100, both_finished);
    let failed = Some(ObjectOutcome::Cancelled(EndReason::StorageFailed));
    assert_eq!(
        outcome(&rig.side_b.finished, ObjectDirection::Incoming),
        failed
    );
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        failed
    );
}

#[test]
fn a_failed_read_ends_the_object_on_both_ends() {
    let mut rig = usb_rig(Tuning::default());
    rig.side_a.fail_load = Some(2);
    rig.offer(payload(2 * MIB));
    rig.run_until(5_000_000, 100, both_finished);
    let failed = Some(ObjectOutcome::Cancelled(EndReason::SourceFailed));
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        failed
    );
    assert_eq!(
        outcome(&rig.side_b.finished, ObjectDirection::Incoming),
        failed
    );
}

#[test]
fn a_source_that_differs_from_its_offered_root_is_stopped() {
    let mut rig = usb_rig(Tuning::default());
    let bytes = payload(MIB);
    let promised = *blake3::hash(&bytes).as_bytes();
    let mut changed = bytes;
    changed[MIB / 2] ^= 1;
    let object = rig
        .a
        .offer_object(MIB as u64, b"photo".to_vec(), Some(promised), rig.now)
        .unwrap();
    rig.side_a.sent_objects.insert(object, changed);
    rig.run_until(5_000_000, 100, both_finished);
    let changed = Some(ObjectOutcome::Cancelled(EndReason::SourceChanged));
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        changed
    );
    assert_eq!(
        outcome(&rig.side_b.finished, ObjectDirection::Incoming),
        changed
    );
}

#[test]
fn a_load_nobody_asked_for_is_ignored() {
    let mut rig = usb_rig(Tuning::default());
    let bytes = payload(MIB);
    let object = rig.offer(bytes.clone());
    rig.a
        .chunk_loaded(object, 5, vec![0; 64 * 1024], rig.now)
        .unwrap();
    rig.a
        .chunk_loaded(ObjectId::new(999), 0, vec![0; 3], rig.now)
        .unwrap();
    rig.run_until(5_000_000, 100, both_finished);
    assert_eq!(
        outcome(&rig.side_b.finished, ObjectDirection::Incoming),
        Some(ObjectOutcome::Verified)
    );
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn an_empty_object_finishes() {
    let mut rig = usb_rig(Tuning::default());
    let object = rig.offer(Vec::new());
    rig.run_until(5_000_000, 100, both_finished);
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        Some(ObjectOutcome::Verified)
    );
    assert!(rig.side_b.received[&object].is_empty());
}

#[test]
fn several_objects_share_a_lane_and_all_verify() {
    let mut rig = usb_rig(Tuning::default());
    rig.invite(LaneProfile::WIFI_STREAM, 200_000, 2_000);
    let sizes = [MIB / 3, 3 * MIB, MIB, 5 * MIB / 2];
    let objects: Vec<(ObjectId, Vec<u8>)> = sizes
        .iter()
        .map(|size| {
            let bytes = payload(*size);
            (rig.offer(bytes.clone()), bytes)
        })
        .collect();
    rig.run_until(10_000_000, 100, |rig| {
        rig.side_b
            .finished
            .iter()
            .filter(|(_, _, outcome)| *outcome == ObjectOutcome::Verified)
            .count()
            == sizes.len()
    });
    for (object, bytes) in objects {
        assert_eq!(rig.side_b.received[&object], bytes);
    }
}

#[test]
fn failed_publication_cannot_report_success_to_the_sender() {
    let mut rig = usb_rig(Tuning::default());
    rig.side_b.fail_publish = true;
    rig.offer(payload(MIB));
    rig.run_until(2_000_000, 100, |rig| !rig.side_a.finished.is_empty());
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        Some(ObjectOutcome::Cancelled(EndReason::StorageFailed))
    );
}

#[test]
fn a_credit_lost_with_the_last_lane_is_sent_again() {
    let chunk: usize = 64 * 1024;
    let tuning = Tuning {
        receive_window_bytes: 3 * chunk as u64,
        ..Tuning::default()
    };
    let mut rig = usb_rig(tuning);
    let bytes = payload(MIB);
    let object = rig.offer(bytes.clone());
    rig.side_b.unwritten = Some(Vec::new());
    rig.run_until(1_000_000, 100, |rig| {
        rig.side_b
            .unwritten
            .as_ref()
            .is_some_and(|unwritten| unwritten.len() == 3)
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
    lose_the_next_reply_with_the_last_lane(&mut rig);
    rig.run_until(5_000_000, 100, both_finished);
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        Some(ObjectOutcome::Verified)
    );
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn a_verdict_before_the_accept_still_ends_the_sender() {
    let bytes = payload(MIB);
    let layout = ChunkLayout::for_len(bytes.len() as u64).unwrap();
    let mut bitmap = ChunkBitmap::new(layout.count());
    let digests: Vec<[u8; 32]> = (0..layout.count())
        .map(|index| {
            bitmap.insert(index);
            let start = layout.byte_offset(index).unwrap() as usize;
            let end = start + layout.len_at(index).unwrap() as usize;
            chunk_digest(&layout, index, &bytes[start..end]).unwrap()
        })
        .collect();
    let root = fold_root(&digests, &layout).unwrap();
    let mut rig = usb_rig(Tuning::default());
    rig.side_b.resume = Some(ResumeState::new(&layout, &bitmap, digests));
    rig.side_b.disk = Some(bytes.clone());
    for _ in 0..100 {
        rig.step();
        rig.now += 100;
    }
    let object = rig
        .a
        .offer_object(bytes.len() as u64, Vec::new(), Some(root), rig.now)
        .unwrap();
    rig.side_a.sent_objects.insert(object, bytes);
    lose_the_next_reply_with_the_last_lane(&mut rig);
    assert_eq!(rig.side_b.chunks_read_back, layout.count());
    assert_eq!(
        outcome(&rig.side_b.finished, ObjectDirection::Incoming),
        Some(ObjectOutcome::Verified)
    );
    assert!(rig.side_a.finished.is_empty(), "the accept was lost");
    rig.run_until(5_000_000, 100, both_finished);
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        Some(ObjectOutcome::Verified)
    );
}

#[test]
fn an_object_the_receiver_forgot_ends_on_the_sender() {
    let chunk: usize = 64 * 1024;
    let tuning = Tuning {
        receive_window_bytes: 4 * chunk as u64,
        ..Tuning::default()
    };
    let mut rig = usb_rig(tuning);
    let bytes = payload(4 * MIB);
    let object = rig.offer(bytes.clone());
    rig.run_until(1_000_000, 100, |rig| {
        rig.side_b
            .received
            .get(&object)
            .is_some_and(|received| received[..chunk] == bytes[..chunk])
    });
    rig.cut(USB);
    rig.b.revoke();
    rig.now += 3_000_000;
    rig.step();
    let next = rig.a.allocate_lane().unwrap();
    rig.connect(next, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig.run_until(5_000_000, 100, |rig| !rig.side_a.finished.is_empty());
    assert_eq!(
        outcome(&rig.side_a.finished, ObjectDirection::Outgoing),
        Some(ObjectOutcome::Cancelled(EndReason::Cancelled))
    );
}

#[test]
fn slow_publication_runs_once_and_replays_a_lost_verdict()
-> Result<(), llts_multipath::MultipathError> {
    let mut rig = usb_rig(Tuning {
        ping_interval_micros: 10_000_000,
        ..Tuning::default()
    });
    rig.side_b.defer_publish = true;
    let object = rig.offer(payload(MIB));
    rig.run_until(2_000_000, 100, |rig| {
        !rig.side_b.publish_requests.is_empty()
    });
    let release = rig.now + 3_100_000;
    rig.run_until(3_200_000, 500, |rig| rig.now >= release);
    assert_eq!(rig.side_b.publish_requests, [object]);
    assert!(rig.side_a.finished.is_empty());
    rig.b.object_published(object, true, rig.now)?;
    lose_the_next_reply_with_the_last_lane(&mut rig);
    assert!(rig.side_a.finished.is_empty());
    rig.run_until(3_000_000, 100, both_finished);
    assert_eq!(rig.side_b.publish_requests, [object]);
    assert_eq!(
        rig.side_a.finished,
        [(object, ObjectDirection::Outgoing, ObjectOutcome::Verified)]
    );
    assert_eq!(
        rig.side_b.finished,
        [(object, ObjectDirection::Incoming, ObjectOutcome::Verified)]
    );
    Ok(())
}
