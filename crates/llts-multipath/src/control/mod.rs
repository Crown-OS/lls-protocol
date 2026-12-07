//! What this layer says to its peer that is not a packet or a slice.

mod message;

pub use message::{ControlMessage, Delivery, EndReason};

#[cfg(test)]
mod tests;
