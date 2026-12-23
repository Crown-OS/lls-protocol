use super::{
    Command, Duration, Harness, Ipv4Addr, NodeCommand, PATIENCE, device, mpsc, text, thread,
};
use super::{Topic, encode_document};
use llts_node::multipath::medium::LaneProfile;
use llts_transport::pairing::QrOffer;
use std::net::UdpSocket;
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[test]
fn a_native_lane_outlives_the_udp_deadline() -> Result<(), Box<dyn std::error::Error>> {
    outage("total", false)
}

#[test]
fn a_one_way_udp_outage_recovers_without_repairing() -> Result<(), Box<dyn std::error::Error>> {
    outage("one-way", true)
}

fn outage(label: &str, one_way: bool) -> Result<(), Box<dyn std::error::Error>> {
    let laptop = Harness::start(&format!("{label}-laptop")).ok_or("laptop unavailable")?;
    let phone = Harness::start(&format!("{label}-phone")).ok_or("phone unavailable")?;
    let id = |side: &Harness| {
        side.wait_for("ready", |_| true)
            .and_then(|event| text(&event, "deviceId"))
    };
    let laptop_id = device(id(&laptop).as_deref());
    let phone_id = device(id(&phone).as_deref());
    laptop.send(Command::Node(NodeCommand::BeginPairing { duration: None }));
    let uri = laptop
        .wait_for("pairingOffer", |_| true)
        .and_then(|event| text(&event, "uri"))
        .ok_or("no QR")?;
    let mut offer = QrOffer::parse(&uri, 0)?;
    let destination = *offer.addresses.first().ok_or("no address")?;
    let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    relay.set_read_timeout(Some(Duration::from_millis(50)))?;
    offer.addresses = vec![relay.local_addr()?];
    let (stop, run) = mpsc::channel::<()>();
    let outage = Arc::new(AtomicBool::new(false));
    let blocked = Arc::clone(&outage);
    let proxy = thread::spawn(move || {
        let mut phone_address = None;
        let mut packet = [0; 4096];
        while matches!(run.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            let Ok((count, source)) = relay.recv_from(&mut packet) else {
                continue;
            };
            if blocked.load(Ordering::Acquire) && (!one_way || source == destination) {
                continue;
            }
            if source != destination {
                phone_address = Some(source);
            }
            if let Some(other) = phone_address {
                let address = if source == destination {
                    other
                } else {
                    destination
                };
                let _ = relay.send_to(packet.split_at(count).0, address);
            }
        }
        relay
    });
    phone.send(Command::Node(NodeCommand::PairWithQr {
        uri: offer.to_uri()?,
    }));
    let (left, right) = UnixStream::pair()?;
    let disconnect = left.try_clone()?;
    for (side, peer, stream) in [(&laptop, phone_id, left), (&phone, laptop_id, right)] {
        side.wait_for("deviceConnected", |event| {
            event.get("connected").and_then(serde_json::Value::as_bool) == Some(true)
        })
        .ok_or("pairing failed")?;
        let deadline = std::time::Instant::now() + PATIENCE;
        loop {
            let (outcome, result) = mpsc::sync_channel(1);
            side.send(Command::OpenLane {
                peer,
                profile: LaneProfile::USB_ACCESSORY,
                stream: stream.try_clone()?,
                outcome,
            });
            if result.recv_timeout(PATIENCE)?.is_ok() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
    outage.store(true, Ordering::Release);
    // Stay offline past the five-second peer timeout.
    thread::sleep(Duration::from_secs(7));
    check_control(&laptop, &phone, 58)?;
    let path = laptop.directory.join("after-outage");
    std::fs::write(&path, b"only the native lane remains")?;
    let (outcome, result) = mpsc::sync_channel(1);
    laptop.send(Command::SendFile {
        peer: phone_id,
        path,
        outcome,
    });
    assert_ne!(result.recv_timeout(PATIENCE)??, 0);
    let received = phone
        .wait_for("fileReceived", |_| true)
        .and_then(|event| text(&event, "path"))
        .ok_or("no received file")?;
    assert_eq!(std::fs::read(received)?, b"only the native lane remains");
    outage.store(false, Ordering::Release);
    thread::sleep(Duration::from_secs(3));
    disconnect.shutdown(std::net::Shutdown::Both)?;
    check_control(&laptop, &phone, 59)?;
    stop.send(())?;
    proxy.join().map_err(|_| "proxy failed")?;
    Ok(())
}

fn check_control(
    laptop: &Harness,
    phone: &Harness,
    percent: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    let battery = format!(r#"{{"percent":{percent},"charging":true,"time_to_empty_min":null}}"#);
    let document = encode_document(Topic::Battery, &battery).map_err(|_| "bad battery state")?;
    laptop.send(Command::PublishState {
        topic: Topic::Battery,
        document,
    });
    phone
        .wait_for("remoteState", |event| {
            text(event, "topic").as_deref() == Some("Battery")
                && event
                    .pointer("/state/percent")
                    .and_then(serde_json::Value::as_u64)
                    == Some(u64::from(percent))
        })
        .ok_or("no state update")?;
    Ok(())
}
