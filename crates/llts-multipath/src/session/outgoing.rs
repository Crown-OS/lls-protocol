use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::object::{ChunkLayout, ObjectOffer, fold_root};
use crate::schedule::{ChunkScheduler, MarginalContributionProbe};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutgoingState {
    Offered,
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
    /// Chunks read and not yet delivered. Bounded by the lanes' in-flight limits.
    pub(super) loaded: BTreeMap<u32, Arc<[u8]>>,
    pub(super) loading: BTreeSet<u32>,
    /// Every chunk's digest, filled as chunks are read. The root needs all of them.
    pub(super) digests: Vec<Option<[u8; 32]>>,
    pub(super) missing_digests: u32,
    pub(super) root_sent: bool,
    /// When to send the offer, or the root, again if the peer has not answered.
    pub(super) next_resend_micros: Option<u64>,
}

impl OutgoingObject {
    /// How long the sender waits for an answer to its offer, or for the verdict once every
    /// chunk is acknowledged, before it sends again. A lane can die with a control frame in its
    /// socket buffer, so no step may depend on exactly one copy of a message.
    pub(super) const RESEND_MICROS: u64 = 1_000_000;

    pub(super) fn new(offer: ObjectOffer, layout: ChunkLayout, now_micros: u64) -> Self {
        Self {
            offer,
            layout,
            state: OutgoingState::Offered,
            scheduler: ChunkScheduler::new(layout),
            probe: MarginalContributionProbe::new(now_micros),
            loaded: BTreeMap::new(),
            loading: BTreeSet::new(),
            digests: vec![None; layout.count() as usize],
            missing_digests: layout.count(),
            root_sent: false,
            next_resend_micros: Some(now_micros.saturating_add(Self::RESEND_MICROS)),
        }
    }

    /// The root, once every chunk has been read at least once.
    pub(super) fn root(&self) -> Option<[u8; 32]> {
        if self.missing_digests > 0 {
            return None;
        }
        let digests: Option<Vec<[u8; 32]>> = self.digests.iter().copied().collect();
        fold_root(&digests?, &self.layout).ok()
    }
}
