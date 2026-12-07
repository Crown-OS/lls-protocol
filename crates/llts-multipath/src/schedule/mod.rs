//! Which chunk goes down which lane, and whether a lane is worth keeping.

mod chunk_scheduler;
mod lane_load;
mod probe;

pub use chunk_scheduler::{Assignment, ChunkScheduler, LaneStats};
pub use lane_load::LaneLoad;
pub use probe::{MarginalContributionProbe, ProbeAction};

#[cfg(test)]
mod tests;
