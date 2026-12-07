use serde::{Deserialize, Serialize};

/// Names one object in a session. The sender allocates it: the initiator uses odd numbers and
/// the responder even numbers, so the two ends never pick the same identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ObjectId(u32);

impl ObjectId {
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Whether the initiator allocated this identifier.
    pub const fn is_initiators(self) -> bool {
        self.0 % 2 == 1
    }
}
