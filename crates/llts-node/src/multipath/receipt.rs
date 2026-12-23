use super::files::FileEvent;
use super::storage::Staged;
use super::transfer::next_id;
use super::worker::Notify;
use llts_signaling::device::DeviceId;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The worker and publisher race to claim the single terminal notification.
pub(super) struct Receipt {
    pub id: u32,
    name: String,
    peer: DeviceId,
    notify: Notify,
    claimed: AtomicBool,
}

impl Receipt {
    pub(super) fn new(name: String, peer: DeviceId, notify: Notify) -> Self {
        Self {
            id: next_id(),
            name,
            peer,
            notify,
            claimed: AtomicBool::new(false),
        }
    }

    pub(super) fn progress(&self, last: &mut Option<Instant>, delivered: u64, total: u64) {
        if delivered < total && last.is_some_and(|at| at.elapsed() < Duration::from_millis(200)) {
            return;
        }
        *last = Some(Instant::now());
        (self.notify)(
            self.peer,
            FileEvent::Receiving {
                id: self.id,
                name: self.name.clone(),
                delivered,
                total,
            },
        );
    }

    fn claim(&self) -> bool {
        !self.claimed.swap(true, Ordering::AcqRel)
    }

    pub(super) fn cancel(&self, reason: String) -> bool {
        if !self.claim() {
            return false;
        }
        self.failed(reason);
        true
    }

    fn failed(&self, reason: String) {
        (self.notify)(
            self.peer,
            FileEvent::ReceiveFailed {
                id: self.id,
                name: self.name.clone(),
                reason,
            },
        );
    }

    pub(super) fn publish(&self, file: &Staged) -> bool {
        let mut claimed = false;
        let result = file.publish(|| {
            claimed = self.claim();
            claimed
        });
        match result {
            Ok(path) => {
                (self.notify)(self.peer, FileEvent::Received { id: self.id, path });
                true
            }
            Err(error) => {
                if claimed || self.claim() {
                    self.failed(error.to_string());
                }
                false
            }
        }
    }
}
