use crate::MultipathError;
use crate::object::{AttemptId, ObjectId};
use crate::util::bytes;

/// The front of a [`FrameKind::Slice`](super::FrameKind::Slice) body.
///
/// ```text
/// 0   object     u32 LE
/// 4   chunk      u32 LE
/// 8   attempt    u32 LE   which send of this chunk the slice belongs to
/// 12  offset     u32 LE   byte offset of this slice inside its chunk
/// 16  digest     [u8;32]  only when offset is 0: the chunk's BLAKE3 chaining value
/// ```
///
/// The chunk index travels explicitly, because the scheduler moves chunks between lanes and a
/// stalled chunk can arrive twice. The attempt comes back in the acknowledgement, so the sender
/// times the copy that arrived and not an earlier one. The digest rides on the first slice so the receiver can check
/// a chunk the moment its last slice lands, with no verification tree sent in advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceHeader {
    pub object: ObjectId,
    pub chunk: u32,
    pub attempt: AttemptId,
    pub offset: u32,
    pub digest: Option<[u8; 32]>,
}

impl SliceHeader {
    pub const FIXED_LEN: usize = 16;
    pub const DIGEST_LEN: usize = 32;

    pub const fn encoded_len(&self) -> usize {
        if self.digest.is_some() {
            Self::FIXED_LEN + Self::DIGEST_LEN
        } else {
            Self::FIXED_LEN
        }
    }

    pub fn write_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.object.as_u32().to_le_bytes());
        out.extend_from_slice(&self.chunk.to_le_bytes());
        out.extend_from_slice(&self.attempt.as_u32().to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        if let Some(digest) = &self.digest {
            out.extend_from_slice(digest);
        }
    }

    /// Parses the header and returns it with the payload that follows.
    pub fn parse(body: &[u8]) -> Result<(Self, &[u8]), MultipathError> {
        let truncated = |needed| MultipathError::Truncated {
            needed,
            available: body.len(),
        };
        let object =
            ObjectId::new(bytes::read_u32_le(body, 0).ok_or_else(|| truncated(Self::FIXED_LEN))?);
        let chunk = bytes::read_u32_le(body, 4).ok_or_else(|| truncated(Self::FIXED_LEN))?;
        let attempt = bytes::read_u32_le(body, 8).ok_or_else(|| truncated(Self::FIXED_LEN))?;
        let offset = bytes::read_u32_le(body, 12).ok_or_else(|| truncated(Self::FIXED_LEN))?;
        let (digest, payload_at) = if offset == 0 {
            let end = Self::FIXED_LEN + Self::DIGEST_LEN;
            let digest: [u8; 32] = body
                .get(Self::FIXED_LEN..end)
                .and_then(|slice| slice.try_into().ok())
                .ok_or_else(|| truncated(end))?;
            (Some(digest), end)
        } else {
            (None, Self::FIXED_LEN)
        };
        let payload = body
            .get(payload_at..)
            .ok_or_else(|| truncated(payload_at))?;
        Ok((
            Self {
                object,
                chunk,
                attempt: AttemptId::new(attempt),
                offset,
                digest,
            },
            payload,
        ))
    }
}
