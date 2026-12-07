use std::collections::BTreeMap;

use crate::object::{ChunkBitmap, ChunkLayout, ObjectOffer, ResumeState, fold_root};
use crate::wire::LaneId;

/// One copy of a chunk arriving on one lane.
///
/// An ordered lane delivers a chunk's slices in order, so a copy only ever grows at its end.
/// A copy on another lane, sent after a stall or as a tail copy, is kept apart; the first to
/// complete wins and the others are dropped.
#[derive(Debug)]
pub(super) struct PartialChunk {
    pub(super) digest: [u8; 32],
    pub(super) bytes: Vec<u8>,
}

/// An object this end is receiving.
#[derive(Debug)]
pub(super) struct IncomingObject {
    pub(super) offer: ObjectOffer,
    pub(super) layout: ChunkLayout,
    pub(super) accepted: bool,
    pub(super) bitmap: ChunkBitmap,
    /// The digest this end computed for each verified chunk, zero for the others.
    pub(super) digests: Vec<[u8; 32]>,
    pub(super) partial: BTreeMap<(u32, LaneId), PartialChunk>,
    /// Verified chunks handed to storage and not yet reported written, with their digest and
    /// the lane that brought them.
    pub(super) storing: BTreeMap<u32, ([u8; 32], LaneId)>,
    pub(super) sender_root: Option<[u8; 32]>,
    pub(super) delivered_bytes: u64,
}

impl IncomingObject {
    pub(super) fn new(offer: ObjectOffer, layout: ChunkLayout) -> Self {
        Self {
            offer,
            layout,
            accepted: false,
            bitmap: ChunkBitmap::new(layout.count()),
            digests: vec![[0; 32]; layout.count() as usize],
            partial: BTreeMap::new(),
            storing: BTreeMap::new(),
            sender_root: None,
            delivered_bytes: 0,
        }
    }

    /// Takes up what an earlier attempt verified, if it describes the same layout.
    pub(super) fn resume_from(&mut self, resume: &ResumeState) -> bool {
        let Ok(bitmap) = resume.bitmap() else {
            return false;
        };
        let same_layout = resume.layout().is_ok_and(|layout| layout == self.layout);
        if !same_layout || resume.digests.len() != self.digests.len() {
            return false;
        }
        self.delivered_bytes = (0..self.layout.count())
            .filter(|index| bitmap.contains(*index))
            .filter_map(|index| self.layout.len_at(index))
            .map(u64::from)
            .sum();
        self.bitmap = bitmap;
        self.digests.clone_from(&resume.digests);
        true
    }

    pub(super) fn resume_state(&self) -> ResumeState {
        ResumeState::new(&self.layout, &self.bitmap, self.digests.clone())
    }

    pub(super) fn drop_copies_of(&mut self, chunk: u32) {
        self.partial.retain(|(index, _), _| *index != chunk);
    }

    /// Whether the folded root matches every root this end was told, once there is one.
    pub(super) fn verdict(&self) -> Option<bool> {
        if !self.accepted || !self.bitmap.is_complete() {
            return None;
        }
        let expected = self.sender_root.or(self.offer.root)?;
        let folded = fold_root(&self.digests, &self.layout).ok();
        let matches_offer = self.offer.root.is_none_or(|root| Some(root) == folded);
        Some(folded == Some(expected) && matches_offer)
    }
}
