use alloc::boxed::Box;
use alloc::vec;
use core::time::Duration;

use llts_wire::SequenceNumber;

use super::{PathId, PathMetrics, PeerConfig, SentHistory, SentPacket};
use crate::clock::{Instant, RoundTripFilter};
use crate::congestion::{CongestionController, DeliveredRate};
use crate::link::{LinkKind, LinkQuality};
use crate::receive::GapTracker;
use crate::send::LanePacer;
use crate::units::{Bitrate, LossRate};

/// Everything the sender keeps for one path: its own controller, pacer, round trip and loss.
///
/// Paths never share a delay signal. A queue on Bluetooth must not slow USB, and a switch of the
/// active path must not throw away what a path that was already in use has learned.
#[derive(Debug)]
pub(super) struct PathLink {
    pub(super) id: PathId,
    pub(super) congestion: CongestionController,
    pub(super) round_trip: RoundTripFilter,
    pub(super) quality: LinkQuality,
    pub(super) pacer: LanePacer,
    pub(super) last_inbound: Instant,
    /// Departures of this path's paced packets, by transport sequence, until reported.
    sent: SentHistory,
    /// Each recorded packet's number in this path's own sequence, indexed like `sent`.
    path_sequences: Box<[SequenceNumber]>,
    losses: GapTracker,
    /// A feedback report went missing, so the next gap in this path's sequence is not loss.
    report_lost: bool,
    next_path_sequence: SequenceNumber,
    send_rate: DeliveredRate,
    last_release: Option<Instant>,
    ceiling: Option<Bitrate>,
}

impl PathLink {
    const PACER_CAPACITY_BYTES: usize = 1 << 22;

    /// A path that released nothing for this long reports no send rate.
    const SEND_RATE_IDLE: Duration = Duration::from_millis(200);

    pub(super) fn new(id: PathId, config: &PeerConfig, link: LinkKind, now: Instant) -> Self {
        let congestion = fresh_controller(config);
        Self {
            id,
            pacer: LanePacer::new(congestion.pacing_rate(), Self::PACER_CAPACITY_BYTES),
            congestion,
            round_trip: RoundTripFilter::new(),
            quality: LinkQuality::pristine(link),
            last_inbound: now,
            sent: SentHistory::new(),
            path_sequences: vec![SequenceNumber::ZERO; SentHistory::CAPACITY].into_boxed_slice(),
            losses: GapTracker::new(),
            report_lost: false,
            next_path_sequence: SequenceNumber::ZERO,
            send_rate: DeliveredRate::new(),
            last_release: None,
            ceiling: None,
        }
    }

    /// The single path moved: forget its capacity, round trip and departures, keep its queued
    /// datagrams and the ceiling the runtime set for the radio.
    pub(super) fn migrate(&mut self, id: PathId, config: &PeerConfig) {
        self.id = id;
        self.congestion = fresh_controller(config);
        self.round_trip = RoundTripFilter::new();
        self.quality.round_trip = Duration::ZERO;
        self.sent.clear();
        self.losses = GapTracker::new();
        if self.ceiling.is_some() {
            self.set_ceiling(self.ceiling, config);
        } else {
            self.pacer.set_rate(self.congestion.pacing_rate());
        }
    }

    /// Remembers a paced packet as it leaves, numbered in this path's own sequence, which the
    /// loss estimate runs on.
    pub(super) fn record_departure(&mut self, packet: SentPacket, now: Instant) {
        let path_sequence = self.next_path_sequence;
        self.next_path_sequence = path_sequence.next();
        if let Some(slot) = self
            .path_sequences
            .get_mut(slot_of(packet.transport_sequence))
        {
            *slot = path_sequence;
        }
        self.sent.record(packet);
        let since_previous = self.last_release.map_or_else(
            || self.pacer.rate().transmission_time(packet.byte_len),
            |last| now.saturating_elapsed_since(last),
        );
        self.send_rate.record(packet.byte_len, since_previous);
        self.last_release = Some(now);
    }

    /// Takes back the departure of a packet the peer reported, with its path sequence.
    pub(super) fn take_departure(
        &mut self,
        transport_sequence: SequenceNumber,
    ) -> Option<(SentPacket, SequenceNumber)> {
        let packet = self.sent.take(transport_sequence)?;
        let path_sequence = self
            .path_sequences
            .get(slot_of(transport_sequence))
            .copied()
            .unwrap_or(SequenceNumber::ZERO);
        Some((packet, path_sequence))
    }

    pub(super) fn note_delivered(&mut self, path_sequence: SequenceNumber) {
        if core::mem::take(&mut self.report_lost) {
            self.losses.skip_to(path_sequence);
        } else {
            self.losses.record(path_sequence, false);
        }
    }

    /// A feedback report did not arrive: what it covered is unknown, not lost.
    pub(super) const fn note_report_lost(&mut self) {
        self.report_lost = true;
    }

    /// Applies a feedback report: this path's own loss when `path_loss` is set, then the round
    /// trip and the pacer rate that follow from the controller.
    pub(super) fn settle_after_feedback(&mut self, peer_loss: Option<LossRate>) {
        self.quality.loss_rate = peer_loss.unwrap_or_else(|| self.losses.loss_rate());
        self.quality.round_trip = self.round_trip.best();
        self.pacer.set_rate(self.congestion.pacing_rate());
    }

    pub(super) fn observe_round_trip(&mut self, sample: Duration) {
        self.round_trip.observe(sample);
        self.quality.round_trip = self.round_trip.best();
    }

    /// Caps what media may use on this path, or lifts the cap with `None`.
    pub(super) fn set_ceiling(&mut self, ceiling: Option<Bitrate>, config: &PeerConfig) {
        self.ceiling = ceiling;
        let ceiling = ceiling.map_or(config.max_bitrate, |cap| {
            cap.min(config.max_bitrate).max(config.min_bitrate)
        });
        self.congestion.cap(config.min_bitrate, ceiling);
        self.pacer.set_rate(self.congestion.pacing_rate());
    }

    pub(super) fn metrics(&self, active: bool, now: Instant) -> PathMetrics {
        let sending = self
            .last_release
            .is_some_and(|last| now.saturating_elapsed_since(last) < Self::SEND_RATE_IDLE);
        PathMetrics {
            path: self.id,
            active,
            link: self.quality.kind,
            target_bitrate: self.congestion.target_bitrate(),
            pacing_rate: self.congestion.pacing_rate(),
            sent_bitrate: sending.then(|| self.send_rate.rate(self.congestion.pacing_rate())),
            queued_bytes: self.pacer.queued_bytes(),
            queue_delay: self.pacer.backlog_time(),
            round_trip: self.quality.round_trip,
            loss_rate: self.quality.loss_rate,
            usage: self.congestion.usage(),
            queue_estimate_millis: self.congestion.queue_estimate_millis(),
        }
    }
}

fn slot_of(transport_sequence: SequenceNumber) -> usize {
    usize::from(transport_sequence.get()) % SentHistory::CAPACITY
}

const fn fresh_controller(config: &PeerConfig) -> CongestionController {
    CongestionController::new(
        config.initial_bitrate,
        config.min_bitrate,
        config.max_bitrate,
    )
}
