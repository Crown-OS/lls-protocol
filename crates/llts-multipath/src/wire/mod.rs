//! Byte layout of a lane frame.
//!
//! Allocation-free and I/O-free: every parser is a total function over `&[u8]` that yields a value
//! or a [`MultipathError`](crate::MultipathError).

mod frame_header;
mod frame_kind;
mod lane_id;
mod slice_header;
mod stream_framer;

pub use frame_header::FrameHeader;
pub use frame_kind::FrameKind;
pub use lane_id::LaneId;
pub use slice_header::SliceHeader;
pub use stream_framer::StreamFramer;

/// Bytes an AEAD tag adds to every sealed frame.
pub const TAG_LEN: usize = 16;

/// Largest body the 24-bit length field can name.
pub const MAX_BODY_LEN: usize = 0x00FF_FFFF;

#[cfg(test)]
mod tests;
