use serde::{Deserialize, Serialize};

use crate::MultipathError;
use crate::medium::Medium;
use crate::object::{AttemptId, ObjectId, ObjectOffer};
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
    /// The folded root did not match the sender's root, or copies of a chunk kept failing
    /// their digest.
    Corrupt,
    /// The sender read bytes that do not match the root its offer promised: the source changed.
    SourceChanged,
}

/// One chunk that reached the receiver and matched its digest, and the lane it arrived on.
///
/// The lane is the one that carried the bytes, not the one carrying this acknowledgement:
/// acknowledgements take the fastest lane, and the sender credits each lane by this field.
/// `attempt` names the copy that was stored. It is `None` when the receiver already held the
/// chunk and acknowledges it again, so the sender does not time a copy that was cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub chunk: u32,
    pub lane: LaneId,
    pub attempt: Option<AttemptId>,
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
    /// Agreement. The sender may have at most `window_chunks` chunks sent and not acknowledged,
    /// which bounds the memory the receiver needs. `held_pages` [`ControlMessage::ObjectHeld`]
    /// pages follow with the chunks the receiver already holds from an earlier attempt.
    ObjectAccept {
        object: ObjectId,
        window_chunks: u32,
        held_pages: u32,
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
    /// Chunks that arrived whole and verified. They are never sent again: the receiver stores
    /// them or ends the object. `unstored_chunks` is how many still wait for storage, and they
    /// still count against the window. An acknowledgement with no deliveries returns credit.
    ///
    /// `sequence` goes up by one with each acknowledgement of an object, so the sender keeps the
    /// newest `unstored_chunks` when acknowledgements cross on different lanes. Zero carries
    /// deliveries only.
    ObjectAck {
        object: ObjectId,
        sequence: u32,
        deliveries: Vec<Delivery>,
        unstored_chunks: u32,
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
    ObjectCancelAck {
        object: ObjectId,
    },
    /// One page of the receiver's held chunks, as [`ChunkBitmap::page`] made it.
    ///
    /// [`ChunkBitmap::page`]: crate::object::ChunkBitmap::page
    ObjectHeld {
        object: ObjectId,
        page: u32,
        bits: Vec<u8>,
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
