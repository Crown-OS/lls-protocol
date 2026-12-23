use std::collections::{BTreeMap, VecDeque};

use crate::lane::LaneEstimator;
use crate::medium::{LaneProfile, RadioGroup};
use crate::object::{AttemptId, ChunkBitmap, ChunkLayout};
use crate::schedule::LaneLoad;
use crate::schedule::delivery_counter::{DeliveryCounter, DeliveryMark};
use crate::schedule::lane_state::LaneState;
use crate::wire::LaneId;

/// One chunk handed to one lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Assignment {
    pub index: u32,
    pub lane: LaneId,
    pub attempt: AttemptId,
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

/// A lane's delivery estimate, shared between the objects that use the lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneEstimate {
    pub estimator: LaneEstimator,
    pub delivery: DeliveryCounter,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    attempt: AttemptId,
    assigned_at_micros: u64,
    /// When the lane's writer sealed the first slice. Before that, the chunk waits in this end's
    /// queue and the lane has not touched it.
    started_at_micros: Option<u64>,
    mark: Option<DeliveryMark>,
    deadline_micros: u64,
    len: u32,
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
///
/// Memory stays bounded: at most `window_chunks` distinct chunks are out at once, which is the
/// receive credit the receiver gave, and each lane holds at most its in-flight limit, counted
/// over every object on the lane.
#[derive(Debug)]
pub struct ChunkScheduler {
    layout: ChunkLayout,
    bitmap: ChunkBitmap,
    lanes: BTreeMap<LaneId, LaneState>,
    inflight: BTreeMap<(u32, LaneId), InFlight>,
    /// Started copies whose lane missed the deadline. The writer may still finish them, and a
    /// late acknowledgement is the only measurement that can restore an estimate the stall
    /// lowered.
    overdue: BTreeMap<(u32, LaneId), InFlight>,
    pending: VecDeque<u32>,
    next_unsent: u32,
    next_attempt: AttemptId,
    /// Chunks taken from `next_unsent` that have not arrived yet.
    outstanding_chunks: u32,
    /// Chunks that arrived and wait for the receiver's storage, as the receiver last said.
    unstored_chunks: u32,
    window_chunks: u32,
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
            next_attempt: AttemptId::new(1),
            outstanding_chunks: 0,
            unstored_chunks: 0,
            window_chunks: u32::MAX,
            delivered_bytes,
            max_inflight_per_lane: Self::DEFAULT_MAX_INFLIGHT_PER_LANE,
            max_bulk_lanes: usize::MAX,
        }
    }

    /// Adds a lane. Returns `false` if the lane was already known.
    pub fn add_lane(&mut self, lane: LaneId, profile: &LaneProfile) -> bool {
        if self.lanes.contains_key(&lane) {
            return false;
        }
        self.lanes.insert(lane, LaneState::new(profile));
        true
    }

    pub fn lanes(&self) -> impl Iterator<Item = LaneId> + '_ {
        self.lanes.keys().copied()
    }

    pub fn set_max_inflight_per_lane(&mut self, limit: u32) {
        self.max_inflight_per_lane = limit.max(1);
    }

    /// Caps how many lanes take bulk work at once; the fastest ones keep it.
    pub fn set_max_bulk_lanes(&mut self, limit: usize) {
        self.max_bulk_lanes = limit.max(1);
    }

    /// The receive credit: how many distinct chunks may be on the way or waiting for the
    /// receiver's storage at once.
    pub fn set_window(&mut self, chunks: u32) {
        self.window_chunks = chunks.max(1);
    }

    /// How many arrived chunks the receiver says still wait for storage.
    pub const fn set_unstored(&mut self, chunks: u32) {
        self.unstored_chunks = chunks;
    }

    /// Tells the scheduler what else waits on a lane: `ahead_bytes` of more urgent traffic, and
    /// `other_bulk_bytes` of other objects.
    pub fn set_lane_load(&mut self, lane: LaneId, ahead_bytes: u64, other_bulk_bytes: u64) {
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.ahead_bytes = ahead_bytes;
            state.other_bulk_bytes = other_bulk_bytes;
        }
    }

    /// Bytes of this object on `lane` that are not yet acknowledged.
    pub fn lane_bulk_bytes(&self, lane: LaneId) -> u64 {
        self.lanes.get(&lane).map_or(0, |state| state.queued_bytes)
    }

    /// Takes the session's view of a lane: whether it answers pings. A lane that stops taking
    /// work gives back the chunks it has not started.
    pub fn set_available(&mut self, lane: LaneId, available: bool) -> Vec<u32> {
        let Some(state) = self.lanes.get_mut(&lane) else {
            return Vec::new();
        };
        let was = state.available;
        state.available = available;
        if was && !available {
            self.take_back_unstarted(lane)
        } else {
            Vec::new()
        }
    }

    pub fn lane_estimate(&self, lane: LaneId) -> Option<LaneEstimate> {
        self.lanes.get(&lane).map(|state| LaneEstimate {
            estimator: state.estimator,
            delivery: state.delivery,
        })
    }

    /// Takes an estimate another object measured on the same lane: the lane is one link,
    /// whichever object's chunk crosses it.
    pub fn adopt_estimate(&mut self, lane: LaneId, estimate: LaneEstimate) {
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.estimator = estimate.estimator;
            state.delivery.merge(&estimate.delivery);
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
        let bitmap = &self.bitmap;
        self.pending.retain(|index| !bitmap.contains(*index));
        let retry = self.pending.iter().position(|index| {
            let key = (*index, lane);
            !self.inflight.contains_key(&key) && !self.overdue.contains_key(&key)
        });
        while self.next_unsent < self.layout.count() && self.bitmap.contains(self.next_unsent) {
            self.next_unsent += 1;
        }
        let fresh = self.next_unsent < self.layout.count();
        let candidate = match retry.and_then(|position| self.pending.get(position)) {
            Some(index) => *index,
            None if fresh
                && self.outstanding_chunks.saturating_add(self.unstored_chunks)
                    < self.window_chunks =>
            {
                self.next_unsent
            }
            None if fresh => return None,
            None => return self.duplicate_tail(lane, now_micros),
        };
        let len = self.layout.len_at(candidate)?;
        if !self.passes_tail_guard(lane, len) {
            return None;
        }
        if let Some(position) = retry {
            self.pending.remove(position);
        } else {
            self.next_unsent += 1;
            self.outstanding_chunks += 1;
        }
        Some(self.assign(candidate, lane, len, now_micros, false))
    }

    /// Records that the lane's writer sealed the first slice of an attempt. The stall deadline
    /// now counts from the wire, not from when the chunk was queued.
    pub fn attempt_started(
        &mut self,
        index: u32,
        lane: LaneId,
        attempt: AttemptId,
        now_micros: u64,
    ) {
        let busy_here = self.inflight.iter().any(|((other, owner), flight)| {
            *owner == lane && *other != index && flight.started_at_micros.is_some()
        });
        let Some(flight) = self
            .inflight
            .get_mut(&(index, lane))
            .filter(|flight| flight.attempt == attempt)
        else {
            return;
        };
        flight.started_at_micros = Some(now_micros);
        if let Some(state) = self.lanes.get(&lane) {
            let busy = busy_here || state.other_bulk_bytes > 0;
            flight.mark = Some(state.delivery.mark(busy, now_micros));
            let sending = state.estimator.drain_micros(u64::from(flight.len));
            flight.deadline_micros = now_micros
                .saturating_add(u64::from(state.estimator.rtt_micros()))
                .saturating_add(
                    sending
                        .saturating_mul(Self::STALL_MULTIPLIER)
                        .max(Self::MIN_STALL_MICROS),
                );
        }
    }

    /// Whether the lane should still send this attempt.
    pub fn is_live(&self, index: u32, lane: LaneId, attempt: AttemptId) -> bool {
        let matches = |flight: &InFlight| flight.attempt == attempt;
        self.inflight.get(&(index, lane)).is_some_and(matches)
            || self.overdue.get(&(index, lane)).is_some_and(matches)
    }

    /// Records a chunk as arrived and retires every other copy. Returns whether it was new.
    ///
    /// Only the attempt that was stored is timed. `None` is an acknowledgement sent again for a
    /// chunk the receiver already held: it proves delivery but measures nothing.
    pub fn on_delivered(
        &mut self,
        index: u32,
        lane: LaneId,
        attempt: Option<AttemptId>,
        now_micros: u64,
    ) -> bool {
        if let Some(attempt) = attempt {
            self.time_attempt(index, lane, attempt, now_micros);
        }
        let raced = self.retire_copies_of(index, lane);
        if !self.bitmap.insert(index) {
            return false;
        }
        if index < self.next_unsent {
            self.outstanding_chunks = self.outstanding_chunks.saturating_sub(1);
        }
        let len = u64::from(self.layout.len_at(index).unwrap_or_default());
        self.delivered_bytes = self.delivered_bytes.saturating_add(len);
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.delivered_bytes = state.delivered_bytes.saturating_add(len);
            state.delivered_chunks = state.delivered_chunks.saturating_add(1);
            if raced > 0 {
                state.duplicate_wins = state.duplicate_wins.saturating_add(1);
            }
        }
        true
    }

    /// Returns chunks that waited too long, with the lane that held each.
    ///
    /// Each goes to the front of the queue, not the back, so the next lane to pull carries it
    /// first (XLINK, Zheng et al. 2021). A copy the lane started and did not deliver in time is
    /// a stall: the lane's estimate is capped at what it provably did not beat, and the lane
    /// becomes suspect, so the chunk does not go straight back to it. The copy stays overdue:
    /// the writer may finish it, and a late acknowledgement still corrects the estimate. A copy
    /// that never started waited for its load or its turn on this end, which says nothing about
    /// the lane, so it is only taken back.
    pub fn detect_stalls(&mut self, now_micros: u64) -> Vec<(u32, LaneId)> {
        let late: Vec<(u32, LaneId)> = self
            .inflight
            .iter()
            .filter(|(_, flight)| now_micros >= flight.deadline_micros)
            .map(|(key, _)| *key)
            .collect();
        for key in &late {
            let Some(flight) = self.inflight.remove(key) else {
                continue;
            };
            if let Some(state) = self.lanes.get_mut(&key.1) {
                release(state, &flight);
                if let Some(started) = flight.started_at_micros {
                    state.stalls = state.stalls.saturating_add(1);
                    state.suspect = true;
                    state
                        .estimator
                        .cap_delivery(u64::from(flight.len), now_micros.saturating_sub(started));
                    self.overdue.insert(*key, flight);
                }
            }
            self.requeue_front(key.0);
        }
        late
    }

    /// Drops a lane and returns every chunk it held to the queue, started or not.
    pub fn remove_lane(&mut self, lane: LaneId) -> Vec<u32> {
        self.overdue.retain(|(_, owner), _| *owner != lane);
        let held: Vec<u32> = self.attempts_on(lane, |_| true);
        for index in &held {
            self.retire(*index, lane);
        }
        self.lanes.remove(&lane);
        held
    }

    /// Suspends or resumes a lane for the probe, returning chunks a suspension took back. A
    /// chunk the lane already started stays with it.
    pub fn set_suspended(&mut self, lane: LaneId, suspended: bool) -> Vec<u32> {
        let Some(state) = self.lanes.get_mut(&lane) else {
            return Vec::new();
        };
        state.suspended = suspended;
        if suspended {
            self.take_back_unstarted(lane)
        } else {
            Vec::new()
        }
    }

    pub fn set_parked(&mut self, lane: LaneId, parked: bool) {
        if let Some(state) = self.lanes.get_mut(&lane) {
            state.parked = parked;
        }
    }

    /// Puts back to work the lanes the probe stopped, when no other lane can work. The probe
    /// compares lanes; with one lane left, a stopped lane only stops the object. Returns whether
    /// a lane came back.
    pub fn lift_probe_holds(&mut self) -> bool {
        if self.working_lane_count() > 0 {
            return false;
        }
        let mut lifted = false;
        for state in self.lanes.values_mut() {
            if state.available && !state.suspect && (state.suspended || state.parked) {
                state.suspended = false;
                state.parked = false;
                lifted = true;
            }
        }
        lifted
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
            .filter(|state| state.takes_work())
            .count()
    }

    /// The lane the probe should try losing: the slowest one still working.
    pub fn weakest_working_lane(&self) -> Option<LaneId> {
        if self.working_lane_count() < 2 {
            return None;
        }
        self.lanes
            .iter()
            .filter(|(_, state)| state.takes_work())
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
            inflight_limit: state.inflight_limit(chunk_len, Self::QUEUE_TARGET_MICROS, ceiling),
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
        state.takes_work()
            && state.has_room(
                self.layout.chunk_len(),
                Self::QUEUE_TARGET_MICROS,
                self.max_inflight_per_lane,
            )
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
            .filter(|(_, state)| state.takes_work())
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
            .filter(|(_, other)| other.takes_work() && other.radio_group == state.radio_group)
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
            .filter(|(_, state)| state.takes_work())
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
        let attempt = self.next_attempt;
        self.next_attempt = attempt.next();
        let mut deadline_micros = now_micros;
        if let Some(state) = self.lanes.get_mut(&lane) {
            let queued_ahead_bytes = state
                .queued_bytes
                .saturating_add(state.ahead_bytes)
                .saturating_add(state.other_bulk_bytes);
            state.queued_bytes = state.queued_bytes.saturating_add(u64::from(len));
            state.inflight_chunks += 1;
            let ahead = state.estimator.drain_micros(queued_ahead_bytes);
            let sending = state.estimator.drain_micros(u64::from(len));
            deadline_micros = deadline_micros
                .saturating_add(ahead)
                .saturating_add(u64::from(state.estimator.rtt_micros()))
                .saturating_add(
                    sending
                        .saturating_mul(Self::STALL_MULTIPLIER)
                        .max(Self::MIN_STALL_MICROS),
                );
        }
        self.inflight.insert(
            (index, lane),
            InFlight {
                attempt,
                assigned_at_micros: now_micros,
                started_at_micros: None,
                mark: None,
                deadline_micros,
                len,
            },
        );
        Assignment {
            index,
            lane,
            attempt,
            len,
            duplicate,
        }
    }

    /// Sends an outstanding chunk a second time once only the tail remains, to a lane that would
    /// deliver it before the lane already holding it. The first copy to arrive wins and the
    /// other is retired.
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
                *holder != lane
                    && !self.inflight.contains_key(&(*index, lane))
                    && !self.overdue.contains_key(&(*index, lane))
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

    /// Counts a copy that arrived on `lane`, and takes a delivery-rate sample if it is the
    /// attempt the lane is still timing.
    fn time_attempt(&mut self, index: u32, lane: LaneId, attempt: AttemptId, now_micros: u64) {
        let key = (index, lane);
        let matches = |flight: &InFlight| flight.attempt == attempt;
        let flight = if self.inflight.get(&key).is_some_and(matches) {
            self.inflight.remove(&key).inspect(|flight| {
                if let Some(state) = self.lanes.get_mut(&lane) {
                    release(state, flight);
                }
            })
        } else if self.overdue.get(&key).is_some_and(matches) {
            self.overdue.remove(&key)
        } else {
            None
        };
        let len = self.layout.len_at(index).unwrap_or_default();
        let Some(state) = self.lanes.get_mut(&lane) else {
            return;
        };
        let mark = flight.and_then(|flight| flight.mark);
        if let Some((bytes, micros)) = state.delivery.on_delivered(len, mark, now_micros) {
            state.estimator.observe_delivery(bytes, micros);
        }
        state.suspect = false;
    }

    fn requeue_front(&mut self, index: u32) {
        if !self.bitmap.contains(index) && !self.pending.contains(&index) {
            self.pending.push_front(index);
        }
    }

    /// Removes every copy of a chunk, overdue ones included, and returns how many were on
    /// other lanes than the one that delivered it.
    fn retire_copies_of(&mut self, index: u32, delivering: LaneId) -> usize {
        let range = (index, LaneId::new(0))..=(index, LaneId::MAX);
        let copies: Vec<(u32, LaneId)> = self
            .inflight
            .range(range.clone())
            .chain(self.overdue.range(range))
            .map(|(key, _)| *key)
            .collect();
        for key in &copies {
            self.overdue.remove(key);
            if let Some(flight) = self.inflight.remove(key)
                && let Some(state) = self.lanes.get_mut(&key.1)
            {
                release(state, &flight);
            }
        }
        copies
            .iter()
            .filter(|(_, lane)| *lane != delivering)
            .count()
    }

    fn take_back_unstarted(&mut self, lane: LaneId) -> Vec<u32> {
        let held = self.attempts_on(lane, |flight| flight.started_at_micros.is_none());
        for index in &held {
            self.retire(*index, lane);
        }
        held
    }

    fn attempts_on(&self, lane: LaneId, keep: impl Fn(&InFlight) -> bool) -> Vec<u32> {
        self.inflight
            .iter()
            .filter(|((_, owner), flight)| *owner == lane && keep(flight))
            .map(|((index, _), _)| *index)
            .collect()
    }

    fn retire(&mut self, index: u32, lane: LaneId) {
        if let Some(flight) = self.inflight.remove(&(index, lane))
            && let Some(state) = self.lanes.get_mut(&lane)
        {
            release(state, &flight);
        }
        self.requeue_front(index);
    }
}

fn release(state: &mut LaneState, flight: &InFlight) {
    state.queued_bytes = state.queued_bytes.saturating_sub(u64::from(flight.len));
    state.inflight_chunks = state.inflight_chunks.saturating_sub(1);
}
