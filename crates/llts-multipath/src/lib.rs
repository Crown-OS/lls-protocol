//! Multi-medium transport for CrownLink.
//!
//! A laptop and a phone are often connected several ways at once: Wi-Fi, a USB cable and
//! Bluetooth. This crate makes those connections into lanes of one session and moves any
//! CrownLink traffic across them. The design comes from `ffsp-protocol`, which proved it for files:
//!
//! - Each lane has its own key in each direction, derived from the lane identifier, so lanes
//!   never share a nonce counter and never coordinate. Only the initiator allocates identifiers,
//!   and it never issues one twice.
//! - Bulk objects are split into chunks that verify on their own. A pull-based scheduler gives a
//!   lane a chunk only if that lane will not delay the end of the object. It moves stalled chunks
//!   to other lanes and sends tail copies, so a slow lane never decides when an object ends.
//! - A probe measures the aggregate with and without the weakest lane and parks a lane that
//!   makes things slower.
//!
//! Three things are new, because this layer also carries input, audio and video:
//!
//! - Every llts packet class has a route: input goes on the two fastest lanes, and video and
//!   audio stay on one lane with hysteresis, so frames do not arrive out of order.
//! - Chunks travel as small sealed slices, sized from each lane's rate. A keypress waits behind
//!   one slice at most, never behind a megabyte on Bluetooth.
//! - The sender does not read the whole object before the first byte moves. Each chunk carries
//!   its BLAKE3 chaining value. The receiver checks each chunk on arrival, and at the end it checks
//!   the folded root against the sender's root.
//!
//! Nothing here does I/O or reads a clock. The runtime gives each lane's frames to
//! [`session::MultipathSession::receive_frame`], pulls frames for a writable lane with
//! [`session::MultipathSession::poll_transmit`], and carries out each
//! [`session::Output`].

#![forbid(unsafe_code)]

mod error;

pub mod control;
pub mod crypto;
pub mod lane;
pub mod medium;
pub mod object;
pub mod route;
pub mod schedule;
pub mod session;
pub mod wire;

pub(crate) mod util;

pub use error::MultipathError;
