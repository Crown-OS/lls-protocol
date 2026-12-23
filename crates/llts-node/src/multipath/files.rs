use super::disk::{Completion, Queue, Request};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use llts_multipath::control::EndReason;
use llts_multipath::object::{ObjectId, ObjectOffer};
use llts_multipath::session::{MultipathSession, ObjectDirection, ObjectOutcome, Output};

use super::receipt::Receipt;
use super::storage::Staged;
use super::transfer::Transfer;
use super::worker::Notify;
use llts_signaling::device::DeviceId;
use std::time::Instant;

pub(super) const ACTIVE_FILES: usize = 8;
pub(super) const WINDOW_BYTES: usize = 8 << 20;

pub(super) struct Files {
    sending: BTreeMap<ObjectId, Transfer>,
    directory: PathBuf,
    active: BTreeMap<ObjectId, Arc<Staged>>,
    opening: BTreeSet<ObjectId>,
    disk: Queue,
    publisher: super::disk::Publisher,
    peer: DeviceId,
    notify: Notify,
    receiving: BTreeMap<ObjectId, (Arc<Receipt>, Option<Instant>)>,
}

#[derive(Debug)]
pub enum FileEvent {
    Received {
        id: u32,
        path: PathBuf,
    },
    Receiving {
        id: u32,
        name: String,
        delivered: u64,
        total: u64,
    },
    ReceiveFailed {
        id: u32,
        name: String,
        reason: String,
    },
    Sent {
        id: u32,
        source: PathBuf,
    },
    Progress {
        id: u32,
        source: PathBuf,
        delivered: u64,
        total: u64,
    },
    SendFailed {
        id: u32,
        source: PathBuf,
        reason: String,
    },
    Failed(String),
}

impl Drop for Files {
    fn drop(&mut self) {
        self.abort();
    }
}

impl Files {
    pub(super) const fn new(
        directory: PathBuf,
        disk: Queue,
        publisher: super::disk::Publisher,
        peer: DeviceId,
        notify: Notify,
    ) -> Self {
        Self {
            directory,
            disk,
            publisher,
            peer,
            notify,
            receiving: BTreeMap::new(),
            opening: BTreeSet::new(),
            active: BTreeMap::new(),
            sending: BTreeMap::new(),
        }
    }

    pub(super) fn abort(&mut self) -> bool {
        let active = !self.active.is_empty();
        for (receipt, _) in self.receiving.values() {
            receipt.cancel("File session closed".into());
        }
        self.receiving.clear();
        self.active.clear();
        self.opening.clear();
        self.sending.clear();
        active
    }

    pub(super) fn cancel_receive(&mut self, session: &mut MultipathSession, id: u32, now: u64) {
        let Some((&object, (receipt, _))) = self
            .receiving
            .iter()
            .find(|(_, (receipt, _))| receipt.id == id)
        else {
            return;
        };
        if receipt.cancel("Transfer cancelled".into()) {
            let _ =
                session.cancel_object(object, ObjectDirection::Incoming, EndReason::Cancelled, now);
            self.active.remove(&object);
            self.receiving.remove(&object);
        }
    }

    pub(super) fn cancel_requested(&mut self, session: &mut MultipathSession, now: u64) {
        self.sending.retain(|object, transfer| {
            if !transfer.cancelled() {
                return true;
            }
            let _ = session.cancel_object(
                *object,
                ObjectDirection::Outgoing,
                EndReason::Cancelled,
                now,
            );
            self.active.remove(object);
            transfer.finish(Err("Transfer cancelled".into()));
            false
        });
    }

    pub(super) fn offer(
        &mut self,
        session: &mut MultipathSession,
        file: Staged,
        mut transfer: Transfer,
        now: u64,
    ) {
        if self.sending.len() >= ACTIVE_FILES {
            transfer.finish(Err("Too many transfers".into()));
            return;
        }
        match session.offer_object(
            file.len,
            [&[1_u8][..], file.name.as_bytes()].concat(),
            Some(file.root),
            now,
        ) {
            Ok(id) => {
                self.sending.insert(id, transfer);
                self.active.insert(id, Arc::new(file));
            }
            Err(error) => transfer.finish(Err(error.to_string())),
        }
    }

    fn incoming(&self, offer: &ObjectOffer) -> io::Result<Request> {
        if self.active.len().saturating_sub(self.sending.len()) + self.opening.len() >= ACTIVE_FILES
        {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // Bound digest memory even when the peer proposes the smallest legal chunks.
        if offer.layout().map_err(io::Error::other)?.count() > 256 * 1024 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let root = offer.root.ok_or(io::ErrorKind::InvalidData)?;
        let Some((1, name)) = offer.metadata.split_first() else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let name = std::str::from_utf8(name).map_err(io::Error::other)?;
        Ok(Request::Create {
            directory: self.directory.clone(),
            name: name.to_owned(),
            len: offer.total_len,
            root,
        })
    }

    pub(super) fn complete(
        &mut self,
        session: &mut MultipathSession,
        object: ObjectId,
        result: Completion,
        now: u64,
    ) -> Result<(), llts_multipath::MultipathError> {
        match result {
            Completion::Created(result) => {
                if !self.opening.remove(&object) {
                    return Ok(());
                }
                if let Ok(file) = result {
                    session.accept_for_publication(object, now)?;
                    let receipt =
                        Receipt::new(file.name.clone(), self.peer, Arc::clone(&self.notify));
                    self.receiving.insert(object, (Arc::new(receipt), None));
                    self.active.insert(object, file);
                } else {
                    session.decline_object(object, EndReason::StorageFailed, now)?;
                }
            }
            _ if !self.active.contains_key(&object) => return Ok(()),
            Completion::Loaded(index, bytes) => {
                let digest = self
                    .active
                    .get(&object)
                    .and_then(|file| file.digests.get(index as usize));
                match (bytes, digest) {
                    (Ok(bytes), Some(digest)) => {
                        session.chunk_loaded_hashed(object, index, bytes, *digest, now)?
                    }
                    _ => session.chunk_load_failed(object, index, now)?,
                }
            }
            Completion::Stored(index, bytes, stored) => {
                session.recycle_buffer(bytes);
                if stored.is_ok() {
                    session.chunk_stored(object, index, now)?;
                } else {
                    session.chunk_store_failed(object, index, now)?;
                }
            }
            Completion::Published(success) => {
                self.active.remove(&object);
                self.receiving.remove(&object);
                session.object_published(object, success, now)?;
            }
        }
        Ok(())
    }

    pub(super) fn dispatch(
        &mut self,
        session: &mut MultipathSession,
        event: Output,
        now: u64,
    ) -> Result<(), llts_multipath::MultipathError> {
        match event {
            Output::ObjectOffered(offer) => {
                if let Ok(request) = self.incoming(&offer)
                    && self.disk.try_send((offer.object, request)).is_ok()
                {
                    self.opening.insert(offer.object);
                } else {
                    session.decline_object(offer.object, EndReason::Declined, now)?;
                }
            }
            Output::LoadChunk {
                object,
                index,
                offset,
                len,
            } => {
                if let Some(file) = self.active.get(&object)
                    && self
                        .disk
                        .try_send((
                            object,
                            Request::Load {
                                file: Arc::downgrade(file),
                                index,
                                offset,
                                len,
                            },
                        ))
                        .is_err()
                {
                    session.chunk_load_failed(object, index, now)?;
                }
            }
            Output::VerifyAndStore {
                layout,
                expected,
                object,
                index,
                offset,
                bytes,
            } => {
                if let Some(file) = self.active.get(&object)
                    && self
                        .disk
                        .try_send((
                            object,
                            Request::Store {
                                layout,
                                expected,
                                file: Arc::downgrade(file),
                                index,
                                offset,
                                bytes,
                            },
                        ))
                        .is_err()
                {
                    session.chunk_store_failed(object, index, now)?;
                }
            }
            Output::ObjectProgress {
                object,
                direction: ObjectDirection::Outgoing,
                delivered_bytes,
                total_bytes,
            } => {
                if let Some(transfer) = self.sending.get_mut(&object) {
                    transfer.progress(delivered_bytes, total_bytes);
                }
            }
            Output::ObjectProgress {
                object,
                direction: ObjectDirection::Incoming,
                delivered_bytes,
                total_bytes,
            } => {
                if let Some((receipt, last)) = self.receiving.get_mut(&object) {
                    receipt.progress(last, delivered_bytes, total_bytes);
                }
            }
            Output::PublishObject(object) => {
                let queued = self
                    .active
                    .get(&object)
                    .zip(self.receiving.get(&object))
                    .is_some_and(|(file, (receipt, _))| {
                        self.publisher
                            .try_send((object, Arc::downgrade(file), Arc::clone(receipt)))
                            .is_ok()
                    });
                if !queued {
                    session.object_published(object, false, now)?;
                }
            }
            Output::ObjectFinished {
                object, outcome, ..
            } => {
                self.opening.remove(&object);
                let Some(file) = self.active.remove(&object) else {
                    return Ok(());
                };
                if let Some(mut transfer) = self.sending.remove(&object) {
                    transfer.finish(match outcome {
                        ObjectOutcome::Verified => Ok(()),
                        other => Err(format!("{}: {other:?}", file.name)),
                    });
                    return Ok(());
                }
                if let Some((receipt, _)) = self.receiving.remove(&object) {
                    receipt.cancel(format!("{outcome:?}"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}
