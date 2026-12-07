//! The composition root: one peer, every lane, every traffic class.

mod bulk;
mod config;
mod control_flow;
mod incoming;
mod lane_slot;
mod lanes;
mod multipath_session;
mod outgoing;
mod output;

pub use config::{SessionConfig, Tuning};
pub use lane_slot::LaneReport;
pub use multipath_session::MultipathSession;
pub use output::{ObjectDirection, ObjectOutcome, Output};
