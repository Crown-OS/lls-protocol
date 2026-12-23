use core::time::Duration;

use crate::clock::Instant;

/// One network path to the peer, named by the driver: a local socket and a peer address.
///
/// The session never sees an address. The driver maps each `(socket, peer address)` it hears an
/// authenticated datagram on to a `PathId` and hands it in, so migration logic stays sans-I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PathId(pub u8);

/// A path challenge to send: a probe flagged `PATH_CHALLENGE` carrying `token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathChallenge {
    pub path: PathId,
    pub token: u32,
}

/// What a confirmed challenge did to the set of paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathConfirmation {
    /// A single-path session moved all of its traffic to this path.
    Switched(PathId),
    /// A multipath session can now use this path next to the active one.
    Added(PathId),
}

#[derive(Debug, Clone, Copy)]
struct Validation {
    path: PathId,
    token: u32,
    sent_at: Instant,
    attempts: u8,
}

/// Uses a path only once the peer has proven it answers there.
///
/// An authenticated datagram from an unfamiliar path makes it a candidate — authenticated, so
/// an off-path attacker cannot trigger this — and a challenge goes out on it. The path counts
/// only when the matching acknowledgement comes back on that same path, which is what stops a
/// replayed datagram from redirecting the stream somewhere the peer is not.
///
/// By default a session has one path, and a validated candidate replaces it: that is migration
/// after a NAT rebinding or a Wi-Fi roam. With [`PathManager::set_max_paths`] above one, a
/// validated candidate joins the active path instead, each path validates on its own, and
/// arrivals on a path that is already validated never start a new challenge.
#[derive(Debug)]
pub struct PathManager {
    active: PathId,
    validations: [Option<Validation>; Self::MAX_PATHS],
    secondaries: [Option<PathId>; Self::MAX_PATHS - 1],
    /// Paths the driver closed. Arrivals there start no challenge until it reopens them.
    closed: [Option<PathId>; Self::MAX_PATHS],
    max_paths: usize,
    next_token: u32,
}

impl PathManager {
    /// Wi-Fi, USB and Bluetooth, with one spare for a second Wi-Fi socket during a roam.
    pub const MAX_PATHS: usize = 4;

    const RETRY_INTERVAL: Duration = Duration::from_millis(200);
    const MAX_ATTEMPTS: u8 = 5;

    pub const fn new(active: PathId) -> Self {
        Self {
            active,
            validations: [None; Self::MAX_PATHS],
            secondaries: [None; Self::MAX_PATHS - 1],
            closed: [None; Self::MAX_PATHS],
            max_paths: 1,
            next_token: 0x9E37_79B9,
        }
    }

    pub const fn active(&self) -> PathId {
        self.active
    }

    pub const fn max_paths(&self) -> usize {
        self.max_paths
    }

    /// How many paths may carry traffic at once, from one up to [`PathManager::MAX_PATHS`].
    ///
    /// Lowering the limit keeps the oldest secondary paths and validations that still fit.
    pub fn set_max_paths(&mut self, max_paths: usize) {
        self.max_paths = max_paths.clamp(1, Self::MAX_PATHS);
        let mut secondaries = self.secondaries.iter().flatten().copied();
        let kept_secondaries = self.max_paths - 1;
        self.secondaries =
            core::array::from_fn(|index| secondaries.next().filter(|_| index < kept_secondaries));
        let mut validations = self.validations.iter().flatten().copied();
        let kept_validations = self.max_paths;
        self.validations =
            core::array::from_fn(|index| validations.next().filter(|_| index < kept_validations));
    }

    /// The first path still waiting for its challenge to be answered.
    pub fn validating(&self) -> Option<PathId> {
        self.validations
            .iter()
            .flatten()
            .map(|validation| validation.path)
            .next()
    }

    /// Whether `path` is the active path or a validated secondary path.
    pub fn is_validated(&self, path: PathId) -> bool {
        path == self.active || self.secondaries().any(|secondary| secondary == path)
    }

    /// The validated paths other than the active one.
    pub fn secondaries(&self) -> impl Iterator<Item = PathId> + '_ {
        self.secondaries.iter().flatten().copied()
    }

    /// Notes an authenticated arrival, returning a challenge if it came from a new path.
    pub fn observe_arrival(&mut self, path: PathId, now: Instant) -> Option<PathChallenge> {
        if self.is_validated(path)
            || self.is_validating(path)
            || self.is_full()
            || self.is_closed(path)
        {
            return None;
        }
        Some(self.begin_validation(path, now))
    }

    /// Starts validating `path` now, as the driver asks when the local network changes.
    ///
    /// A single-path session validates one candidate at a time, and a new one replaces it.
    pub fn begin_validation(&mut self, path: PathId, now: Instant) -> PathChallenge {
        let token = self.take_token();
        let validation = Validation {
            path,
            token,
            sent_at: now,
            attempts: 1,
        };
        let usable = self.validations.iter().take(self.max_paths);
        let index = usable
            .clone()
            .position(|slot| slot.is_some_and(|candidate| candidate.path == path))
            .or_else(|| usable.clone().position(Option::is_none))
            .unwrap_or(0);
        if let Some(slot) = self.validations.get_mut(index) {
            *slot = Some(validation);
        }
        PathChallenge { path, token }
    }

    /// A challenge acknowledgement arrived; reports what it did, if it completed a challenge.
    pub fn confirm(&mut self, path: PathId, token: u32) -> Option<PathConfirmation> {
        let slot = self.validations.iter_mut().find(|slot| {
            slot.is_some_and(|validation| validation.path == path && validation.token == token)
        })?;
        *slot = None;
        if self.max_paths == 1 {
            self.active = path;
            return Some(PathConfirmation::Switched(path));
        }
        if self.is_validated(path) {
            return None;
        }
        let free = self
            .secondaries
            .iter_mut()
            .take(self.max_paths - 1)
            .find(|slot| slot.is_none())?;
        *free = Some(path);
        Some(PathConfirmation::Added(path))
    }

    /// A challenge acknowledgement arrived; returns the new active path if it completes one.
    pub fn on_challenge_ack(&mut self, path: PathId, token: u32) -> Option<PathId> {
        match self.confirm(path, token)? {
            PathConfirmation::Switched(path) => Some(path),
            PathConfirmation::Added(_) => None,
        }
    }

    /// Makes a validated secondary path the active one. The old active path becomes a secondary.
    pub fn promote(&mut self, path: PathId) -> bool {
        let old = self.active;
        let Some(slot) = self
            .secondaries
            .iter_mut()
            .find(|slot| **slot == Some(path))
        else {
            return false;
        };
        *slot = Some(old);
        self.active = path;
        true
    }

    /// Forgets a path and ignores arrivals there until [`PathManager::reopen`]: the peer may go
    /// on sending on a path this end has closed. The active path stays.
    pub fn close(&mut self, path: PathId) -> bool {
        let removed = self.remove(path);
        if !self.is_closed(path) {
            self.closed.rotate_right(1);
            if let Some(newest) = self.closed.first_mut() {
                *newest = Some(path);
            }
        }
        removed
    }

    /// Lets arrivals on a closed path start a challenge again, as when the driver brings the
    /// medium back.
    pub fn reopen(&mut self, path: PathId) {
        for slot in &mut self.closed {
            if *slot == Some(path) {
                *slot = None;
            }
        }
    }

    /// Forgets a secondary path, or a candidate still being validated. The active path stays.
    pub fn remove(&mut self, path: PathId) -> bool {
        let mut removed = false;
        for slot in &mut self.secondaries {
            if *slot == Some(path) {
                *slot = None;
                removed = true;
            }
        }
        for slot in &mut self.validations {
            if slot.is_some_and(|validation| validation.path == path) {
                *slot = None;
                removed = true;
            }
        }
        removed
    }

    /// The next challenge to resend, if one has gone unanswered too long.
    pub fn poll(&mut self, now: Instant) -> Option<PathChallenge> {
        for slot in &mut self.validations {
            let Some(validation) = slot.as_mut() else {
                continue;
            };
            if now.saturating_elapsed_since(validation.sent_at) < Self::RETRY_INTERVAL {
                continue;
            }
            if validation.attempts >= Self::MAX_ATTEMPTS {
                *slot = None;
                continue;
            }
            validation.attempts += 1;
            validation.sent_at = now;
            return Some(PathChallenge {
                path: validation.path,
                token: validation.token,
            });
        }
        None
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.validations
            .iter()
            .flatten()
            .map(|validation| validation.sent_at.saturating_add(Self::RETRY_INTERVAL))
            .min()
    }

    fn is_closed(&self, path: PathId) -> bool {
        self.closed.contains(&Some(path))
    }

    fn is_validating(&self, path: PathId) -> bool {
        self.validations
            .iter()
            .flatten()
            .any(|validation| validation.path == path)
    }

    /// A multipath session with every slot taken challenges no more candidates.
    fn is_full(&self) -> bool {
        self.max_paths > 1 && self.secondaries().count() + 1 >= self.max_paths
    }

    /// Xorshift, so tokens are unrelated to one another. They travel encrypted, so they only
    /// have to be distinct, not secret.
    const fn take_token(&mut self) -> u32 {
        let mut token = self.next_token;
        token ^= token << 13;
        token ^= token >> 17;
        token ^= token << 5;
        self.next_token = token;
        token
    }
}
