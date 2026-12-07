use super::{FrameKind, LaneId, MAX_BODY_LEN, TAG_LEN};
use crate::MultipathError;
use crate::route::TrafficClass;
use crate::util::bytes;

/// The twelve bytes in front of every lane frame.
///
/// The same bytes are the length prefix a stream lane needs to find the next frame, the routing
/// header, and the associated data the AEAD authenticates.
///
/// ```text
/// 0  body_len   u24 LE   body bytes, tag excluded
/// 3  kind       u8
/// 4  lane       u16 LE
/// 6  class      u8       traffic class, for the receiver's queues and statistics
/// 7  reserved   u8       zero
/// 8  sequence   u32 LE   low 32 bits of the lane's nonce counter
/// ```
///
/// On an ordered lane the counter never travels: both ends count in step, and the sequence is
/// a desync check. On a datagram lane the receiver extends it to 64 bits and checks a replay
/// window, because datagrams can be lost or reordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    body_len: u32,
    kind: FrameKind,
    lane: LaneId,
    class: TrafficClass,
    sequence: u32,
}

impl FrameHeader {
    pub const LEN: usize = 12;

    pub fn new(
        kind: FrameKind,
        lane: LaneId,
        class: TrafficClass,
        sequence: u32,
        body_len: usize,
    ) -> Result<Self, MultipathError> {
        if body_len > MAX_BODY_LEN {
            return Err(MultipathError::FrameTooLong {
                len: body_len,
                max: MAX_BODY_LEN,
            });
        }
        let body_len = u32::try_from(body_len).map_err(|_| MultipathError::FrameTooLong {
            len: body_len,
            max: MAX_BODY_LEN,
        })?;
        Ok(Self {
            body_len,
            kind,
            lane,
            class,
            sequence,
        })
    }

    pub fn parse(source: &[u8]) -> Result<Self, MultipathError> {
        let truncated = || MultipathError::Truncated {
            needed: Self::LEN,
            available: source.len(),
        };
        let body_len = bytes::read_u24_le(source, 0).ok_or_else(truncated)?;
        let kind = FrameKind::from_byte(*source.get(3).ok_or_else(truncated)?)?;
        let lane = LaneId::new(bytes::read_u16_le(source, 4).ok_or_else(truncated)?);
        let class = TrafficClass::from_byte(*source.get(6).ok_or_else(truncated)?)?;
        let sequence = bytes::read_u32_le(source, 8).ok_or_else(truncated)?;
        Ok(Self {
            body_len,
            kind,
            lane,
            class,
            sequence,
        })
    }

    pub const fn to_bytes(self) -> [u8; Self::LEN] {
        let [len_low, len_mid, len_high] = bytes::u24_le(self.body_len);
        let [lane_low, lane_high] = self.lane.as_u16().to_le_bytes();
        let [s0, s1, s2, s3] = self.sequence.to_le_bytes();
        [
            len_low,
            len_mid,
            len_high,
            self.kind.as_byte(),
            lane_low,
            lane_high,
            self.class.as_byte(),
            0,
            s0,
            s1,
            s2,
            s3,
        ]
    }

    pub const fn body_len(self) -> usize {
        self.body_len as usize
    }

    pub const fn kind(self) -> FrameKind {
        self.kind
    }

    pub const fn lane(self) -> LaneId {
        self.lane
    }

    pub const fn class(self) -> TrafficClass {
        self.class
    }

    pub const fn sequence(self) -> u32 {
        self.sequence
    }

    /// Bytes the whole frame occupies on a lane: header, body and tag.
    pub const fn frame_len(self) -> usize {
        let tag = if self.kind.is_sealed() { TAG_LEN } else { 0 };
        Self::LEN + self.body_len as usize + tag
    }
}
