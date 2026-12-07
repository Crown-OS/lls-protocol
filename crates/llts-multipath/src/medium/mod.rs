//! The ways two devices can reach each other, and what to expect from each.

mod allocator;
mod bring_up;
mod kind;
mod profile;

pub use allocator::LaneIdAllocator;
pub use bring_up::bring_up_order;
pub use kind::Medium;
pub use profile::{Delivery, LaneFlags, LaneProfile, MAX_STREAM_FRAME_LEN, RadioGroup};

#[cfg(test)]
mod tests;
