use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::object::{ChunkLayout, fold_root};
use crate::schedule::{ChunkScheduler, MarginalContributionProbe};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutgoingState {
    Offered,
    Sending,
}

/// An object this end is sending.
#[derive(Debug)]
pub(super) struct OutgoingObject {
    pub(super) layout: ChunkLayout,
    pub(super) state: OutgoingState,
    pub(super) scheduler: ChunkScheduler,
    pub(super) probe: MarginalContributionProbe,
    /// Chunks read and not yet delivered. Bounded by the lanes' in-flight limits.
    pub(super) loaded: BTreeMap<u32, Arc<[u8]>>,
    pub(super) loading: BTreeSet<u32>,
    /// Every chunk's digest, filled as chunks are read. The root needs all of them.
    pub(super) digests: Vec<Option<[u8; 32]>>,
    pub(super) root_sent: bool,
}

impl OutgoingObject {
    pub(super) fn new(layout: ChunkLayout, now_micros: u64) -> Self {
        Self {
            layout,
            state: OutgoingState::Offered,
            scheduler: ChunkScheduler::new(layout),
            probe: MarginalContributionProbe::new(now_micros),
            loaded: BTreeMap::new(),
            loading: BTreeSet::new(),
            digests: vec![None; layout.count() as usize],
            root_sent: false,
        }
    }

    /// The root, once every chunk has been read at least once.
    pub(super) fn root(&self) -> Option<[u8; 32]> {
        let digests: Option<Vec<[u8; 32]>> = self.digests.iter().copied().collect();
        fold_root(&digests?, &self.layout).ok()
    }
}
