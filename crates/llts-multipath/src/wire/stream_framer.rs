use super::FrameHeader;
use crate::MultipathError;

/// Cuts a byte stream into whole frames, for lanes that deliver bytes rather than frames.
///
/// TCP, a USB bulk pipe and an RFCOMM socket all hand over whatever bytes have arrived, which can
/// be half a header or three frames at once. Push what was read, then take frames until there
/// are none. The header's length field is the only framing, so a stream lane adds no bytes.
#[derive(Debug)]
pub struct StreamFramer {
    buffer: Vec<u8>,
    max_frame_len: usize,
}

impl StreamFramer {
    pub fn new(max_frame_len: usize) -> Self {
        Self {
            buffer: Vec::with_capacity(max_frame_len.min(64 * 1024)),
            max_frame_len,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Takes the next whole frame, or `None` until more bytes arrive.
    ///
    /// A frame longer than the lane allows is fatal to the lane: the stream is then part way
    /// through a frame with no way to find the next one, and draining it would let a peer name
    /// any length it liked and have us read it.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, MultipathError> {
        if self.buffer.len() < FrameHeader::LEN {
            return Ok(None);
        }
        let header = FrameHeader::parse(&self.buffer)?;
        let frame_len = header.frame_len();
        if frame_len > self.max_frame_len {
            return Err(MultipathError::FrameTooLong {
                len: frame_len,
                max: self.max_frame_len,
            });
        }
        if self.buffer.len() < frame_len {
            return Ok(None);
        }
        let rest = self.buffer.split_off(frame_len);
        Ok(Some(std::mem::replace(&mut self.buffer, rest)))
    }
}
