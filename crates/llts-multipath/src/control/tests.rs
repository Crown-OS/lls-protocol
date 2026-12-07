#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{ControlMessage, Delivery, EndReason};
use crate::medium::Medium;
use crate::object::{ObjectId, ObjectOffer};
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
            deliveries: vec![Delivery {
                chunk: 4,
                lane: LaneId::new(3),
            }],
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
        })
        .collect();
    let ack = ControlMessage::ObjectAck {
        object: ObjectId::new(1),
        deliveries,
    };
    assert!(ack.to_bytes().unwrap().len() < 100 * 4);
}
