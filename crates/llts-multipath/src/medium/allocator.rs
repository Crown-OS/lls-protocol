use std::collections::BTreeSet;

use crate::MultipathError;
use crate::wire::LaneId;

/// The only source of lane identifiers in a session, and it never issues one twice.
///
/// Each lane key is derived from its identifier, so a reissued identifier would restart a nonce
/// counter under a key that has already used those nonces. The session ends instead.
///
/// Only the initiator allocates. The two ends bring mediums up in whatever order their hardware
/// allows, so numbering on both sides would agree only when those orders matched, and would
/// otherwise seal under keys derived from different identifiers.
#[derive(Debug)]
pub struct LaneIdAllocator {
    next: Option<LaneId>,
    issued: BTreeSet<LaneId>,
}

impl Default for LaneIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl LaneIdAllocator {
    pub const fn new() -> Self {
        Self {
            next: Some(LaneId::FIRST),
            issued: BTreeSet::new(),
        }
    }

    pub fn allocate(&mut self) -> Result<LaneId, MultipathError> {
        let mut lane = self.next.ok_or(MultipathError::LaneIdsExhausted)?;
        while self.issued.contains(&lane) {
            lane = lane.next().ok_or(MultipathError::LaneIdsExhausted)?;
        }
        self.next = lane.next();
        self.issued.insert(lane);
        Ok(lane)
    }

    pub(crate) fn release_unused(&mut self, lane: LaneId) {
        if self.issued.remove(&lane) {
            self.next = Some(self.next.map_or(lane, |next| next.min(lane)));
        }
    }

    /// Records an identifier the peer chose, refusing one this session has seen before.
    pub fn adopt(&mut self, lane: LaneId) -> Result<(), MultipathError> {
        if !self.issued.insert(lane) {
            return Err(MultipathError::LaneAlreadyIssued(lane));
        }
        if self.next.is_some_and(|next| lane >= next) {
            self.next = lane.next();
        }
        Ok(())
    }

    pub fn was_issued(&self, lane: LaneId) -> bool {
        self.issued.contains(&lane)
    }
}
