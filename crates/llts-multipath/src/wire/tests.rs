#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{FrameHeader, FrameKind, LaneId, SliceHeader, StreamFramer, TAG_LEN};
use crate::MultipathError;
use crate::object::{AttemptId, ObjectId};
use crate::route::TrafficClass;

#[test]
fn a_header_round_trips() {
    let header = FrameHeader::new(
        FrameKind::Slice,
        LaneId::new(7),
        TrafficClass::Bulk,
        0xDEAD_BEEF,
        65_536,
    )
    .unwrap();
    let parsed = FrameHeader::parse(&header.to_bytes()).unwrap();
    assert_eq!(parsed, header);
    assert_eq!(parsed.frame_len(), FrameHeader::LEN + 65_536 + TAG_LEN);
}

#[test]
fn a_handshake_frame_has_no_tag() {
    let header = FrameHeader::new(
        FrameKind::Handshake,
        LaneId::FIRST,
        TrafficClass::Control,
        0,
        48,
    )
    .unwrap();
    assert_eq!(header.frame_len(), FrameHeader::LEN + 48);
}

#[test]
fn an_unknown_kind_is_refused() {
    let mut bytes = FrameHeader::new(FrameKind::Packet, LaneId::FIRST, TrafficClass::Input, 0, 0)
        .unwrap()
        .to_bytes();
    bytes[3] = 0xEE;
    assert!(matches!(
        FrameHeader::parse(&bytes),
        Err(MultipathError::UnknownFrameKind(0xEE))
    ));
}

#[test]
fn only_the_first_slice_carries_a_digest() {
    let first = SliceHeader {
        object: ObjectId::new(3),
        chunk: 9,
        attempt: AttemptId::new(4),
        offset: 0,
        digest: Some([5; 32]),
    };
    let mut body = Vec::new();
    first.write_into(&mut body);
    body.extend_from_slice(b"payload");
    let (parsed, payload) = SliceHeader::parse(&body).unwrap();
    assert_eq!(parsed, first);
    assert_eq!(payload, b"payload");

    let later = SliceHeader {
        offset: 4096,
        digest: None,
        ..first
    };
    let mut body = Vec::new();
    later.write_into(&mut body);
    let (parsed, payload) = SliceHeader::parse(&body).unwrap();
    assert_eq!(parsed, later);
    assert!(payload.is_empty());
}

#[test]
fn the_framer_reassembles_frames_split_across_reads() {
    let mut stream = Vec::new();
    for body_len in [0usize, 10, 3] {
        let header = FrameHeader::new(
            FrameKind::Packet,
            LaneId::FIRST,
            TrafficClass::Input,
            0,
            body_len,
        )
        .unwrap();
        stream.extend_from_slice(&header.to_bytes());
        stream.extend(std::iter::repeat_n(0xAB, body_len + TAG_LEN));
    }
    let mut framer = StreamFramer::new(1024);
    let mut frames = Vec::new();
    for byte in stream {
        framer.push(&[byte]);
        while let Some(frame) = framer.next_frame().unwrap() {
            frames.push(frame.len());
        }
    }
    assert_eq!(
        frames,
        vec![
            FrameHeader::LEN + TAG_LEN,
            FrameHeader::LEN + 10 + TAG_LEN,
            FrameHeader::LEN + 3 + TAG_LEN
        ]
    );
}

#[test]
fn the_framer_refuses_an_oversized_frame() {
    let header =
        FrameHeader::new(FrameKind::Slice, LaneId::FIRST, TrafficClass::Bulk, 0, 4096).unwrap();
    let mut framer = StreamFramer::new(1024);
    framer.push(&header.to_bytes());
    assert!(matches!(
        framer.next_frame(),
        Err(MultipathError::FrameTooLong { .. })
    ));
}
