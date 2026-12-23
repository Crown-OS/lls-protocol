#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{ControlMessage, Delivery, EndReason};
use crate::medium::Medium;
use crate::object::{AttemptId, ObjectId, ObjectOffer};
use crate::wire::LaneId;

#[test]
fn every_message_round_trips() {
    let messages = [
        ControlMessage::LaneInvite {
            lane: LaneId::new(2),
            medium: Medium::UsbAccessory,
            endpoint: "usb".to_owned(),
        },
        ControlMessage::Ping { nonce: 7 },
        ControlMessage::ObjectOffer(ObjectOffer {
            object: ObjectId::new(1),
            total_len: 1 << 30,
            chunk_len: 1 << 20,
            root: None,
            metadata: b"photo.jpg".to_vec(),
        }),
        ControlMessage::ObjectAck {
            object: ObjectId::new(1),
            sequence: 7,
            deliveries: vec![Delivery {
                chunk: 4,
                lane: LaneId::new(3),
                attempt: Some(AttemptId::new(9)),
            }],
            unstored_chunks: 3,
        },
        ControlMessage::ObjectAccept {
            object: ObjectId::new(1),
            window_chunks: 32,
            held_pages: 1,
        },
        ControlMessage::ObjectHeld {
            object: ObjectId::new(1),
            page: 0,
            bits: vec![0xff; 16],
        },
        ControlMessage::ObjectCancel {
            object: ObjectId::new(1),
            reason: EndReason::Cancelled,
        },
    ];
    for message in messages {
        assert_eq!(
            ControlMessage::parse(&message.to_bytes().unwrap()).unwrap(),
            message
        );
    }
}

#[test]
fn an_ack_entry_costs_a_few_bytes() {
    let deliveries = (0..100)
        .map(|chunk| Delivery {
            chunk,
            lane: LaneId::new(2),
            attempt: Some(AttemptId::new(chunk)),
        })
        .collect();
    let ack = ControlMessage::ObjectAck {
        object: ObjectId::new(1),
        sequence: u32::MAX,
        deliveries,
        unstored_chunks: 0,
    };
    assert!(ack.to_bytes().unwrap().len() < 100 * 6);
}
