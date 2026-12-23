//! Several paths at once: which path each stream uses, handoff between paths, and the figures a
//! runtime needs to share a radio between media and bulk transfers.

use alloc::vec::Vec;
use core::time::Duration;

use llts_wire::packet::PacketFlags;

use super::{PeerSession, assigned_path};
use crate::CoreError;
use crate::clock::Instant;
use crate::link::LinkKind;
use crate::send::PacerLane;
use crate::session::path_link::PathLink;
use crate::session::{Action, PathId, PathMetrics};
use crate::stream::StreamKey;
use crate::units::Bitrate;

impl PeerSession {
    /// A secondary path that hears nothing for this long is dropped, and an active path that
    /// hears nothing while another path still does hands over to it. Every path is probed at
    /// least once a second, so this is three missed probes.
    pub const PATH_SILENCE: Duration = Duration::from_secs(3);

    /// A path that validates while the active path has been quiet this long takes over at once,
    /// as after a roam, instead of waiting for [`PeerSession::PATH_SILENCE`].
    pub const HANDOVER_SILENCE: Duration = Duration::from_millis(1_500);

    /// The longest a moved stream waits for its datagrams on the old path to arrive.
    pub const MAX_HANDOFF_HOLD: Duration = Duration::from_millis(250);

    /// Slack for a round trip estimate that is a little low.
    const HANDOFF_GUARD: Duration = Duration::from_millis(1);

    /// How many paths may carry traffic at once. One, the default, keeps the single-path
    /// behaviour: a validated new path replaces the old one and restarts congestion control.
    ///
    /// Above one, a path the peer answers on joins the session with its own controller, pacer,
    /// round trip and loss. Both ends must raise the limit: an end left at one migrates to every
    /// path it hears from, and the probes on each secondary path make it flip back and forth.
    /// Paths that no longer fit hand their queued datagrams to the active path.
    pub fn set_max_paths(&mut self, max_paths: usize) {
        self.path.set_max_paths(max_paths);
        let any_dropped = self
            .secondaries
            .iter()
            .any(|link| !self.path.is_validated(link.id));
        if any_dropped {
            let manager = &self.path;
            let primary = &mut self.primary;
            self.secondaries.retain_mut(|link| {
                let keep = manager.is_validated(link.id);
                if !keep {
                    link.pacer.transfer_to(&mut primary.pacer);
                }
                keep
            });
            self.path_set_version = self.path_set_version.wrapping_add(1);
        }
        self.emit_rate_actions();
    }

    pub const fn max_paths(&self) -> usize {
        self.path.max_paths()
    }

    /// Grows each time a path joins, leaves or becomes active. A runtime compares it with the
    /// value it saw last to know when to read [`PeerSession::paths`] again.
    pub const fn path_set_version(&self) -> u32 {
        self.path_set_version
    }

    /// Whether `path` answered its challenge and can take streams.
    pub fn is_path_validated(&self, path: PathId) -> bool {
        self.link_by_id(path).is_some()
    }

    /// The path a stream sends on, or `None` when the stream is not open.
    pub fn stream_path(&self, key: StreamKey) -> Option<PathId> {
        self.streams.get(key).map(|_| self.link_for(key).id)
    }

    /// Moves a stream's paced output to another validated path, from now on.
    ///
    /// Datagrams already queued on the old path still leave there. The stream's lane on the new
    /// path waits until those have had time to arrive, so the peer sees the stream in order and
    /// does not ask for retransmissions of datagrams that are only late. Every stream of the same
    /// class on the new path waits with it, for at most [`PeerSession::MAX_HANDOFF_HOLD`]. The
    /// control lane never waits.
    ///
    /// The assignment sticks to `path`. While the path is gone after a silence the stream uses
    /// the active path, and it returns, with the same wait, when the path validates again.
    /// [`PeerSession::close_path`] ends the assignment.
    pub fn assign_stream(
        &mut self,
        key: StreamKey,
        path: PathId,
        now: Instant,
    ) -> Result<(), CoreError> {
        if self.streams.get(key).is_none() {
            return Err(CoreError::UnknownStream {
                stream: key.with_tag(self.config.local_tag).get(),
            });
        }
        if self.link_by_id(path).is_none() {
            return Err(CoreError::UnknownPath { path: path.0 });
        }
        let from = self.link_for(key).id;
        if from != path {
            self.hold_for_handoff(from, path, PacerLane::for_class(key.class), now);
        }
        self.assignments.retain(|(assigned, _)| *assigned != key);
        self.assignments.push((key, path));
        self.emit_rate_actions();
        self.pump(now)
    }

    /// Stops using a path the runtime knows is gone, without waiting for
    /// [`PeerSession::PATH_SILENCE`]. Arrivals there start no new challenge until the runtime
    /// sends [`crate::session::Event::PathCandidate`] for it again.
    ///
    /// Closing the active path hands over to the secondary path heard from most recently, which
    /// keeps its own congestion state. The active path of a session with no other path stays.
    /// Datagrams queued on the closed path move to the active path. Returns whether a path was
    /// removed.
    pub fn close_path(&mut self, path: PathId, now: Instant) -> Result<bool, CoreError> {
        if path == self.primary.id {
            let Some(next) = self.freshest_secondary() else {
                return Ok(false);
            };
            self.promote(next);
        }
        self.path.close(path);
        let removed = self.remove_secondary(path);
        self.assignments.retain(|(_, assigned)| *assigned != path);
        if removed {
            self.emit_rate_actions();
        }
        self.pump(now)?;
        Ok(removed)
    }

    /// Tells a path which medium it runs over, which decides whether parity is worth sending.
    pub fn set_path_link(&mut self, path: PathId, kind: LinkKind) -> bool {
        let Some(link) = self.link_by_id_mut(path) else {
            return false;
        };
        link.quality.kind = kind;
        true
    }

    /// Caps what media may use on a path, so bulk transfers on the same radio keep a share, or
    /// lifts the cap with `None`. The cap applies at once and survives a migration.
    pub fn set_path_rate_ceiling(&mut self, path: PathId, ceiling: Option<Bitrate>) -> bool {
        let config = self.config;
        let Some(link) = self.link_by_id_mut(path) else {
            return false;
        };
        link.set_ceiling(ceiling, &config);
        self.emit_rate_actions();
        true
    }

    pub fn path_metrics(&self, path: PathId, now: Instant) -> Option<PathMetrics> {
        let active = self.primary.id;
        self.link_by_id(path)
            .map(|link| link.metrics(link.id == active, now))
    }

    /// Every validated path, the active one first.
    pub fn paths(&self, now: Instant) -> impl Iterator<Item = PathMetrics> + '_ {
        let active = self.primary.id;
        self.links()
            .map(move |link| link.metrics(link.id == active, now))
    }

    pub(super) const fn is_multipath(&self) -> bool {
        self.path.max_paths() > 1
    }

    pub(super) fn links(&self) -> impl Iterator<Item = &PathLink> {
        core::iter::once(&self.primary).chain(&self.secondaries)
    }

    pub(super) fn links_mut(&mut self) -> impl Iterator<Item = &mut PathLink> {
        core::iter::once(&mut self.primary).chain(&mut self.secondaries)
    }

    pub(super) fn link_by_id(&self, path: PathId) -> Option<&PathLink> {
        self.links().find(|link| link.id == path)
    }

    pub(super) fn link_by_id_mut(&mut self, path: PathId) -> Option<&mut PathLink> {
        self.links_mut().find(|link| link.id == path)
    }

    /// The path `key` sends on: its assigned path while that exists, else the active path.
    pub(super) fn link_for(&self, key: StreamKey) -> &PathLink {
        assigned_path(&self.assignments, key)
            .and_then(|path| self.secondaries.iter().find(|link| link.id == path))
            .unwrap_or(&self.primary)
    }

    /// A path answered its challenge. Streams assigned to it come back from the active path, and
    /// it takes over at once when the active path has gone quiet.
    pub(super) fn on_path_added(&mut self, path: PathId, now: Instant) {
        if self.link_by_id(path).is_some() {
            return;
        }
        let link = PathLink::new(path, &self.config, self.config.link, now);
        self.secondaries.push(link);
        self.path_set_version = self.path_set_version.wrapping_add(1);
        let returning: Vec<PacerLane> = self
            .assignments
            .iter()
            .filter(|(_, assigned)| *assigned == path)
            .map(|(key, _)| PacerLane::for_class(key.class))
            .collect();
        let primary = self.primary.id;
        for lane in returning {
            self.hold_for_handoff(primary, path, lane, now);
        }
        let quiet = now.saturating_elapsed_since(self.primary.last_inbound);
        if quiet >= Self::HANDOVER_SILENCE {
            self.promote(path);
        }
        self.emit_rate_actions();
    }

    /// Probes every secondary path, so each has its own round trip and its own sign of life.
    pub(super) fn probe_secondaries(&mut self, now: Instant) -> Result<(), CoreError> {
        let mut index = 0;
        while let Some(path) = self.secondaries.get(index).map(|link| link.id) {
            let token = self.take_probe_token();
            self.send_probe(path, PacketFlags::empty(), token, now)?;
            index += 1;
        }
        Ok(())
    }

    /// Drops secondary paths that went quiet, and hands the active role over when the active
    /// path went quiet while another path is still heard. Queued datagrams of a dropped path
    /// move to the active path, and its streams keep their assignment for when it returns.
    pub(super) fn retire_silent_paths(&mut self, now: Instant) {
        if !self.is_multipath() {
            return;
        }
        let silent =
            |link: &PathLink| now.saturating_elapsed_since(link.last_inbound) >= Self::PATH_SILENCE;
        if silent(&self.primary)
            && let Some(next) = self
                .secondaries
                .iter()
                .filter(|link| !silent(link))
                .max_by_key(|link| link.last_inbound)
                .map(|link| link.id)
        {
            self.promote(next);
        }
        let mut index = 0;
        let mut removed = false;
        while let Some(link) = self.secondaries.get(index) {
            if silent(link) {
                let id = link.id;
                self.remove_secondary(id);
                removed = true;
            } else {
                index += 1;
            }
        }
        if removed {
            self.emit_rate_actions();
        }
    }

    /// Holds `lane` on `to` until a datagram queued now in that lane on `from` would have
    /// drained and crossed, minus the time the first one on `to` needs.
    fn hold_for_handoff(&mut self, from: PathId, to: PathId, lane: PacerLane, now: Instant) {
        if lane == PacerLane::Control {
            return;
        }
        let (Some(old), Some(new)) = (self.link_by_id(from), self.link_by_id(to)) else {
            return;
        };
        let hold = old
            .pacer
            .backlog_time_through(lane)
            .saturating_add(old.quality.round_trip / 2)
            .saturating_sub(new.quality.round_trip / 2)
            .saturating_add(Self::HANDOFF_GUARD)
            .min(Self::MAX_HANDOFF_HOLD);
        if let Some(link) = self.link_by_id_mut(to) {
            link.pacer.hold_lane(lane, now.saturating_add(hold));
        }
    }

    fn freshest_secondary(&self) -> Option<PathId> {
        self.secondaries
            .iter()
            .max_by_key(|link| link.last_inbound)
            .map(|link| link.id)
    }

    /// Makes a secondary path active. It keeps its congestion state; the old active path becomes
    /// a secondary.
    fn promote(&mut self, next: PathId) {
        let Some(link) = self.secondaries.iter_mut().find(|link| link.id == next) else {
            return;
        };
        if self.path.promote(next) {
            core::mem::swap(&mut self.primary, link);
            self.path_set_version = self.path_set_version.wrapping_add(1);
            self.actions.push_back(Action::PathChanged(next));
        }
    }

    /// Forgets a secondary path and hands its queued datagrams to the active path.
    fn remove_secondary(&mut self, path: PathId) -> bool {
        self.path.remove(path);
        let Some(index) = self.secondaries.iter().position(|link| link.id == path) else {
            return false;
        };
        let mut link = self.secondaries.remove(index);
        link.pacer.transfer_to(&mut self.primary.pacer);
        self.path_set_version = self.path_set_version.wrapping_add(1);
        true
    }
}
