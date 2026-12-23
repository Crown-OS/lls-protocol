use super::*;
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("llts-storage-{label}-{:016x}", random()?));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn entries(&self) -> io::Result<Vec<String>> {
        let mut names = fs::read_dir(&self.0)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn received(scratch: &Scratch, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let stage = Staged::create(&scratch.0, name, bytes.len() as u64, [0; 32])?;
    stage.store(0, bytes)?;
    stage.publish(|| true)
}

#[test]
fn unsafe_names_are_refused() {
    let long = "a".repeat(256);
    for name in [
        "",
        ".",
        "..",
        ".hidden",
        "a/b",
        "a\\b",
        "tab\tname",
        "nul\0",
        "c1\u{85}",
        "end.",
        "end ",
        " start",
        "evil\u{202E}fdp.exe",
        "iso\u{2066}late",
        "mark\u{200F}",
        "arabic\u{061C}",
        "zero\u{200B}width",
        "bom\u{FEFF}",
        "line\u{2028}",
        &long,
    ] {
        assert!(!is_safe_name(name), "{name:?}");
    }
    for name in [
        "report.pdf",
        "فارسی\u{200C}نام.txt",
        "family 👨\u{200D}👩.png",
        &long[1..],
    ] {
        assert!(is_safe_name(name), "{name:?}");
    }
}

#[test]
fn candidate_names_keep_the_extension_and_the_length_limit() -> io::Result<()> {
    assert_eq!(candidate_name("photo.jpg", 0)?, "photo.jpg");
    assert_eq!(candidate_name("photo.jpg", 3)?, "photo (3).jpg");
    assert_eq!(candidate_name("archive", 1)?, "archive (1)");
    let long = format!("{}.tar", "é".repeat(126));
    for attempt in [1, NUMBERED_NAMES + 1] {
        let name = candidate_name(&long, attempt)?;
        assert!(
            name.len() <= MAX_NAME_BYTES && name.ends_with(").tar"),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn offers_larger_than_free_space_are_refused_without_a_file() -> io::Result<()> {
    let scratch = Scratch::new("full")?;
    let error = Staged::create(&scratch.0, "big.bin", u64::MAX / 2, [0; 32]).err();
    assert_eq!(error.map(|e| e.kind()), Some(io::ErrorKind::StorageFull));
    assert!(scratch.entries()?.is_empty());
    Ok(())
}

#[test]
fn staging_is_preallocated_bounded_and_removed_on_drop() -> io::Result<()> {
    let scratch = Scratch::new("drop")?;
    let stage = Staged::create(&scratch.0, "a.bin", 4096, [0; 32])?;
    let entries = scratch.entries()?;
    let [part] = entries.as_slice() else {
        return Err(io::Error::other(format!("{entries:?}")));
    };
    assert!(part.starts_with(".llts-") && part.ends_with(".part"));
    assert_eq!(fs::metadata(scratch.0.join(part))?.len(), 4096);
    assert!(stage.store(4000, &[0; 97]).is_err());
    assert!(stage.load(u64::MAX, 2).is_err());
    drop(stage);
    assert!(scratch.entries()?.is_empty());
    Ok(())
}

#[test]
fn publication_never_replaces_and_survives_many_collisions() -> io::Result<()> {
    let scratch = Scratch::new("collide")?;
    fs::write(scratch.0.join("a.txt"), b"keep")?;
    for attempt in 1..=NUMBERED_NAMES {
        fs::write(scratch.0.join(candidate_name("a.txt", attempt)?), b"keep")?;
    }
    let published = received(&scratch, "a.txt", b"new")?;
    assert_eq!(fs::read(&published)?, b"new");
    assert_eq!(fs::read(scratch.0.join("a.txt"))?, b"keep");
    let entries = scratch.entries()?;
    assert_eq!(entries.len(), NUMBERED_NAMES as usize + 2);
    assert!(entries.iter().all(|name| !name.starts_with('.')));
    Ok(())
}

#[test]
fn snapshots_are_anonymous_and_immutable() -> io::Result<()> {
    let scratch = Scratch::new("snapshot")?;
    let receive = scratch.0.join("received");
    let source = scratch.0.join("source.bin");
    let original: Vec<u8> = (0..=u8::MAX).cycle().take(300_000).collect();
    fs::write(&source, &original)?;
    let snapshot = Staged::snapshot(&receive, &source, || false)?;
    fs::write(&source, vec![7; original.len()])?;
    assert_eq!(snapshot.len, original.len() as u64);
    assert_eq!(&*snapshot.load(0, 300_000)?, original.as_slice());
    let layout = ChunkLayout::for_len(snapshot.len).map_err(io::Error::other)?;
    assert_eq!(snapshot.digests.len(), layout.count() as usize);
    assert_eq!(
        snapshot.root,
        fold_root(&snapshot.digests, &layout).map_err(io::Error::other)?
    );
    assert!(snapshot.store(0, b"tamper").is_err());
    assert_eq!(
        snapshot.publish(|| true).err().map(|e| e.kind()),
        Some(io::ErrorKind::Unsupported)
    );
    assert_eq!(scratch.entries()?, ["received", "source.bin"]);
    assert!(fs::read_dir(&receive)?.next().is_none());
    Ok(())
}

#[test]
fn special_sources_are_refused_before_open() -> io::Result<()> {
    let scratch = Scratch::new("special")?;
    let fifo = scratch.0.join("pipe");
    let path = CString::new(fifo.as_os_str().as_encoded_bytes())?;
    // SAFETY: the path is NUL-terminated.
    check(unsafe { libc::mkfifo(path.as_ptr(), 0o600) })?;
    fs::write(scratch.0.join("target"), b"x")?;
    std::os::unix::fs::symlink(scratch.0.join("target"), scratch.0.join("link"))?;
    let started = Instant::now();
    for source in ["pipe", "link", ".", "missing"] {
        assert!(
            Staged::snapshot(&scratch.0, &scratch.0.join(source), || false).is_err(),
            "{source}"
        );
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[test]
fn cleanup_preserves_live_recent_and_unrelated_files() -> io::Result<()> {
    let scratch = Scratch::new("cleanup")?;
    let live = Staged::create(&scratch.0, "live", 16, [0; 32])?;
    let old = std::time::SystemTime::now() - Duration::from_secs(7200);
    live.file.set_modified(old)?;
    for name in [".llts-0123456789abcdef.part", ".llts-backup.part"] {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(scratch.0.join(name))?;
        file.set_modified(old)?;
    }
    let recent = ".llts-1123456789abcdef.part";
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(scratch.0.join(recent))?;
    std::os::unix::fs::symlink(
        scratch.0.join(recent),
        scratch.0.join(".llts-2123456789abcdef.part"),
    )?;
    cleanup_staging(&scratch.0);
    assert_eq!(scratch.entries()?.len(), 4);
    assert!(!scratch.0.join(".llts-0123456789abcdef.part").exists());
    let path = live.publish(|| true)?;
    assert_eq!(fs::metadata(path)?.len(), 16);
    Ok(())
}

#[test]
fn cancellation_after_sync_blocks_publication_and_snapshot_cancellation_stops_reads()
-> io::Result<()> {
    let scratch = Scratch::new("abort")?;
    let stage = Staged::create(&scratch.0, "stop", 16, [0; 32])?;
    assert_eq!(
        stage.publish(|| false).err().map(|error| error.kind()),
        Some(io::ErrorKind::Interrupted)
    );
    assert!(!scratch.0.join("stop").exists());
    let path = scratch.0.join("source");
    File::create(&path)?.set_len(32 << 20)?;
    let count = std::cell::Cell::new(0);
    let result = Staged::snapshot(&scratch.0, &path, || {
        count.set(count.get() + 1);
        count.get() > 2
    });
    assert_eq!(
        result.err().map(|error| error.kind()),
        Some(io::ErrorKind::Interrupted)
    );
    assert_eq!(count.get(), 3);
    Ok(())
}

#[test]
fn only_the_winner_of_cancel_and_publish_notifies_the_receiver() -> io::Result<()> {
    use crate::multipath::{FileEvent, receipt::Receipt};
    use llts_signaling::device::DeviceId;
    for cancel_first in [false, true] {
        let scratch = Scratch::new("receipt")?;
        let stage = Staged::create(&scratch.0, "file", 16, [0; 32])?;
        let (send, events) = std::sync::mpsc::channel();
        let receipt = Receipt::new(
            stage.name.clone(),
            DeviceId([5; 32]),
            Arc::new(move |_, event| {
                let _ = send.send(event);
            }),
        );
        if cancel_first {
            assert!(receipt.cancel("cancelled".into()));
            assert!(!receipt.publish(&stage));
            assert!(
                matches!(events.try_recv(), Ok(FileEvent::ReceiveFailed {id,..}) if id == receipt.id)
            );
        } else {
            assert!(receipt.publish(&stage));
            assert!(!receipt.cancel("cancelled".into()));
            assert!(
                matches!(events.try_recv(), Ok(FileEvent::Received {id,..}) if id == receipt.id)
            );
        }
        drop(stage);
        assert!(events.try_recv().is_err());
        assert_eq!(scratch.entries()?.len(), usize::from(!cancel_first));
    }
    Ok(())
}
