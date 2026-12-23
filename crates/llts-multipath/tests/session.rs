#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

mod support;

use llts_multipath::crypto::SessionSecret;
use llts_multipath::medium::{LaneProfile, Medium};
use llts_multipath::object::{ChunkBitmap, ChunkLayout, ResumeState, chunk_digest};
use llts_multipath::route::TrafficClass;
use llts_multipath::session::{ObjectDirection, ObjectOutcome, Tuning};
use llts_multipath::wire::LaneId;
use support::{MIB, Rig, payload};

const USB: LaneId = LaneId::FIRST;
const WIFI: LaneId = LaneId::new(2);
const BLUETOOTH: LaneId = LaneId::new(3);

fn both_verified(rig: &Rig) -> bool {
    let verified = |finished: &[(_, ObjectDirection, ObjectOutcome)]| {
        finished
            .iter()
            .any(|(_, _, outcome)| *outcome == ObjectOutcome::Verified)
    };
    verified(&rig.side_a.finished) && verified(&rig.side_b.finished)
}

/// USB first, then Wi-Fi and Bluetooth invited over it, the way a runtime would.
fn three_lane_rig(tuning: Tuning) -> Rig {
    let mut rig = Rig::new(tuning);
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig.invite(LaneProfile::WIFI_STREAM, 200_000, 2_000);
    rig.invite(LaneProfile::BLUETOOTH_RFCOMM, 1_600, 15_000);
    rig.run_until(1_000_000, 100, |rig| {
        rig.side_a.authenticated.len() == 3 && rig.side_b.authenticated.len() == 3
    });
    rig
}

#[test]
fn lanes_join_by_invite_and_authenticate() {
    let rig = three_lane_rig(Tuning::default());
    assert_eq!(rig.side_b.invited, vec![WIFI, BLUETOOTH]);
}

#[test]
fn an_object_stripes_across_lanes_and_verifies() {
    let mut rig = three_lane_rig(Tuning::default());
    let bytes = payload(24 * MIB);
    let object = rig.offer(bytes.clone());
    rig.run_until(10_000_000, 100, both_verified);
    assert_eq!(rig.side_b.received[&object], bytes);
    assert!(
        rig.bytes_sent_on(USB) > 4 * MIB as u64,
        "USB carried too little"
    );
    assert!(
        rig.bytes_sent_on(WIFI) > 4 * MIB as u64,
        "Wi-Fi carried too little"
    );
    let ideal_micros = (24 * MIB) as u64 * 8_000 / (280_000 + 200_000);
    assert!(
        rig.now < ideal_micros * 13 / 10,
        "took {} µs against an ideal of {ideal_micros} µs",
        rig.now
    );
}

#[test]
fn input_stays_fast_while_a_file_crosses() {
    let mut rig = three_lane_rig(Tuning::default());
    rig.offer(payload(16 * MIB));
    let mut next_input = rig.now;
    let mut sent = 0u64;
    let limit = rig.now + 10_000_000;
    while !both_verified(&rig) {
        assert!(rig.now < limit);
        if rig.now >= next_input {
            rig.a
                .send_packet(TrafficClass::Input, &rig.now.to_le_bytes(), rig.now)
                .unwrap();
            sent += 1;
            next_input += 8_000;
        }
        rig.step();
        rig.now += 50;
    }
    let latencies: Vec<u64> = rig
        .side_b
        .packets
        .iter()
        .filter(|(_, _, class, _)| *class == TrafficClass::Input)
        .map(|(at, _, _, bytes)| at - u64::from_le_bytes(bytes[..8].try_into().unwrap()))
        .collect();
    assert_eq!(latencies.len() as u64, sent);
    let worst = latencies.iter().max().copied().unwrap_or_default();
    assert!(
        worst < 4_000,
        "an input event took {worst} µs during the transfer"
    );
}

#[test]
fn losing_a_lane_mid_object_moves_its_chunks() {
    let mut rig = three_lane_rig(Tuning::default());
    let bytes = payload(24 * MIB);
    let object = rig.offer(bytes.clone());
    rig.run_until(1_000_000, 100, |rig| {
        rig.bytes_sent_on(USB) > 4 * MIB as u64
    });
    rig.cut(USB);
    rig.run_until(20_000_000, 100, both_verified);
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn a_resumed_object_moves_only_the_missing_chunks() {
    let bytes = payload(8 * MIB);
    let layout = ChunkLayout::for_len(bytes.len() as u64).unwrap();
    let mut bitmap = ChunkBitmap::new(layout.count());
    let mut digests = vec![[0; 32]; layout.count() as usize];
    for index in (0..layout.count()).step_by(2) {
        bitmap.insert(index);
        let start = layout.byte_offset(index).unwrap() as usize;
        let end = start + layout.len_at(index).unwrap() as usize;
        digests[index as usize] = chunk_digest(&layout, index, &bytes[start..end]).unwrap();
    }

    let mut rig = Rig::new(Tuning::default());
    rig.side_b.resume = Some(ResumeState::new(&layout, &bitmap, digests));
    rig.side_b.disk = Some(bytes.clone());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    let object = rig.offer(bytes.clone());
    rig.run_until(5_000_000, 100, both_verified);
    let carried = rig.bytes_sent_on(USB);
    assert!(
        carried < (bytes.len() as u64) * 6 / 10,
        "carried {carried} bytes for a half-held object"
    );
    assert_eq!(rig.side_b.chunks_read_back, bitmap.completed());
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn a_resumed_chunk_that_changed_on_disk_is_sent_again() {
    let bytes = payload(4 * MIB);
    let layout = ChunkLayout::for_len(bytes.len() as u64).unwrap();
    let mut bitmap = ChunkBitmap::new(layout.count());
    bitmap.insert(0);
    let mut digests = vec![[0; 32]; layout.count() as usize];
    let first = layout.len_at(0).unwrap() as usize;
    digests[0] = chunk_digest(&layout, 0, &bytes[..first]).unwrap();
    let mut disk = bytes.clone();
    disk[17] ^= 1;

    let mut rig = Rig::new(Tuning::default());
    rig.side_b.resume = Some(ResumeState::new(&layout, &bitmap, digests));
    rig.side_b.disk = Some(disk);
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    let object = rig.offer(bytes.clone());
    rig.run_until(5_000_000, 100, both_verified);
    assert_eq!(rig.side_b.chunks_read_back, 1);
    assert_eq!(rig.side_b.received[&object], bytes);
}

#[test]
fn video_stays_on_one_lane() {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    rig.invite(LaneProfile::WIFI_DATAGRAM, 200_000, 2_000);
    rig.run_until(1_000_000, 100, |rig| rig.side_b.authenticated.len() == 2);
    for frame in 0..200u32 {
        for _ in 0..8 {
            rig.a
                .send_packet(TrafficClass::Video, &frame.to_le_bytes(), rig.now)
                .unwrap();
        }
        for _ in 0..80 {
            rig.step();
            rig.now += 100;
        }
    }
    let lanes: std::collections::BTreeSet<LaneId> = rig
        .side_b
        .packets
        .iter()
        .filter(|(_, _, class, _)| *class == TrafficClass::Video)
        .map(|(_, lane, _, _)| *lane)
        .collect();
    assert_eq!(lanes.len(), 1, "video spread over {lanes:?}");
}

#[test]
fn a_peer_without_the_session_secret_cannot_join() {
    let mut rig = Rig::with_secrets(
        Tuning::default(),
        support::secret(),
        SessionSecret::from_bytes([1; 32]),
    );
    assert!(support::join(&mut rig.a, &mut rig.b, USB, LaneProfile::USB_ACCESSORY, 0).is_err());
}

#[test]
fn the_responder_cannot_invite() {
    let mut rig = Rig::new(Tuning::default());
    rig.connect(USB, LaneProfile::USB_ACCESSORY, 280_000, 250);
    assert!(
        rig.b
            .invite_lane(Medium::WifiInfra, String::new(), 0)
            .is_err()
    );
}
