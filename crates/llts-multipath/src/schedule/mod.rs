//! Which chunk goes down which lane, and whether a lane is worth keeping.

mod chunk_scheduler;
mod delivery_counter;
mod lane_load;
mod lane_state;
mod probe;

pub use chunk_scheduler::{Assignment, ChunkScheduler, LaneEstimate, LaneStats};
pub use delivery_counter::DeliveryCounter;
pub use lane_load::LaneLoad;
pub use probe::{MarginalContributionProbe, ProbeAction};

#[cfg(test)]
mod tests;
