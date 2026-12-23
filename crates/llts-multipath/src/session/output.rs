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
    /// Read these bytes of an outgoing object and hand them to `chunk_loaded`, or report
    /// `chunk_load_failed`. Read from a snapshot of the source: bytes that change between
    /// two reads give a root that describes neither version.
    LoadChunk {
        object: ObjectId,
        index: u32,
        offset: u64,
        len: u32,
    },
    /// With publication enabled, check the digest on the disk worker before writing.
    /// Call `chunk_stored` only if both operations succeed, and `chunk_store_failed` if either
    /// fails.
    VerifyAndStore {
        object: ObjectId,
        index: u32,
        offset: u64,
        layout: crate::object::ChunkLayout,
        expected: [u8; 32],
        bytes: Vec<u8>,
    },
    /// A chunk arrived and matched its digest: write it at `offset`, then report the write
    /// with `chunk_stored`, or `chunk_store_failed`. The sender hears at once that the chunk
    /// arrived, but gets its window credit back, and the chunk counts for resume and the
    /// verdict, only after `chunk_stored`. Give the buffer back with `recycle_buffer` once it
    /// is written.
    StoreChunk {
        object: ObjectId,
        index: u32,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// Resume state says this chunk of an incoming object is already stored. Read it back and
    /// hand it to `stored_chunk_read`, or report `stored_chunk_missing`. The sender hears which
    /// chunks this end holds only after every claimed chunk has been checked.
    ReadStoredChunk {
        object: ObjectId,
        index: u32,
        offset: u64,
        len: u32,
    },
    /// Publish the verified object and report the result with `object_published`.
    PublishObject(ObjectId),
    ObjectProgress {
        object: ObjectId,
        direction: ObjectDirection,
        delivered_bytes: u64,
        total_bytes: u64,
    },
    /// The object ended. It comes once for each object, except after `cancel_object` or
    /// `decline_object`, which end it at the application's own request.
    ObjectFinished {
        object: ObjectId,
        direction: ObjectDirection,
        outcome: ObjectOutcome,
    },
}
