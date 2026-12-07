use serde::{Deserialize, Serialize};

/// The name both ends give one lane of a session.
///
/// It is part of each lane key's derivation, so it is never issued twice in one session: see
/// [`LaneIdAllocator`](crate::medium::LaneIdAllocator).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LaneId(u16);

impl LaneId {
    /// The lane the session starts on. Both ends know it without being told.
    pub const FIRST: Self = Self(1);
    pub const MAX: Self = Self(u16::MAX);

    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    pub const fn as_u16(self) -> u16 {
        self.0
    }

    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}
