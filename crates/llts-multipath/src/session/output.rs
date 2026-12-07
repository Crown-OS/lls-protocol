use crate::control::EndReason;
use crate::medium::Medium;
use crate::object::{ObjectId, ObjectOffer};
use crate::route::TrafficClass;
use crate::wire::LaneId;

/// Which way an object moves, from this end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectDirection {
    Outgoing,
    Incoming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectOutcome {
    /// Every chunk arrived and the folded root matched.
    Verified,
    Declined(EndReason),
    Cancelled(EndReason),
    /// Every chunk arrived, but the root did not match: the object changed during the transfer,
    /// or a resumed part on disk was not what the sender has.
    Corrupt,
}

/// Something the runtime must do or know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// The lane has frames waiting: call `poll_transmit` while it is writable. Not repeated
    /// until `poll_transmit` has returned `None` once.
    LaneHasData(LaneId),
    /// The peer's hello opened, so the peer holds this session's keys.
    LaneAuthenticated(LaneId),
    /// The initiator asks for `medium` to be brought up and attached as `lane`.
    LaneInvited {
        lane: LaneId,
        medium: Medium,
        endpoint: String,
    },
    /// The responder asks for a lane over `medium`; call `invite_lane` to agree.
    LaneRequested { medium: Medium, endpoint: String },
    /// The peer is closing the lane; detach it once its reader sees the end.
    PeerClosingLane(LaneId),
    /// An llts packet arrived. Hand it to the llts session as a received datagram.
    Packet {
        lane: LaneId,
        class: TrafficClass,
        bytes: Vec<u8>,
    },
    /// The peer offers an object: accept, decline or ignore it.
    ObjectOffered(ObjectOffer),
    /// Read these bytes of an outgoing object and hand them to `chunk_loaded`.
    LoadChunk {
        object: ObjectId,
        index: u32,
        offset: u64,
        len: u32,
    },
    /// A chunk arrived and matched its digest: write it at `offset`, then report the write
    /// with `chunk_stored`. The sender gets no acknowledgement for it before that.
    StoreChunk {
        object: ObjectId,
        index: u32,
        offset: u64,
        bytes: Vec<u8>,
    },
    ObjectProgress {
        object: ObjectId,
        direction: ObjectDirection,
        delivered_bytes: u64,
        total_bytes: u64,
    },
    ObjectFinished {
        object: ObjectId,
        direction: ObjectDirection,
        outcome: ObjectOutcome,
    },
}
