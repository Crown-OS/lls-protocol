use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::aead::{AeadInOut, KeyInit};

use super::nonce::lane_nonce;
use super::{LaneKey, SessionTag};
use crate::MultipathError;
use crate::route::TrafficClass;
use crate::wire::{FrameHeader, FrameKind, LaneId, TAG_LEN};

/// Seals the frames one lane sends.
///
/// Exactly one writer may own it: the counter goes up in the order frames are sealed, and the
/// peer expects them in that order on an ordered lane. Sealing at the moment a frame goes to the
/// wire is what keeps the two orders the same.
pub struct LaneSealer {
    cipher: ChaCha20Poly1305,
    lane: LaneId,
    counter: u64,
}

impl core::fmt::Debug for LaneSealer {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("LaneSealer")
            .field("lane", &self.lane)
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

impl LaneSealer {
    pub fn new(key: &LaneKey, lane: LaneId) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.as_bytes().into()),
            lane,
            counter: 0,
        }
    }

    pub const fn frames_sealed(&self) -> u64 {
        self.counter
    }

    /// Seals `frame` in place: it holds [`FrameHeader::LEN`] bytes of space and then the body.
    /// Writes the header into that space, encrypts the body and appends the tag.
    pub fn seal(
        &mut self,
        kind: FrameKind,
        class: TrafficClass,
        frame: &mut Vec<u8>,
    ) -> Result<(), MultipathError> {
        let next_counter = self.next_counter()?;
        let body_len = frame.len().saturating_sub(FrameHeader::LEN);
        let header = FrameHeader::new(kind, self.lane, class, self.sequence(), body_len)?;
        let (header_slot, body) =
            frame
                .split_at_mut_checked(FrameHeader::LEN)
                .ok_or(MultipathError::Truncated {
                    needed: FrameHeader::LEN,
                    available: body_len,
                })?;
        header_slot.copy_from_slice(&header.to_bytes());
        let tag = self
            .cipher
            .encrypt_inout_detached(&lane_nonce(self.counter), header_slot, InOutBuf::from(body))
            .map_err(|_| MultipathError::NotAuthentic)?;
        frame.extend_from_slice(&tag);
        self.counter = next_counter;
        Ok(())
    }

    /// The first frame on a lane: the session tag in the clear, authenticated under the lane key.
    pub fn seal_hello(&mut self, tag: &SessionTag) -> Result<Vec<u8>, MultipathError> {
        let next_counter = self.next_counter()?;
        let header = FrameHeader::new(
            FrameKind::Hello,
            self.lane,
            TrafficClass::Control,
            self.sequence(),
            tag.len(),
        )?;
        let mut frame = Vec::with_capacity(header.frame_len());
        frame.extend_from_slice(&header.to_bytes());
        frame.extend_from_slice(tag);
        let aead_tag = self
            .cipher
            .encrypt_inout_detached(
                &lane_nonce(self.counter),
                &frame,
                InOutBuf::from(&mut [][..]),
            )
            .map_err(|_| MultipathError::NotAuthentic)?;
        frame.extend_from_slice(&aead_tag);
        debug_assert_eq!(frame.len(), FrameHeader::LEN + tag.len() + TAG_LEN);
        self.counter = next_counter;
        Ok(frame)
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "the header carries the low 32 bits of the counter by design"
    )]
    const fn sequence(&self) -> u32 {
        self.counter as u32
    }

    const fn next_counter(&self) -> Result<u64, MultipathError> {
        match self.counter.checked_add(1) {
            Some(next) => Ok(next),
            None => Err(MultipathError::NonceSpaceExhausted(self.lane)),
        }
    }
}
