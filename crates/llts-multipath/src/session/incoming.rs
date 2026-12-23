use std::collections::{BTreeMap, BTreeSet};

use crate::object::{AttemptId, ChunkBitmap, ChunkLayout, ObjectOffer, ResumeState, fold_root};
use crate::wire::LaneId;

/// One copy of a chunk arriving on one lane.
///
/// An ordered lane delivers a chunk's slices in order, so a copy only ever grows at its end.
/// A copy on another lane, sent after a stall or as a tail copy, is kept apart; the first to
/// complete wins and the others are dropped.
#[derive(Debug)]
pub(super) struct PartialChunk {
    pub(super) attempt: AttemptId,
    pub(super) digest: [u8; 32],
    pub(super) bytes: Vec<u8>,
}

/// Chunks that resume state says are on disk, read back before the sender hears of them.
#[derive(Debug)]
pub(super) struct ResumeCheck {
    pub(super) claimed: ChunkBitmap,
    pub(super) next: u32,
    pub(super) reading: BTreeSet<u32>,
}

#[derive(Debug)]
pub(super) enum IncomingPhase {
    /// Waiting for the application. Nothing in proportion to the object is allocated yet, so
    /// a peer cannot use offers to fill memory.
    Offered,
    /// Accepted with resume state, and reading the held chunks back from storage.
    Checking(ResumeCheck),
    /// The sender knows what this end holds and sends the rest.
    Receiving,
    Publishing,
}

/// An object this end is receiving.
#[derive(Debug)]
pub(super) struct IncomingObject {
    pub(super) offer: ObjectOffer,
    pub(super) requires_publish: bool,
    pub(super) layout: ChunkLayout,
    pub(super) phase: IncomingPhase,
    /// The receive credit given to the sender: chunks sent and not yet acknowledged.
    pub(super) window_chunks: u32,
    pub(super) bitmap: ChunkBitmap,
    /// The digest this end computed for each verified chunk, zero for the others.
    pub(super) digests: Vec<[u8; 32]>,
    pub(super) partial: BTreeMap<(u32, LaneId), PartialChunk>,
    /// Chunks that arrived and wait for storage, with their digest.
    pub(super) storing: BTreeMap<u32, [u8; 32]>,
    pub(super) sender_root: Option<[u8; 32]>,
    pub(super) delivered_bytes: u64,
    /// The sequence of the last acknowledgement sent for this object.
    pub(super) acks_sent: u32,
    /// When to send the credit again if no slice arrives before then. A credit lost on the wire
    /// would otherwise leave a sender at the end of its window waiting for ever.
    pub(super) credit_due_micros: Option<u64>,
    /// Complete copies whose bytes did not match their digest.
    pub(super) bad_copies: u32,
}

impl IncomingObject {
    pub(super) fn new(offer: ObjectOffer, layout: ChunkLayout) -> Self {
        Self {
            offer,
            requires_publish: false,
            layout,
            phase: IncomingPhase::Offered,
            window_chunks: 0,
            bitmap: ChunkBitmap::new(0),
            digests: Vec::new(),
            partial: BTreeMap::new(),
            storing: BTreeMap::new(),
            sender_root: None,
            delivered_bytes: 0,
            acks_sent: 0,
            credit_due_micros: None,
            bad_copies: 0,
        }
    }

    pub(super) const fn is_receiving(&self) -> bool {
        matches!(self.phase, IncomingPhase::Receiving)
    }

    /// Allocates what receiving needs. Resume state that describes the same layout is held as
    /// a claim, to be read back before the sender learns of it.
    pub(super) fn accept(&mut self, resume: Option<&ResumeState>, window_chunks: u32) {
        let count = self.layout.count();
        self.window_chunks = window_chunks;
        self.bitmap = ChunkBitmap::new(count);
        self.digests = vec![[0; 32]; count as usize];
        let claimed = resume.and_then(|state| {
            let same_layout = state.layout().is_ok_and(|layout| layout == self.layout);
            let bitmap = state.bitmap().ok()?;
            (same_layout && state.digests.len() == self.digests.len() && bitmap.completed() > 0)
                .then_some((bitmap, state))
        });
        self.phase = match claimed {
            Some((claimed, state)) => {
                self.digests.clone_from(&state.digests);
                IncomingPhase::Checking(ResumeCheck {
                    claimed,
                    next: 0,
                    reading: BTreeSet::new(),
                })
            }
            None => IncomingPhase::Receiving,
        };
    }

    /// Records what reading back a claimed chunk found. Returns whether it was being read.
    pub(super) fn checked(&mut self, index: u32, digest: Option<[u8; 32]>) -> bool {
        let IncomingPhase::Checking(check) = &mut self.phase else {
            return false;
        };
        if !check.reading.remove(&index) {
            return false;
        }
        let Some(claimed) = self.digests.get_mut(index as usize) else {
            return false;
        };
        if digest == Some(*claimed) {
            self.bitmap.insert(index);
            let len = self.layout.len_at(index).unwrap_or_default();
            self.delivered_bytes = self.delivered_bytes.saturating_add(u64::from(len));
        } else {
            *claimed = [0; 32];
        }
        true
    }

    /// What to persist so the object can continue later. Only chunks this end verified count.
    pub(super) fn resume_state(&self) -> Option<ResumeState> {
        self.is_receiving()
            .then(|| ResumeState::new(&self.layout, &self.bitmap, self.digests.clone()))
    }

    pub(super) fn drop_copies_of(&mut self, chunk: u32) {
        self.partial.retain(|(index, _), _| *index != chunk);
    }

    /// Whether the folded root matches every root this end was told, once there is one.
    pub(super) fn verdict(&self) -> Option<bool> {
        if !self.is_receiving() || !self.bitmap.is_complete() || !self.storing.is_empty() {
            return None;
        }
        let expected = self.sender_root.or(self.offer.root)?;
        let folded = fold_root(&self.digests, &self.layout).ok();
        let matches_offer = self.offer.root.is_none_or(|root| Some(root) == folded);
        Some(folded == Some(expected) && matches_offer)
    }
}
