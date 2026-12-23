use super::files::FileEvent;
use super::worker::Notify;
use llts_signaling::device::DeviceId;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use std::time::{Duration, Instant};

/// Correlate local events with the caller's private source path. The peer only gets the basename.
pub(super) struct Transfer {
    pub id: u32,
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub source: PathBuf,
    peer: DeviceId,
    notify: Notify,
    last_progress: Option<Instant>,
    complete: bool,
}

pub(super) fn next_id() -> u32 {
    static NEXT_TRANSFER: AtomicU32 = AtomicU32::new(1);
    loop {
        let id = NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

impl Transfer {
    pub(super) fn reject(mut self) {
        self.complete = true;
    }

    pub(super) fn new(source: PathBuf, peer: DeviceId, notify: Notify) -> Self {
        Self {
            cancel: std::sync::Arc::default(),
            id: next_id(),
            source,
            peer,
            notify,
            last_progress: None,
            complete: false,
        }
    }

    pub(super) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub(super) fn progress(&mut self, delivered: u64, total: u64) {
        if delivered < total
            && self
                .last_progress
                .is_some_and(|at| at.elapsed() < Duration::from_millis(200))
        {
            return;
        }
        self.last_progress = Some(Instant::now());
        (self.notify)(
            self.peer,
            FileEvent::Progress {
                id: self.id,
                source: self.source.clone(),
                delivered,
                total,
            },
        );
    }

    pub(super) fn finish(&mut self, result: Result<(), String>) {
        self.complete = true;
        let source = std::mem::take(&mut self.source);
        (self.notify)(
            self.peer,
            match result {
                Ok(()) => FileEvent::Sent {
                    id: self.id,
                    source,
                },
                Err(reason) => FileEvent::SendFailed {
                    id: self.id,
                    source,
                    reason,
                },
            },
        );
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if !self.complete {
            self.finish(Err(if self.cancelled() {
                "Transfer cancelled"
            } else {
                "File session closed"
            }
            .into()));
        }
    }
}
