use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::object::{ChunkBitmap, ChunkLayout, ObjectOffer, fold_root};
use crate::schedule::{ChunkScheduler, MarginalContributionProbe};

/// What the receiver's accept said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AcceptTerms {
    pub(super) window_chunks: u32,
    pub(super) held_pages: u32,
}

/// The pages of held chunks, collected before any chunk goes out. Pages can overtake the
/// accept on a faster lane, so collection can start before the accept arrives.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct HeldCollection {
    pub(super) held: ChunkBitmap,
    pub(super) pages: BTreeSet<u32>,
    pub(super) accept: Option<AcceptTerms>,
}

impl HeldCollection {
    /// The accept, once it and every page it announced are in.
    pub(super) fn complete_terms(&self) -> Option<AcceptTerms> {
        self.accept
            .filter(|terms| self.pages.len() >= terms.held_pages as usize)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum OutgoingState {
    Offered,
    /// Accepted with held chunks; waiting for every page of them.
    Collecting(HeldCollection),
    Sending,
}

/// An object this end is sending.
#[derive(Debug)]
pub(super) struct OutgoingObject {
    pub(super) offer: ObjectOffer,
    pub(super) layout: ChunkLayout,
    pub(super) state: OutgoingState,
    pub(super) scheduler: ChunkScheduler,
    pub(super) probe: MarginalContributionProbe,
    /// Chunks read and not yet delivered. The receive window bounds them.
    pub(super) loaded: BTreeMap<u32, Arc<[u8]>>,
    /// Loads asked for so a lane can send the chunk.
    pub(super) loading: BTreeSet<u32>,
    /// Loads asked for only to hash a chunk the receiver already holds.
    pub(super) rehashing: BTreeSet<u32>,
    /// The next held chunk to consider for a rehash load.
    pub(super) rehash_next: u32,
    /// Every chunk's digest, filled as chunks are read. The root needs all of them.
    pub(super) digests: Vec<Option<[u8; 32]>>,
    pub(super) missing_digests: u32,
    pub(super) root: Option<[u8; 32]>,
    pub(super) root_sent: bool,
    /// When to send the offer, or the root, again if the peer has not answered.
    pub(super) next_resend_micros: Option<u64>,
    /// The newest acknowledgement sequence seen, so an older one that crossed it on another
    /// lane does not bring back a stale storage count.
    pub(super) last_ack_sequence: u32,
}

impl OutgoingObject {
    /// How long the sender waits for an answer to its offer, or for the verdict once every
    /// chunk is acknowledged, before it sends again. A lane can die with a control frame in its
    /// socket buffer, so no step may depend on exactly one copy of a message.
    pub(super) const RESEND_MICROS: u64 = 1_000_000;
    /// Rehash loads of held chunks in flight at once, so a large resume does not ask for every
    /// held chunk at the same time.
    pub(super) const MAX_REHASH_LOADS: usize = 4;

    pub(super) fn new(offer: ObjectOffer, layout: ChunkLayout, now_micros: u64) -> Self {
        Self {
            offer,
            layout,
            state: OutgoingState::Offered,
            scheduler: ChunkScheduler::new(layout),
            probe: MarginalContributionProbe::new(now_micros),
            loaded: BTreeMap::new(),
            loading: BTreeSet::new(),
            rehashing: BTreeSet::new(),
            rehash_next: 0,
            digests: vec![None; layout.count() as usize],
            missing_digests: layout.count(),
            root: (layout.count() == 0)
                .then(|| fold_root(&[], &layout).ok())
                .flatten(),
            root_sent: false,
            next_resend_micros: Some(now_micros.saturating_add(Self::RESEND_MICROS)),
            last_ack_sequence: 0,
        }
    }

    pub(super) fn is_sending(&self) -> bool {
        self.state == OutgoingState::Sending
    }

    /// Keeps a chunk's digest, and folds the root once the last one is in.
    pub(super) fn record_digest(&mut self, index: u32, digest: [u8; 32]) {
        if let Some(slot) = self.digests.get_mut(index as usize)
            && slot.replace(digest).is_none()
        {
            self.missing_digests = self.missing_digests.saturating_sub(1);
        }
        if self.missing_digests == 0 && self.root.is_none() {
            let digests: Option<Vec<[u8; 32]>> = self.digests.iter().copied().collect();
            self.root = digests.and_then(|digests| fold_root(&digests, &self.layout).ok());
        }
    }
}
