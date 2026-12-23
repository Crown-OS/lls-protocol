use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Weak, mpsc};
use std::thread;

use llts_multipath::object::ObjectId;

use super::files::{ACTIVE_FILES, WINDOW_BYTES};
use super::receipt::Receipt;
use super::storage::Staged;

// A full window in each direction plus a create request per active file.
const WINDOW_CHUNKS: usize =
    WINDOW_BYTES.div_ceil(llts_multipath::object::ChunkLayout::MIN_CHUNK_LEN as usize);
const QUEUE_DEPTH: usize = ACTIVE_FILES * (2 * WINDOW_CHUNKS + 1);

pub(super) enum Request {
    Create {
        directory: PathBuf,
        name: String,
        len: u64,
        root: [u8; 32],
    },
    Load {
        file: Weak<Staged>,
        index: u32,
        offset: u64,
        len: u32,
    },
    Store {
        layout: llts_multipath::object::ChunkLayout,
        expected: [u8; 32],
        file: Weak<Staged>,
        index: u32,
        offset: u64,
        bytes: Vec<u8>,
    },
}

pub(super) enum Completion {
    Created(io::Result<Arc<Staged>>),
    Loaded(u32, io::Result<Arc<[u8]>>),
    Stored(u32, Vec<u8>, io::Result<()>),
    Published(bool),
}

impl Request {
    fn execute(self) -> Option<Completion> {
        Some(match self {
            Self::Create {
                directory,
                name,
                len,
                root,
            } => Completion::Created(Staged::create(&directory, &name, len, root).map(Arc::new)),
            Self::Load {
                file,
                index,
                offset,
                len,
            } => Completion::Loaded(index, file.upgrade()?.load(offset, len)),
            Self::Store {
                layout,
                expected,
                file,
                index,
                offset,
                bytes,
            } => {
                let file = file.upgrade()?;
                let result = if llts_multipath::object::chunk_digest(&layout, index, &bytes).ok()
                    == Some(expected)
                {
                    file.store(offset, &bytes)
                } else {
                    Err(io::ErrorKind::InvalidData.into())
                };
                Completion::Stored(index, bytes, result)
            }
        })
    }
}

pub(super) type Queue = mpsc::SyncSender<(ObjectId, Request)>;

pub(super) type Publisher = mpsc::SyncSender<(ObjectId, Weak<Staged>, Arc<Receipt>)>;

/// Only verified files reach the publisher. Slow sync calls must not stall chunk I/O.
pub(super) fn start(
    complete: impl Fn(ObjectId, Completion) -> bool + Clone + Send + 'static,
) -> io::Result<(Queue, Publisher)> {
    let (publisher, pending) =
        mpsc::sync_channel::<(ObjectId, Weak<Staged>, Arc<Receipt>)>(ACTIVE_FILES);
    let published = complete.clone();
    thread::Builder::new()
        .name("llts-publish".into())
        .spawn(move || {
            while let Ok((object, file, receipt)) = pending.recv() {
                if let Some(file) = file.upgrade()
                    && !published(object, Completion::Published(receipt.publish(&file)))
                {
                    break;
                }
            }
        })?;
    let (queue, jobs) = mpsc::sync_channel::<(ObjectId, Request)>(QUEUE_DEPTH);
    thread::Builder::new()
        .name("llts-disk".into())
        .spawn(move || {
            while let Ok((object, request)) = jobs.recv() {
                if let Some(result) = request.execute()
                    && !complete(object, result)
                {
                    break;
                }
            }
        })?;
    Ok((queue, publisher))
}
