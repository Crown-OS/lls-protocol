use std::collections::VecDeque;
use std::sync::Arc;

use crate::crypto::{LaneOpener, LaneSealer};
use crate::lane::{LaneEstimator, Outbox};
use crate::medium::{LaneProfile, Medium};
use crate::object::{AttemptId, ObjectId};
use crate::route::{LaneView, TrafficClass};
use crate::util::rate::bytes_in;
use crate::wire::{FrameHeader, LaneId, SliceHeader, TAG_LEN};

/// Smallest slice: below this, per-frame overhead and AEAD set-up start to matter.
const MIN_SLICE_LEN: usize = 2 * 1024;
const MAX_SLICE_LEN: usize = 64 * 1024;

/// A chunk part way through being sliced onto a lane.
#[derive(Debug)]
pub(super) struct SliceCursor {
    pub(super) object: ObjectId,
    pub(super) chunk: u32,
    pub(super) attempt: AttemptId,
    pub(super) offset: usize,
    pub(super) digest: [u8; 32],
    pub(super) data: Arc<[u8]>,
}

/// A chunk the scheduler gave this lane, not started yet.
#[derive(Debug, Clone, Copy)]
pub(super) struct QueuedAttempt {
    pub(super) object: ObjectId,
    pub(super) chunk: u32,
    pub(super) attempt: AttemptId,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingPing {
    pub(super) nonce: u64,
    pub(super) sent_at_micros: u64,
}

/// What one lane has carried, for a report or a diagnostics view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneReport {
    pub lane: LaneId,
    pub medium: Medium,
    pub rtt_micros: u32,
    pub bandwidth_kbps: u32,
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub frames_received: u64,
    pub bytes_received: u64,
    pub dropped_frames: u64,
    pub suspect: bool,
}

/// Everything the session keeps about one attached lane.
#[derive(Debug)]
pub(super) struct LaneSlot {
    pub(super) profile: LaneProfile,
    pub(super) sealer: LaneSealer,
    pub(super) opener: LaneOpener,
    pub(super) hello_sent: bool,
    pub(super) authenticated: bool,
    pub(super) closing: bool,
    pub(super) outbox: Outbox,
    pub(super) estimator: LaneEstimator,
    pub(super) ping: Option<PendingPing>,
    pub(super) next_ping_micros: u64,
    pub(super) bulk_deadline: Option<u64>,
    pub(super) bulk_limit_kbps: Option<u32>,
    pub(super) suspect: bool,
    /// Chunks the scheduler gave this lane that have not started yet.
    pub(super) assigned: VecDeque<QueuedAttempt>,
    pub(super) sending: Option<SliceCursor>,
    pub(super) wake_requested: bool,
    pub(super) frames_sent: u64,
    pub(super) bytes_sent: u64,
    pub(super) frames_received: u64,
    pub(super) bytes_received: u64,
}

impl LaneSlot {
    pub(super) fn new(
        profile: LaneProfile,
        sealer: LaneSealer,
        opener: LaneOpener,
        now_micros: u64,
    ) -> Self {
        Self {
            profile,
            sealer,
            opener,
            hello_sent: false,
            authenticated: false,
            closing: false,
            outbox: Outbox::default(),
            estimator: LaneEstimator::from_profile(&profile),
            ping: None,
            next_ping_micros: now_micros,
            bulk_deadline: None,
            bulk_limit_kbps: None,
            suspect: false,
            assigned: VecDeque::new(),
            sending: None,
            wake_requested: false,
            frames_sent: 0,
            bytes_sent: 0,
            frames_received: 0,
            bytes_received: 0,
        }
    }

    /// The slice length for this lane: what it sends in the slice target time, kept between the
    /// overhead floor and what one frame can hold.
    pub(super) fn slice_len(&self, target_micros: u64) -> usize {
        let frame_room = self.profile.max_frame_len.saturating_sub(
            FrameHeader::LEN + TAG_LEN + SliceHeader::FIXED_LEN + SliceHeader::DIGEST_LEN,
        );
        let by_rate = usize::try_from(bytes_in(
            self.bulk_limit_kbps
                .unwrap_or(u32::MAX)
                .min(self.estimator.bandwidth_kbps()),
            target_micros,
        ))
        .unwrap_or(MAX_SLICE_LEN);
        (by_rate / 1024 * 1024)
            .clamp(MIN_SLICE_LEN, MAX_SLICE_LEN)
            .min(frame_room)
            .max(1)
    }

    pub(super) fn view(&self, lane: LaneId, class: TrafficClass, target_micros: u64) -> LaneView {
        let slice_in_progress = if self.sending.is_some() {
            self.slice_len(target_micros)
        } else {
            0
        };
        LaneView {
            lane,
            profile: self.profile,
            rtt_micros: self.estimator.rtt_micros(),
            bandwidth_kbps: self.estimator.bandwidth_kbps(),
            backlog_bytes: (self.outbox.bytes_ahead_of(class) + slice_in_progress) as u64,
            suspect: self.suspect,
        }
    }

    pub(super) const fn count_sent(&mut self, frame_len: usize) {
        self.frames_sent = self.frames_sent.saturating_add(1);
        self.bytes_sent = self.bytes_sent.saturating_add(frame_len as u64);
    }

    pub(super) const fn report(&self, lane: LaneId) -> LaneReport {
        LaneReport {
            lane,
            medium: self.profile.medium,
            rtt_micros: self.estimator.rtt_micros(),
            bandwidth_kbps: self.estimator.bandwidth_kbps(),
            frames_sent: self.frames_sent,
            bytes_sent: self.bytes_sent,
            frames_received: self.frames_received,
            bytes_received: self.bytes_received,
            dropped_frames: self.outbox.dropped(),
            suspect: self.suspect,
        }
    }
}
