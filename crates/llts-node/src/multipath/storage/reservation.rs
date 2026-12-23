//! Count pending allocations across disk and snapshot workers on the same file system.
use super::{DISK_RESERVE_BYTES, check};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

static PENDING: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

#[derive(Debug)]
pub(super) struct Reservation {
    device: u64,
    len: u64,
}

impl Reservation {
    pub(super) fn acquire(file: &File, len: u64) -> io::Result<Self> {
        Self::reserve(file.metadata()?.dev(), len, || free_bytes(file))
    }

    fn reserve(device: u64, len: u64, free: impl FnOnce() -> io::Result<u64>) -> io::Result<Self> {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let available = free()?;
        let reserved = pending.get(&device).copied().unwrap_or_default();
        let required = reserved
            .checked_add(len)
            .ok_or(io::ErrorKind::StorageFull)?;
        if required > available.saturating_sub(DISK_RESERVE_BYTES) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        pending.insert(device, required);
        Ok(Self { device, len })
    }

    /// Keep the reservation until close if the file system only supports sparse files.
    pub(super) fn allocate(self, file: &File) -> io::Result<Option<Self>> {
        if self.len == 0 {
            return Ok(None);
        }
        let length = libc::off_t::try_from(self.len).map_err(|_| io::ErrorKind::FileTooLarge)?;
        loop {
            // SAFETY: the descriptor is open for writing.
            let error = match check(unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, length) }) {
                Ok(_) => return Ok(None),
                Err(error) => error,
            };
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EOPNOTSUPP | libc::ENOSYS) => {
                    file.set_len(self.len)?;
                    return Ok(Some(self));
                }
                _ => return Err(error),
            }
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bytes) = pending.get_mut(&self.device) {
            *bytes = bytes.saturating_sub(self.len);
            if *bytes == 0 {
                pending.remove(&self.device);
            }
        }
    }
}

#[allow(clippy::useless_conversion)]
fn free_bytes(file: &File) -> io::Result<u64> {
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the descriptor is open and the result fits in stats.
    check(unsafe { libc::fstatvfs(file.as_raw_fd(), stats.as_mut_ptr()) })?;
    // SAFETY: fstatvfs succeeded.
    let stats = unsafe { stats.assume_init() };
    Ok(u64::from(stats.f_bavail).saturating_mul(u64::from(stats.f_frsize)))
}

#[test]
fn pending_bytes_reduce_the_budget_until_release() -> io::Result<()> {
    let reserve = |len| Reservation::reserve(u64::MAX, len, || Ok(DISK_RESERVE_BYTES + 8192));
    let first = reserve(4096)?;
    let second = reserve(4096)?;
    assert_eq!(
        reserve(1).err().map(|e| e.kind()),
        Some(io::ErrorKind::StorageFull)
    );
    drop(first);
    let replacement = reserve(4096)?;
    drop((second, replacement));
    reserve(8192)?;
    Ok(())
}
