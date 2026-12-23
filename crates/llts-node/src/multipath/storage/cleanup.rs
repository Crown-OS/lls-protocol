//! Reap interrupted receives when a peer worker starts. Live transfers hold an exclusive lock.
use super::{open_directory, open_regular_file};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

pub(in crate::multipath) fn cleanup_staging(path: &Path) {
    let Ok(directory) = open_directory(path) else {
        return;
    };
    let anchored = format!("/proc/self/fd/{}", directory.as_raw_fd());
    let Ok(entries) = fs::read_dir(anchored) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix(".llts-"))
            .and_then(|n| n.strip_suffix(".part"))
        else {
            continue;
        };
        if id.len() != 16
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            continue;
        }
        let _ = remove_abandoned(&directory, &entry);
    }
}

fn remove_abandoned(directory: &fs::File, entry: &fs::DirEntry) -> io::Result<()> {
    let file = open_regular_file(&entry.path())?;
    file.try_lock()?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o777 != 0o600
        || metadata.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(3600)
    {
        return Ok(());
    }
    let name = CString::new(entry.file_name().as_encoded_bytes())?;
    let current = entry.metadata()?;
    if (current.dev(), current.ino()) == (metadata.dev(), metadata.ino()) {
        // SAFETY: the descriptor pins the scanned directory and the name is NUL-terminated.
        super::check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) })?;
    }
    Ok(())
}
