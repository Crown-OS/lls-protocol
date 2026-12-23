use core::time::Duration;

use super::PathId;
use crate::congestion::NetworkUsage;
use crate::link::LinkKind;
use crate::units::{Bitrate, LossRate};

/// What one path of a session carries and can carry, for a runtime that shares a radio between
/// this session's media and bulk transfers.
///
/// A runtime adds `sent_bitrate` of every path on one radio to learn what llts media uses there,
/// gives bulk work the rest, and backs bulk off when `usage` reads overuse or `queue_delay`
/// grows. [`super::PeerSession::set_path_rate_ceiling`] caps a path when media must leave room.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathMetrics {
    pub path: PathId,
    /// Session packets, probes for the peer clock and new streams use the active path.
    pub active: bool,
    pub link: LinkKind,
    /// The rate the delay-based controller allows on this path.
    pub target_bitrate: Bitrate,
    /// The pacer rate, above the target by design.
    pub pacing_rate: Bitrate,
    /// What the pacer released recently. `None` when nothing left this path for a while.
    pub sent_bitrate: Option<Bitrate>,
    /// Bytes waiting in this path's pacer.
    pub queued_bytes: usize,
    /// How long those bytes take to leave at the pacing rate.
    pub queue_delay: Duration,
    /// Minimum-filtered round trip of this path alone. Zero before the first sample.
    pub round_trip: Duration,
    /// Loss of this path's paced packets. A single-path session reports the peer's figure.
    pub loss_rate: LossRate,
    pub usage: NetworkUsage,
    /// The controller's estimate of the queue on the path, in milliseconds.
    pub queue_estimate_millis: f64,
}
