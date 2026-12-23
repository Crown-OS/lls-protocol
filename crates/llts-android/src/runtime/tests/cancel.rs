use super::{
    Command, Duration, Harness, Instant, NodeCommand, PATIENCE, device, mpsc, paired, text, thread,
};
use llts_signaling::device::{DeviceId, Feature};
use std::path::Path;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn send(sender: &Harness, peer: DeviceId, source: &Path) -> Result<u32> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let (outcome, result) = mpsc::sync_channel(1);
        sender.send(Command::SendFile {
            peer,
            path: source.to_owned(),
            outcome,
        });
        let id = result.recv_timeout(PATIENCE)??;
        if id != 0 {
            return Ok(id);
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn two_sends_of_the_identical_path_have_independent_cancellation() -> Result<()> {
    let (sender, receiver, _, peer) = paired("duplicate-a", "duplicate-b");
    let peer = device(peer.as_deref());
    let path = sender.directory.join("same.bin");
    std::fs::File::create(&path)?.set_len(8 << 20)?;
    let first = send(&sender, peer, &path)?;
    let second = send(&sender, peer, &path)?;
    assert_ne!(first, second);
    sender.send(Command::CancelFile { peer, id: first });
    let failed = sender
        .wait_for("fileFailed", |e| e["transferId"] == first)
        .ok_or("cancel missing")?;
    assert_eq!(
        text(&failed, "reason").as_deref(),
        Some("Transfer cancelled")
    );
    sender
        .wait_for("fileSent", |e| e["transferId"] == second)
        .ok_or("second send missing")?;
    let received = receiver
        .wait_for("fileReceived", |_| true)
        .ok_or("no receipt")?;
    assert_eq!(
        std::fs::metadata(text(&received, "path").ok_or("no file")?)?.len(),
        8 << 20
    );
    Ok(())
}

#[test]
fn receiver_revocation_and_cancel_stop_the_sender() -> Result<()> {
    let (sender, receiver, from, to) = paired("revoke-a", "revoke-b");
    let from = device(from.as_deref());
    let to = device(to.as_deref());
    let path = sender.directory.join("inflight.bin");
    std::fs::File::create(&path)?.set_len(32 << 20)?;
    let feature = |enabled| {
        receiver.send(Command::Node(NodeCommand::SetFeature {
            peer: from,
            feature: Feature::Files,
            enabled,
        }))
    };
    for revoke in [false, true] {
        let id = send(&sender, to, &path)?;
        let progress = receiver
            .wait_for("fileReceiving", |_| true)
            .ok_or("no progress")?;
        let receive_id = u32::try_from(
            progress
                .get("transferId")
                .and_then(serde_json::Value::as_u64)
                .ok_or("no id")?,
        )?;
        let start = Instant::now();
        if revoke {
            feature(false);
        } else {
            receiver.send(Command::CancelFile {
                peer: from,
                id: receive_id,
            });
        }
        sender
            .wait_for("fileFailed", |e| e["transferId"] == id)
            .ok_or("sender left waiting")?;
        assert!(start.elapsed() < Duration::from_secs(4));
        receiver
            .wait_for("fileFailed", |e| e["transferId"] == receive_id)
            .ok_or("receiver left waiting")?;
        if revoke {
            feature(true);
        }
    }
    std::fs::write(&path, b"new")?;
    let final_id = send(&sender, to, &path)?;
    sender
        .wait_for("fileSent", |e| e["transferId"] == final_id)
        .ok_or("no receipt after re-enable")?;
    let folder = receiver.directory.join("llts/received");
    assert_eq!(std::fs::read(folder.join("inflight.bin"))?, b"new");
    assert_eq!(std::fs::read_dir(folder)?.count(), 1);
    Ok(())
}
