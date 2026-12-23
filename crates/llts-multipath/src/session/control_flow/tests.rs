use super::*;
use crate::crypto::SessionSecret;
use crate::object::ChunkLayout;
use crate::session::{SessionConfig, Tuning};

fn session(role: Role) -> MultipathSession {
    MultipathSession::new(SessionConfig {
        role,
        secret: SessionSecret::from_bytes([26; 32]),
        tuning: Tuning::default(),
    })
}

fn cancel(object: ObjectId) -> ControlMessage {
    ControlMessage::ObjectCancel {
        object,
        reason: EndReason::Cancelled,
    }
}

#[test]
fn unannounced_offer_has_no_completion_after_cancel() -> Result<(), MultipathError> {
    let mut receiver = session(Role::Responder);
    let object = ObjectId::new(1);
    receiver.on_offer(
        ObjectOffer {
            object,
            total_len: 10,
            chunk_len: ChunkLayout::MIN_CHUNK_LEN,
            root: None,
            metadata: Vec::new(),
        },
        0,
    )?;
    receiver.on_control(LaneId::FIRST, cancel(object), 1)?;
    assert!(receiver.poll_output().is_none());
    assert_eq!(
        receiver.finished_incoming.get(&object),
        Some(&ControlMessage::ObjectCancelAck { object })
    );
    Ok(())
}

#[test]
fn late_cancel_cannot_overwrite_a_terminal_verdict() -> Result<(), MultipathError> {
    let mut receiver = session(Role::Responder);
    let object = ObjectId::new(1);
    for verdict in [
        ControlMessage::ObjectDone {
            object,
            verified: true,
        },
        cancel(object),
    ] {
        receiver.remember_finished(object, verdict.clone());
        receiver.on_control(LaneId::FIRST, cancel(object), 1)?;
        assert_eq!(receiver.finished_incoming.get(&object), Some(&verdict));
        assert!(receiver.poll_output().is_none());
    }
    Ok(())
}

#[test]
fn delayed_ack_after_a_receiver_abort_does_not_restart_retries() -> Result<(), MultipathError> {
    let mut sender = session(Role::Initiator);
    let object = sender.offer_object(4096, Vec::new(), None, 0)?;
    sender.on_control(LaneId::FIRST, cancel(object), 1)?;
    assert!(
        matches!(sender.poll_output(),Some(Output::ObjectFinished {object: id,..}) if id == object)
    );
    sender.on_control(
        LaneId::FIRST,
        ControlMessage::ObjectAck {
            object,
            sequence: 1,
            deliveries: Vec::new(),
            unstored_chunks: 0,
        },
        2,
    )?;
    let queued = sender.held_control.len();
    sender.handle_timeout(3_000_000)?;
    assert_eq!(sender.held_control.len(), queued);
    assert!(sender.cancellations.is_empty());
    assert!(sender.poll_output().is_none());
    Ok(())
}
