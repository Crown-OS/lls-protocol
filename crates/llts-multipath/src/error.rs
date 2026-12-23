use thiserror::Error;

use crate::object::ObjectId;
use crate::wire::LaneId;

/// Everything that can go wrong in the multipath layer.
#[derive(Debug, Error)]
pub enum MultipathError {
    #[error("frame truncated: needed {needed} bytes, {available} available")]
    Truncated { needed: usize, available: usize },

    #[error("frame kind {0} is not known to this protocol version")]
    UnknownFrameKind(u8),

    #[error("traffic class {0} is not known to this protocol version")]
    UnknownTrafficClass(u8),

    #[error("medium byte {0} is not known to this protocol version")]
    UnknownMedium(u8),

    #[error("frame of {len} bytes exceeds the lane's {max} byte limit")]
    FrameTooLong { len: usize, max: usize },

    #[error("no randomness available for the lane challenge")]
    Randomness(#[from] getrandom::Error),

    #[error("lane frame limit is outside the supported range")]
    InvalidProfile,

    #[error("the session queue is full")]
    Backpressure,

    #[error("the frame failed authentication")]
    NotAuthentic,

    #[error("lane {lane:?} expected sequence {expected}, received {received}")]
    SequenceDesync {
        lane: LaneId,
        expected: u32,
        received: u32,
    },

    #[error("lane {lane:?} already accepted counter {counter}")]
    Replayed { lane: LaneId, counter: u64 },

    #[error("lane {0:?} has used every nonce its key allows")]
    NonceSpaceExhausted(LaneId),

    #[error("this session has used every object identifier")]
    ObjectIdsExhausted,

    #[error("the peer used object identifier {0:?}, which this end allocates")]
    ForeignObjectId(ObjectId),

    #[error("bulk data travels as objects; offer it with offer_object")]
    BulkNeedsObject,

    #[error("this session has used every lane identifier")]
    LaneIdsExhausted,

    #[error("lane identifier {0:?} was already issued in this session")]
    LaneAlreadyIssued(LaneId),

    #[error("lane {0:?} was detached; its key has used nonces, so it never comes back")]
    LaneRetired(LaneId),

    #[error("lane {0:?} is not attached to this session")]
    UnknownLane(LaneId),

    #[error("lane {0:?} sent traffic before its hello")]
    HelloRequired(LaneId),

    #[error("no attached lane can carry this traffic")]
    NoLane,

    #[error("only the session initiator allocates lane identifiers")]
    NotInitiator,

    #[error("the hello names a different session")]
    ForeignSession,

    #[error("control message: {0}")]
    Control(#[from] postcard::Error),

    #[error("object {0:?} is not known to this session")]
    UnknownObject(ObjectId),

    #[error("object of {0} bytes has more chunks than a chunk index can name")]
    ObjectTooLarge(u64),

    #[error("object metadata of {0} bytes is over the limit")]
    MetadataTooLong(usize),

    #[error("chunk {index} is out of range for an object of {count} chunks")]
    ChunkOutOfRange { index: u32, count: u32 },

    #[error("chunk {index} has {actual} bytes, expected {expected}")]
    ChunkLengthMismatch {
        index: u32,
        expected: u32,
        actual: usize,
    },

    #[error("chunk {index} does not match its chaining value")]
    ChunkCorrupt { index: u32 },

    #[error("the folded root does not match the sender's root")]
    RootMismatch,

    #[error("resume bitmap is {actual} bytes, expected {expected}")]
    BitmapLength { expected: usize, actual: usize },

    #[error("a subtree at offset {0} is not aligned to its chunk length")]
    UnalignedSubtree(u64),
}
