//! What one lane measures about itself and what waits to go out on it.

mod estimator;
mod outbox;

pub use estimator::LaneEstimator;
pub use outbox::{Outbox, OutgoingFrame, Turn};

#[cfg(test)]
mod tests;
