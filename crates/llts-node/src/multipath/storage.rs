//! Immutable outgoing snapshots and incoming staging files.
//!
//! Outgoing bytes live in an unlinked file, so no copy appears in any directory and the kernel
//! frees it when the transfer ends or the process stops. A reflink makes the snapshot without a
//! copy where the file system supports it. Incoming bytes go to a hidden staging file that is
//! preallocated, then renamed to a free name only after verification.
mod cleanup;
pub(super) use cleanup::cleanup_staging;
mod reservation;
use llts_multipath::object::{ChunkLayout, chunk_digest, fold_root};
use reservation::Reservation;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_NAME_BYTES: usize = 255;
const MAX_EXTENSION_BYTES: usize = 16;
/// Free space that a transfer must leave on the file system.
const DISK_RESERVE_BYTES: u64 = 256 << 20;
const NUMBERED_NAMES: u32 = 16;
const RANDOM_NAMES: u32 = 16;

#[derive(Debug)]
enum Backing {
    /// Unlinked, so the kernel releases the space when the file closes.
    Anonymous,
    Staging {
        directory: File,
        directory_path: PathBuf,
        part_name: CString,
    },
}

#[derive(Debug)]
pub(super) struct Staged {
    file: File,
    backing: Backing,
    _reservation: Option<Reservation>,
    pub name: String,
    pub len: u64,
    pub root: [u8; 32],
    pub(super) digests: Vec<[u8; 32]>,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Backing::Staging {
            directory,
            part_name,
            ..
        } = &self.backing
        {
            // SAFETY: both arguments are valid for the call; the name is NUL-terminated.
            unsafe { libc::unlinkat(directory.as_raw_fd(), part_name.as_ptr(), 0) };
        }
    }
}

impl Staged {
    /// Reserve disk space for an incoming object before any byte arrives.
    pub(super) fn create(dir: &Path, name: &str, len: u64, root: [u8; 32]) -> io::Result<Self> {
        if !is_safe_name(name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::create_dir_all(dir)?;
        let directory = open_directory(dir)?;
        let reservation = Reservation::acquire(&directory, len)?;
        let part_name = CString::new(format!(".llts-{:016x}.part", random()?))?;
        let file = open_at(
            &directory,
            &part_name,
            libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        )?;
        let mut stage = Self {
            _reservation: None,
            file,
            backing: Backing::Staging {
                directory,
                directory_path: dir.to_owned(),
                part_name,
            },
            name: name.to_owned(),
            len,
            root,
            digests: Vec::new(),
        };
        stage.file.try_lock()?;
        stage._reservation = reservation.allocate(&stage.file)?;
        Ok(stage)
    }

    /// Freeze outgoing bytes and commit to the snapshot before the first offer.
    pub(super) fn snapshot(
        dir: &Path,
        source: &Path,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let name = source
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| is_safe_name(name))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let input = open_regular_file(source)?;
        let (file, cloned) = match clone_beside(source, &input) {
            Some(file) => (file, true),
            None => {
                fs::create_dir_all(dir)?;
                let file = open_anonymous(&open_directory(dir)?)?;
                let cloned = clone_into(&file, &input).is_ok();
                (file, cloned)
            }
        };
        let before = input.metadata()?;
        let mut reservation = None;
        let len = if cloned {
            file.metadata()?.len()
        } else {
            reservation = Reservation::acquire(&file, before.len())?.allocate(&file)?;
            before.len()
        };
        let layout = ChunkLayout::for_len(len).map_err(io::Error::other)?;
        let reader = if cloned { &file } else { &input };
        let mut buffer = vec![0; layout.chunk_len() as usize];
        let mut digests = Vec::with_capacity(layout.count() as usize);
        for index in 0..layout.count() {
            let length = layout.len_at(index).ok_or(io::ErrorKind::InvalidData)? as usize;
            let offset = layout
                .byte_offset(index)
                .ok_or(io::ErrorKind::InvalidData)?;
            let part = buffer.get_mut(..length).ok_or(io::ErrorKind::InvalidData)?;
            for (block, bytes) in part.chunks_mut(128 * 1024).enumerate() {
                if cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                reader.read_exact_at(bytes, offset + block as u64 * 128 * 1024)?;
            }
            digests.push(chunk_digest(&layout, index, part).map_err(io::Error::other)?);
            if !cloned {
                file.write_all_at(part, offset)?;
            }
        }
        if !cloned && !same_version(&before, &input.metadata()?) {
            return Err(io::Error::other("source changed during snapshot"));
        }
        let root = fold_root(&digests, &layout).map_err(io::Error::other)?;
        Ok(Self {
            file,
            backing: Backing::Anonymous,
            _reservation: reservation,
            name: name.to_owned(),
            len,
            root,
            digests,
        })
    }

    pub(super) fn load(&self, offset: u64, len: u32) -> io::Result<Arc<[u8]>> {
        self.check_range(offset, u64::from(len))?;
        let mut bytes = Arc::<[u8]>::from_iter(std::iter::repeat_n(0, len as usize));
        self.file.read_exact_at(
            Arc::get_mut(&mut bytes).ok_or(io::ErrorKind::InvalidData)?,
            offset,
        )?;
        Ok(bytes)
    }

    pub(super) fn store(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if matches!(self.backing, Backing::Anonymous) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.check_range(offset, bytes.len() as u64)?;
        self.file.write_all_at(bytes, offset)
    }

    /// Publish only verified bytes under a name that no other file has.
    pub(super) fn publish(&self, claim: impl FnOnce() -> bool) -> io::Result<PathBuf> {
        let Backing::Staging {
            directory,
            directory_path,
            part_name,
        } = &self.backing
        else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        if self.file.metadata()?.len() != self.len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.file.sync_all()?;
        if !claim() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        for attempt in 0..=NUMBERED_NAMES + RANDOM_NAMES {
            let name = candidate_name(&self.name, attempt)?;
            match rename_no_replace(directory, part_name, &CString::new(name.as_str())?) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
                Ok(()) => {
                    // The file is already visible, so a failure here must not report a lost file.
                    if let Err(error) = directory.sync_all() {
                        log::warn!("could not sync {}: {error}", directory_path.display());
                    }
                    return Ok(directory_path.join(name));
                }
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    fn check_range(&self, offset: u64, len: u64) -> io::Result<()> {
        match offset.checked_add(len) {
            Some(end) if end <= self.len => Ok(()),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
}

/// Refuse names that hide their real text, escape the directory or clash with staging files.
fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with(['.', ' '])
        && !name.ends_with(['.', ' '])
        && !name.chars().any(is_unsafe_char)
}

const fn is_unsafe_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '/' | '\\'
                | '\u{061C}'
                | '\u{200B}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
        )
}

/// The name itself first, then "name (n).ext", then random suffixes that cannot run out.
fn candidate_name(name: &str, attempt: u32) -> io::Result<String> {
    let suffix = match attempt {
        0 => return Ok(name.to_owned()),
        1..=NUMBERED_NAMES => format!(" ({attempt})"),
        _ => format!(" ({:016x})", random()?),
    };
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= MAX_EXTENSION_BYTES => name.split_at(dot),
        _ => (name, ""),
    };
    let room = MAX_NAME_BYTES - suffix.len() - extension.len();
    let end = stem
        .char_indices()
        .map(|(start, character)| start + character.len_utf8())
        .take_while(|&end| end <= room)
        .last()
        .unwrap_or(0);
    let stem = stem.get(..end).unwrap_or_default();
    Ok(format!("{stem}{suffix}{extension}"))
}

fn random() -> io::Result<u64> {
    getrandom::u64().map_err(io::Error::other)
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
}

fn open_at(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_RDWR | libc::O_CLOEXEC;
    // SAFETY: the directory descriptor is open and the name is NUL-terminated.
    let fd = check(unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o600) })?;
    // SAFETY: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_tmpfile(directory: &File) -> io::Result<File> {
    open_at(directory, c".", libc::O_TMPFILE)
}

/// File systems without `O_TMPFILE` get a named file that is removed at once.
fn open_anonymous(directory: &File) -> io::Result<File> {
    open_tmpfile(directory).or_else(|_| {
        let name = CString::new(format!(".llts-{:016x}.snapshot", random()?))?;
        let file = open_at(
            directory,
            &name,
            libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        )?;
        // SAFETY: the directory descriptor is open and the name is NUL-terminated.
        check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) })?;
        Ok(file)
    })
}

/// Check the type without opening, so a FIFO, device or symbolic link is never opened.
fn open_regular_file(source: &Path) -> io::Result<File> {
    let expected = fs::symlink_metadata(source)?;
    if !expected.file_type().is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY)
        .open(source)?;
    let opened = input.metadata()?;
    if !opened.is_file() || (opened.dev(), opened.ino()) != (expected.dev(), expected.ino()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(input)
}

/// A reflink in the source directory needs no disk space and no copy.
fn clone_beside(source: &Path, input: &File) -> Option<File> {
    let parent = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file = open_tmpfile(&open_directory(parent).ok()?).ok()?;
    clone_into(&file, input).ok().map(|()| file)
}

fn clone_into(file: &File, input: &File) -> io::Result<()> {
    // SAFETY: both descriptors are open for the duration of the call.
    check(unsafe { libc::ioctl(file.as_raw_fd(), libc::FICLONE, input.as_raw_fd()) }).map(drop)
}

fn same_version(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    let version = |metadata: &fs::Metadata| {
        (
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    version(before) == version(after)
}

fn rename_no_replace(directory: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    let fd = directory.as_raw_fd();
    if renameat2_allowed() {
        // SAFETY: the descriptor is open and both names are NUL-terminated.
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                fd,
                from.as_ptr(),
                fd,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
        ) {
            return Err(error);
        }
    }
    // A hard link also refuses an existing name. The staging name goes next.
    // SAFETY: the descriptor is open and both names are NUL-terminated.
    check(unsafe { libc::linkat(fd, from.as_ptr(), fd, to.as_ptr(), 0) })?;
    // SAFETY: as above.
    unsafe { libc::unlinkat(fd, from.as_ptr(), 0) };
    Ok(())
}

/// Android 10 has no `renameat2` in its system call filter, and a filtered call stops the app.
#[cfg(target_os = "android")]
fn renameat2_allowed() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALLOWED.get_or_init(|| {
        let mut value = [0_u8; libc::PROP_VALUE_MAX as usize];
        // SAFETY: the name is NUL-terminated and `value` has the maximum property length.
        let len = unsafe {
            libc::__system_property_get(c"ro.build.version.sdk".as_ptr(), value.as_mut_ptr().cast())
        };
        let level = value
            .get(..usize::try_from(len).unwrap_or(0))
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| digits.parse::<u32>().ok());
        level.is_some_and(|level| level >= 30)
    })
}

#[cfg(not(target_os = "android"))]
const fn renameat2_allowed() -> bool {
    true
}

#[cfg(test)]
mod tests;
