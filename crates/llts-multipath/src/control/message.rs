use serde::{Deserialize, Serialize};

use crate::MultipathError;
use crate::medium::Medium;
use crate::object::{ObjectId, ObjectOffer};
use crate::wire::LaneId;

/// Why an object did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndReason {
    Declined,
    Cancelled,
    /// The receiver ran out of space or could not write.
    StorageFailed,
    /// The sender could not read the object any more.
    SourceFailed,
    /// The folded root did not match the sender's root.
    Corrupt,
}

/// One chunk the receiver verified, and the lane it arrived on.
///
/// The lane is the one that carried the bytes, not the one carrying this acknowledgement:
/// acknowledgements take the fastest lane, and the sender credits each lane by this field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub chunk: u32,
    pub lane: LaneId,
}

/// This layer's own control messages, carried in [`FrameKind::Control`](crate::wire::FrameKind)
/// frames. Application control travels as llts packets and never appears here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    /// From the initiator: bring up `medium` and join it to this session as `lane`.
    LaneInvite {
        lane: LaneId,
        medium: Medium,
        endpoint: String,
    },
    /// From the responder, which cannot allocate: please invite a lane over `medium`.
    LaneRequest {
        medium: Medium,
        endpoint: String,
    },
    /// The sender is about to close this lane; stop routing to it.
    LaneClosing {
        lane: LaneId,
    },
    /// A round trip on the lane it arrives on. The echo goes back on the same lane.
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    ObjectOffer(ObjectOffer),
    /// Agreement, with the chunks the receiver already holds from an earlier attempt.
    ObjectAccept {
        object: ObjectId,
        held: Option<Vec<u8>>,
    },
    ObjectDecline {
        object: ObjectId,
        reason: EndReason,
    },
    /// Either end gives up on an object.
    ObjectCancel {
        object: ObjectId,
        reason: EndReason,
    },
    ObjectAck {
        object: ObjectId,
        deliveries: Vec<Delivery>,
    },
    /// The sender's root, sent once it has read every chunk at least once.
    ObjectRoot {
        object: ObjectId,
        root: [u8; 32],
    },
    /// The receiver's verdict, after folding its own digests.
    ObjectDone {
        object: ObjectId,
        verified: bool,
    },
}

impl ControlMessage {
    pub fn to_bytes(&self) -> Result<Vec<u8>, MultipathError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, MultipathError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}
