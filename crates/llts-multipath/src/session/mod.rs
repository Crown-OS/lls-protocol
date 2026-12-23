//! The composition root: one peer, every lane, every traffic class.

mod bulk;
mod config;
mod control_flow;
mod incoming;
mod join;
mod lane_slot;
mod lanes;
mod multipath_session;
mod outgoing;
mod output;
mod receiving;
mod sending;

pub use config::{SessionConfig, Tuning};
pub use join::{LaneChallenge, LaneProof};
pub use lane_slot::LaneReport;
pub use multipath_session::MultipathSession;
pub use output::{ObjectDirection, ObjectOutcome, Output};
