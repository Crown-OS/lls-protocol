use serde::{Deserialize, Serialize};

/// One try at sending one chunk on one lane.
///
/// A chunk can go out more than once: again after a stall, as a tail copy, or after its lane
/// went away. Each slice carries the attempt, and the receiver gives it back in the
/// acknowledgement. The sender then times the copy that arrived, and a lane writer stops a copy
/// that the scheduler took back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AttemptId(u32);

impl AttemptId {
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    pub const fn as_u32(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}
