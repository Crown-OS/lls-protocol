use std::collections::{BTreeMap, VecDeque};

use crate::lane::LaneEstimator;
use crate::medium::{LaneProfile, RadioGroup};
use crate::object::{ChunkBitmap, ChunkLayout};
use crate::schedule::LaneLoad;
use crate::util::rate::bytes_in;
use crate::wire::LaneId;

/// One chunk handed to one lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Assignment {
    pub index: u32,
    pub lane: LaneId,
    pub len: u32,
    /// A second copy of a tail chunk, so one slow lane cannot decide when the object ends.
    pub duplicate: bool,
}

/// What one lane actually did, as opposed to what it was predicted to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneStats {
    pub lane: LaneId,
    pub delivered_bytes: u64,
    pub delivered_chunks: u32,
    pub duplicate_wins: u32,
    pub stalls: u32,
    pub inflight_chunks: u32,
    pub inflight_limit: u32,
    pub bandwidth_kbps: u32,
    pub rtt_micros: u32,
    pub suspect: bool,
    pub parked: bool,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    assigned_at_micros: u64,
    deadline_micros: u64,
    len: u32,
    queued_ahead_bytes: u64,
}

#[derive(Debug)]
struct LaneState {
    radio_group: RadioGroup,
    estimator: LaneEstimator,
    queued_bytes: u64,
    ahead_bytes: u64,
    inflight_chunks: u32,
    /// When the lane last finished a chunk, so the next one is charged only for its own sending
    /// time, not the time it waited behind its predecessors.
    idle_since_micros: u64,
    delivered_bytes: u64,
    delivered_chunks: u32,
    duplicate_wins: u32,
    stalls: u32,
    /// Missed a deadline, and nothing has arrived from it since. A suspect lane takes no new
    /// work until it proves it is alive (CMT-PF, Natarajan et al. 2009).
    suspect: bool,
    suspended: bool,
    parked: bool,
}

impl LaneState {
    const fn new(profile: &LaneProfile) -> Self {
        Self {
            radio_group: profile.radio_group,
            estimator: LaneEstimator::from_profile(profile),
            queued_bytes: 0,
            ahead_bytes: 0,
            inflight_chunks: 0,
            idle_since_micros: 0,
            delivered_bytes: 0,
            delivered_chunks: 0,
            duplicate_wins: 0,
            stalls: 0,
            suspect: false,
            suspended: false,
            parked: false,
        }
    }

    const fn is_working(&self) -> bool {
        !self.suspended && !self.parked
    }

    const fn load(&self, lane: LaneId) -> LaneLoad {
        LaneLoad {
            lane,
            queued_bytes: self.queued_bytes,
            ahead_bytes: self.ahead_bytes,
            estimator: self.estimator,
        }
    }

    fn observe_service(&mut self, assigned_at_micros: u64, now_micros: u64, len: u32) {
        let began = assigned_at_micros.max(self.idle_since_micros);
        self.estimator
            .observe_delivery(u64::from(len), now_micros.saturating_sub(began));
        self.idle_since_micros = now_micros;
        self.suspect = false;
    }

    /// How many chunks this lane may hold at once.
    ///
    /// Enough to cover what the lane sends in [`ChunkScheduler::QUEUE_TARGET_MICROS`] plus a
    /// round trip, so it never idles waiting for an acknowledgement, and never less than two
    /// once measured, for the same reason. An unmeasured lane holds one: queueing on a wrong
    /// hint is what stalls.
    fn inflight_limit(&self, chunk_len: u32, ceiling: u32) -> u32 {
        if !self.estimator.is_measured() {
            return 1;
        }
        let window = ChunkScheduler::QUEUE_TARGET_MICROS
            .saturating_add(u64::from(self.estimator.rtt_micros()));
        let bytes = bytes_in(self.estimator.bandwidth_kbps(), window);
        let earned = u32::try_from(bytes.div_ceil(u64::from(chunk_len.max(1)))).unwrap_or(u32::MAX);
        earned.clamp(2, ceiling.max(2))
    }
}

/// Decides which chunk of one object goes down which lane.
///
/// Order does not matter here, and that is what makes the approach work: a chunk verifies on its
/// own, so a stalled chunk can go to another lane, and a chunk that arrives twice costs nothing.
/// There is no reorder buffer and no head-of-line blocking between lanes.
///
/// Lanes pull: a lane's writer asks for work only when it has room, and gets a chunk only if it
/// would deliver it before the fastest lane could send everything still unassigned
/// (earliest-completion-first, Lim et al. 2017). A slow lane therefore helps in the middle of an
/// object and goes quiet at its end.
#[derive(Debug)]
pub struct ChunkScheduler {
    layout: ChunkLayout,
    bitmap: ChunkBitmap,
    lanes: BTreeMap<LaneId, LaneState>,
    inflight: BTreeMap<(u32, LaneId), InFlight>,
    /// Stalled chunks whose lane may still deliver them; a late acknowledgement is the only
    /// measurement that can restore an estimate the stall lowered.
    overdue: BTreeMap<(u32, LaneId), InFlight>,
    pending: VecDeque<u32>,
    next_unsent: u32,
    delivered_bytes: u64,
    max_inflight_per_lane: u32,
    max_bulk_lanes: usize,
}

impl ChunkScheduler {
    pub const DEFAULT_MAX_INFLIGHT_PER_LANE: u32 = 8;
    const QUEUE_TARGET_MICROS: u64 = 150_000;
    /// A chunk is stalled once sending it takes this many times its estimate.
    const STALL_MULTIPLIER: u64 = 3;
    /// No ceiling on purpose: a megabyte on Bluetooth takes five seconds.
    const MIN_STALL_MICROS: u64 = 1_000_000;

    pub fn new(layout: ChunkLayout) -> Self {
        Self::resuming(layout, ChunkBitmap::new(layout.count()))
    }

    pub fn resuming(layout: ChunkLayout, bitmap: ChunkBitmap) -> Self {
        let delivered_bytes = (0..layout.count())
            .filter(|index| bitmap.contains(*index))
            .filter_map(|index| layout.len_at(index))
            .map(u64::from)
            .sum();
        Self {
            layout,
            bitmap,
            lanes: BTreeMap::new(),
            inflight: BTreeMap::new(),
            overdue: BTreeMap::new(),
            pending: VecDeque::new(),
            next_unsent: 0,
            delivered_bytes,
            max_inflight_per_lane: Self::DEFAULT_MAX_INFLIGHT_PER_LANE,
            max_bulk_lanes: usize::MAX,
        }
    }

    pub fn add_lane(&mut self, lane: LaneId, profile: &LaneProfile) {
        self.lanes
            .entry(lane)
            .or_insert_with(|| LaneState::new(profile));
    }

    pub fn set_max_inflight_per_lane(&mut self, limit: u32) {
        self.max_inflight_per_lane = limit.max(1);
    }

    /// Caps how many lanes take bulk work at once; the fastest ones keep it.
    pub fn set_max_bulk_lanes(&mut self, limit: usize) {
        self.max_bulk_lanes = limit.max(1);
    }

    /// Tells the scheduler how many bytes of more urgent traffic wait on a lane.
    pub fn set_ahead_bytes(&mut self, lane: LaneId, bytes: u64) {
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.ahead_bytes = bytes;
        }
    }

    pub fn observe_rtt(&mut self, lane: LaneId, micros: u32) {
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.estimator.observe_rtt(micros);
            state.suspect = false;
        }
    }

    /// Hands out the next piece of work for `lane`, or nothing if the lane should stay idle.
    pub fn next_assignment(&mut self, lane: LaneId, now_micros: u64) -> Option<Assignment> {
        if self.bitmap.is_complete() || !self.may_take_work(lane) {
            return None;
        }
        while let Some(index) = self.pending.front().copied() {
            if !self.bitmap.contains(index) && !self.inflight.contains_key(&(index, lane)) {
                break;
            }
            self.pending.pop_front();
        }
        while self.next_unsent < self.layout.count() && self.bitmap.contains(self.next_unsent) {
            self.next_unsent += 1;
        }
        let candidate = self
            .pending
            .front()
            .copied()
            .or_else(|| (self.next_unsent < self.layout.count()).then_some(self.next_unsent));
        let Some(index) = candidate else {
            return self.duplicate_tail(lane, now_micros);
        };
        let len = self.layout.len_at(index)?;
        if !self.passes_tail_guard(lane, len) {
            return None;
        }
        if self.pending.front() == Some(&index) {
            self.pending.pop_front();
        } else {
            self.next_unsent += 1;
        }
        Some(self.assign(index, lane, len, now_micros, false))
    }

    /// Records a chunk as arrived and retires any copy still in flight elsewhere. Returns whether
    /// it was new.
    pub fn on_delivered(&mut self, index: u32, lane: LaneId, now_micros: u64) -> bool {
        if let Some(flight) = self.inflight.remove(&(index, lane))
            && let Some(state) = self.lanes.get_mut(&lane)
        {
            release(state, &flight);
            state.observe_service(flight.assigned_at_micros, now_micros, flight.len);
        } else if let Some(flight) = self.overdue.remove(&(index, lane))
            && let Some(state) = self.lanes.get_mut(&lane)
        {
            state.observe_service(flight.assigned_at_micros, now_micros, flight.len);
        }
        let retired = self.retire_copies_of(index);
        if !self.bitmap.insert(index) {
            return false;
        }
        let len = u64::from(self.layout.len_at(index).unwrap_or_default());
        self.delivered_bytes = self.delivered_bytes.saturating_add(len);
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.delivered_bytes = state.delivered_bytes.saturating_add(len);
            state.delivered_chunks = state.delivered_chunks.saturating_add(1);
            if retired > 0 {
                state.duplicate_wins = state.duplicate_wins.saturating_add(1);
            }
        }
        true
    }

    /// Takes back a chunk the lane never sent, because another lane delivered it first or the
    /// lane went away. Returns whether it needs sending again.
    pub fn abandon(&mut self, index: u32, lane: LaneId) -> bool {
        self.overdue.remove(&(index, lane));
        let Some(flight) = self.inflight.remove(&(index, lane)) else {
            return false;
        };
        if let Some(state) = self.lanes.get_mut(&lane) {
            release(state, &flight);
        }
        !self.bitmap.contains(index) && self.requeue_front(index)
    }

    /// Returns chunks whose lane went quiet for too long, with the lane that held each.
    ///
    /// Each goes to the front of the queue, not the back, so the next lane to pull carries it
    /// first (XLINK, Zheng et al. 2021). The stalling lane's estimate is capped at what it
    /// provably did not beat, and the lane becomes suspect, so the chunk does not go straight
    /// back to it. The chunk stays overdue on that lane, so a late acknowledgement still corrects
    /// the estimate.
    pub fn detect_stalls(&mut self, now_micros: u64) -> Vec<(u32, LaneId)> {
        let stalled: Vec<(u32, LaneId)> = self
            .inflight
            .iter()
            .filter(|(_, flight)| now_micros >= flight.deadline_micros)
            .map(|(key, _)| *key)
            .collect();
        for (index, lane) in &stalled {
            if let Some(flight) = self.inflight.remove(&(*index, *lane)) {
                if let Some(state) = self.lanes.get_mut(lane) {
                    release(state, &flight);
                    state.stalls = state.stalls.saturating_add(1);
                    state.suspect = true;
                    let elapsed = now_micros.saturating_sub(flight.assigned_at_micros);
                    state
                        .estimator
                        .cap_delivery(flight.queued_ahead_bytes + u64::from(flight.len), elapsed);
                }
                self.overdue.insert((*index, *lane), flight);
            }
            if !self.bitmap.contains(*index) {
                self.requeue_front(*index);
            }
        }
        stalled
    }

    /// Drops a lane and returns its outstanding chunks to the queue.
    pub fn remove_lane(&mut self, lane: LaneId) -> Vec<u32> {
        self.overdue.retain(|(_, owner), _| *owner != lane);
        let orphaned = self.take_back(lane);
        self.lanes.remove(&lane);
        orphaned
    }

    /// Suspends or resumes a lane for the probe, returning chunks a suspension took back.
    pub fn set_suspended(&mut self, lane: LaneId, suspended: bool) -> Vec<u32> {
        let Some(state) = self.lanes.get_mut(&lane) else {
            return Vec::new();
        };
        state.suspended = suspended;
        if suspended {
            self.take_back(lane)
        } else {
            Vec::new()
        }
    }

    pub fn set_parked(&mut self, lane: LaneId, parked: bool) {
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.parked = parked;
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.inflight
            .values()
            .map(|flight| flight.deadline_micros)
            .min()
    }

    pub const fn is_complete(&self) -> bool {
        self.bitmap.is_complete()
    }

    pub const fn bitmap(&self) -> &ChunkBitmap {
        &self.bitmap
    }

    pub const fn layout(&self) -> &ChunkLayout {
        &self.layout
    }

    pub const fn delivered_bytes(&self) -> u64 {
        self.delivered_bytes
    }

    pub const fn remaining_bytes(&self) -> u64 {
        self.layout.total_len().saturating_sub(self.delivered_bytes)
    }

    pub fn working_lane_count(&self) -> usize {
        self.lanes
            .values()
            .filter(|state| state.is_working())
            .count()
    }

    /// The lane the probe should try losing: the slowest one still working.
    pub fn weakest_working_lane(&self) -> Option<LaneId> {
        if self.working_lane_count() < 2 {
            return None;
        }
        self.lanes
            .iter()
            .filter(|(_, state)| state.is_working())
            .min_by_key(|(lane, state)| (state.estimator.bandwidth_kbps(), **lane))
            .map(|(lane, _)| *lane)
    }

    pub fn lane_stats(&self) -> impl Iterator<Item = LaneStats> + '_ {
        let chunk_len = self.layout.chunk_len();
        let ceiling = self.max_inflight_per_lane;
        self.lanes.iter().map(move |(lane, state)| LaneStats {
            lane: *lane,
            delivered_bytes: state.delivered_bytes,
            delivered_chunks: state.delivered_chunks,
            duplicate_wins: state.duplicate_wins,
            stalls: state.stalls,
            inflight_chunks: state.inflight_chunks,
            inflight_limit: state.inflight_limit(chunk_len, ceiling),
            bandwidth_kbps: state.estimator.bandwidth_kbps(),
            rtt_micros: state.estimator.rtt_micros(),
            suspect: state.suspect,
            parked: state.parked,
        })
    }

    fn may_take_work(&self, lane: LaneId) -> bool {
        let Some(state) = self.lanes.get(&lane) else {
            return false;
        };
        state.is_working()
            && !state.suspect
            && state.inflight_chunks
                < state.inflight_limit(self.layout.chunk_len(), self.max_inflight_per_lane)
            && self.is_best_in_radio_group(lane, state)
            && self.is_among_fastest(lane)
    }

    fn is_among_fastest(&self, lane: LaneId) -> bool {
        if self.max_bulk_lanes >= self.lanes.len() {
            return true;
        }
        let mut ranked: Vec<(u32, LaneId)> = self
            .lanes
            .iter()
            .filter(|(_, state)| state.is_working() && !state.suspect)
            .map(|(id, state)| (state.estimator.bandwidth_kbps(), *id))
            .collect();
        ranked.sort_unstable_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
        ranked
            .iter()
            .take(self.max_bulk_lanes)
            .any(|(_, id)| *id == lane)
    }

    /// Two lanes on one chipset split its airtime instead of adding to it, so only the fastest
    /// lane of each group takes bulk work.
    fn is_best_in_radio_group(&self, lane: LaneId, state: &LaneState) -> bool {
        if state.radio_group == RadioGroup::Loopback {
            return true;
        }
        let key = |id: LaneId, other: &LaneState| {
            (other.estimator.bandwidth_kbps(), std::cmp::Reverse(id))
        };
        self.lanes
            .iter()
            .filter(|(_, other)| other.is_working() && other.radio_group == state.radio_group)
            .max_by_key(|(id, other)| key(**id, other))
            .is_none_or(|(best, _)| *best == lane)
    }

    /// The admission rule: a lane takes a chunk only if it would deliver it no later than the
    /// fastest lane could finish everything still unassigned, this chunk included.
    fn passes_tail_guard(&self, lane: LaneId, len: u32) -> bool {
        let Some(fastest) = self.fastest_working_lane() else {
            return false;
        };
        if fastest.lane == lane {
            return true;
        }
        let Some(candidate) = self.lanes.get(&lane).map(|state| state.load(lane)) else {
            return false;
        };
        let unsent_chunks = self.layout.count().saturating_sub(self.next_unsent);
        let backlog_chunks = u64::try_from(self.pending.len())
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(unsent_chunks))
            .max(1);
        let backlog_bytes = backlog_chunks.saturating_mul(u64::from(self.layout.chunk_len()));
        candidate.completion_micros(u64::from(len)) <= fastest.completion_micros(backlog_bytes)
    }

    fn fastest_working_lane(&self) -> Option<LaneLoad> {
        self.lanes
            .iter()
            .filter(|(_, state)| state.is_working() && !state.suspect)
            .max_by_key(|(lane, state)| {
                (state.estimator.bandwidth_kbps(), std::cmp::Reverse(**lane))
            })
            .map(|(lane, state)| state.load(*lane))
    }

    fn assign(
        &mut self,
        index: u32,
        lane: LaneId,
        len: u32,
        now_micros: u64,
        duplicate: bool,
    ) -> Assignment {
        let mut queued_ahead_bytes = 0;
        let mut deadline_micros = now_micros;
        if let Some(state) = self.lanes.get_mut(&lane) {
            queued_ahead_bytes = state.queued_bytes.saturating_add(state.ahead_bytes);
            state.queued_bytes = state.queued_bytes.saturating_add(u64::from(len));
            state.inflight_chunks += 1;
            let ahead = state.estimator.drain_micros(queued_ahead_bytes);
            let sending = state.estimator.drain_micros(u64::from(len));
            deadline_micros = deadline_micros
                .saturating_add(ahead)
                .saturating_add(u64::from(state.estimator.rtt_micros()))
                .saturating_add((sending * Self::STALL_MULTIPLIER).max(Self::MIN_STALL_MICROS));
        }
        self.inflight.insert(
            (index, lane),
            InFlight {
                assigned_at_micros: now_micros,
                deadline_micros,
                len,
                queued_ahead_bytes,
            },
        );
        Assignment {
            index,
            lane,
            len,
            duplicate,
        }
    }

    /// Sends an outstanding chunk a second time once only the tail remains, to a lane that would
    /// deliver it before the lane already holding it. The first copy to arrive wins and the
    /// other is abandoned.
    fn duplicate_tail(&mut self, lane: LaneId, now_micros: u64) -> Option<Assignment> {
        let lane_count = u32::try_from(self.working_lane_count()).unwrap_or(u32::MAX);
        if self.bitmap.remaining() > lane_count.saturating_mul(2) {
            return None;
        }
        let me = self.lanes.get(&lane)?.load(lane);
        let mut outstanding: Vec<(u64, u32, LaneId)> = self
            .inflight
            .iter()
            .filter(|((index, holder), _)| {
                *holder != lane && !self.inflight.contains_key(&(*index, lane))
            })
            .map(|((index, holder), flight)| (flight.assigned_at_micros, *index, *holder))
            .collect();
        outstanding.sort_unstable();
        let (index, len) = outstanding.into_iter().find_map(|(_, index, holder)| {
            let len = self.layout.len_at(index)?;
            let holder_finish = self.lanes.get(&holder)?.load(holder).completion_micros(0);
            (me.completion_micros(u64::from(len)) < holder_finish).then_some((index, len))
        })?;
        Some(self.assign(index, lane, len, now_micros, true))
    }

    fn requeue_front(&mut self, index: u32) -> bool {
        if self.pending.contains(&index) {
            return false;
        }
        self.pending.push_front(index);
        true
    }

    fn retire_copies_of(&mut self, index: u32) -> usize {
        let copies: Vec<(u32, LaneId)> = self
            .inflight
            .range((index, LaneId::new(0))..=(index, LaneId::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in &copies {
            if let Some(flight) = self.inflight.remove(key)
                && let Some(state) = self.lanes.get_mut(&key.1)
            {
                release(state, &flight);
            }
        }
        copies.len()
    }

    fn take_back(&mut self, lane: LaneId) -> Vec<u32> {
        let held: Vec<u32> = self
            .inflight
            .keys()
            .filter(|(_, owner)| *owner == lane)
            .map(|(index, _)| *index)
            .collect();
        for index in &held {
            if let Some(flight) = self.inflight.remove(&(*index, lane))
                && let Some(state) = self.lanes.get_mut(&lane)
            {
                release(state, &flight);
            }
            if !self.bitmap.contains(*index) {
                self.requeue_front(*index);
            }
        }
        held
    }
}

fn release(state: &mut LaneState, flight: &InFlight) {
    state.queued_bytes = state.queued_bytes.saturating_sub(u64::from(flight.len));
    state.inflight_chunks = state.inflight_chunks.saturating_sub(1);
}
