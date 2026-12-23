use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::FileEvent;
use super::worker::{Notify, Peer, accept_tcp};
use crate::Node;
use crate::util::device::static_key;
use llts_multipath::crypto::Role;
use llts_multipath::medium::LaneProfile;
use llts_multipath::session::{LaneChallenge, Tuning};
use llts_signaling::device::{DeviceId, Feature};
use llts_transport::pairing::TrustStore;
use llts_transport::session::Driver;

/// A TCP listener on the LLTS UDP port and the approved file sessions.
pub struct FileService {
    directory: PathBuf,
    listener: TcpListener,
    pending: Vec<(Instant, TcpStream)>,
    peers: BTreeMap<DeviceId, Peer>,
    notify: Notify,
    tuning: Tuning,
}

impl std::fmt::Debug for FileService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileService")
            .field("peers", &self.peers.len())
            .finish_non_exhaustive()
    }
}

impl FileService {
    pub fn bind(
        address: SocketAddr,
        directory: PathBuf,
        notify: impl Fn(DeviceId, FileEvent) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            directory,
            listener,
            pending: Vec::new(),
            peers: BTreeMap::new(),
            notify: Arc::new(notify),
            tuning: Tuning::UNCONSTRAINED,
        })
    }

    /// Set the initial lane and ping policy for new sessions.
    pub const fn with_power_saver(mut self, enabled: bool) -> Self {
        if enabled {
            self.tuning = Tuning::ON_BATTERY;
        }
        self
    }

    pub fn ready(&self, peer: &DeviceId) -> bool {
        self.peers.get(peer).is_some_and(Peer::ready)
    }

    /// Refresh the listener every two seconds. Zero withdraws the endpoint.
    pub fn advertise_l2cap(&self, peer: &DeviceId, psm: u8) {
        if let Some(handle) = self.peers.get(peer) {
            handle.advertise(psm);
        }
    }

    pub fn l2cap_psm(&self, peer: &DeviceId) -> Option<u16> {
        self.peers
            .get(peer)
            .filter(|p| p.ready())?
            .endpoint
            .current()
    }

    pub fn send(&mut self, peer: &DeviceId, path: &Path) -> io::Result<u32> {
        let handle = self
            .peers
            .get_mut(peer)
            .ok_or(io::ErrorKind::NotConnected)?;
        handle.send(path.to_owned(), Arc::clone(&self.notify))
    }

    pub fn cancel(&self, peer: &DeviceId, id: u32) -> io::Result<()> {
        self.peers
            .get(peer)
            .ok_or(io::ErrorKind::NotConnected)?
            .cancel(id)
    }

    /// The bridge owns the other half and closes it when the medium disappears.
    pub fn attach(
        &self,
        peer: &DeviceId,
        profile: LaneProfile,
        stream: UnixStream,
    ) -> io::Result<()> {
        self.peers
            .get(peer)
            .ok_or(io::ErrorKind::NotConnected)?
            .attach(stream.into(), profile)
    }

    pub fn next_poll(&self) -> Option<Duration> {
        (!self.pending.is_empty()).then_some(Duration::from_millis(20))
    }

    pub const fn listener(&self) -> &TcpListener {
        &self.listener
    }

    pub fn update<T: TrustStore>(&mut self, driver: &mut Driver<T>, node: &Node) -> io::Result<()> {
        self.peers.retain(|id, peer| {
            let Some(device) = node.device(id) else {
                return false;
            };
            peer.set_enabled(device.available.contains(Feature::Files));
            device.connected
        });
        for device in node
            .devices()
            .filter(|device| device.connected && device.available.contains(Feature::Files))
        {
            let key = static_key(device.id);
            let Some(address) = driver.peer_address(&key) else {
                continue;
            };
            if let Some(peer) = self.peers.get_mut(&device.id) {
                peer.update_address(address);
                peer.share_radio(driver.active_path_metrics(&key));
            }
            if let Some(session) = driver.take_multipath(
                &key,
                Tuning {
                    receive_window_bytes: super::files::WINDOW_BYTES as u64,
                    ..self.tuning
                },
            ) {
                let peer = Peer::start(
                    device.id,
                    address,
                    session,
                    driver.control_backup(&key).ok(),
                    self.directory.clone(),
                    Arc::clone(&self.notify),
                )?;
                self.peers.insert(device.id, peer);
            }
        }
        self.accept()
    }

    fn accept(&mut self) -> io::Result<()> {
        for _ in 0..16 {
            match self.listener.accept() {
                Ok((stream, address)) => {
                    if self.pending.len() < 32
                        && self.peers.values().any(|p| {
                            p.enabled()
                                && p.role == Role::Responder
                                && same_host(p.address, address)
                        })
                    {
                        stream.set_nonblocking(true)?;
                        self.pending.push((Instant::now(), stream));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => continue,
                Err(e) => return Err(e),
            }
        }
        self.pending.retain(|(started, stream)| {
            if started.elapsed() > Duration::from_secs(5) {
                return false;
            }
            let mut record = [0; 32];
            match stream.peek(&mut record) {
                Ok(0) => false,
                Ok(32) => {
                    let (tag, _) = LaneChallenge::identify(&record);
                    if let Ok(source) = stream.peer_addr()
                        && let Some(peer) = self.peers.values().find(|peer| {
                            peer.enabled()
                                && peer.role == Role::Responder
                                && peer.tag == tag
                                && same_host(peer.address, source)
                        })
                        && let Ok(socket) = stream.try_clone()
                    {
                        let _ = accept_tcp(peer, socket);
                    }
                    false
                }
                Ok(_) => true,
                Err(e) => e.kind() == io::ErrorKind::WouldBlock,
            }
        });
        Ok(())
    }
}

fn same_host(left: SocketAddr, right: SocketAddr) -> bool {
    left.ip().to_canonical() == right.ip().to_canonical()
}

#[cfg(test)]
mod tests {
    use super::*;
    use llts_multipath::crypto::SessionSecret;
    use llts_multipath::session::{MultipathSession, SessionConfig};
    use std::fs;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn loopback_file_survives_a_broken_stream_and_name_collision() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "llts-test-{}",
            getrandom::u64().map_err(io::Error::other)?
        ));
        let source = dir.join("from");
        let destination = dir.join("to");
        fs::create_dir_all(&source)?;
        fs::create_dir_all(&destination)?;
        let data = vec![9; 16 * 1024 * 1024 + 5];
        let path = source.join("document");
        fs::write(&path, &data)?;
        fs::write(destination.join("document"), b"original")?;
        let (events, inbox) = mpsc::channel();
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut client = FileService::bind(address, source.clone(), |_, _| {})?;
        let mut server = FileService::bind(address, destination.clone(), move |_, event| {
            let _ = events.send(event);
        })?;
        let session = |role| {
            MultipathSession::new(SessionConfig {
                role,
                secret: SessionSecret::from_bytes([76; 32]),
                tuning: Tuning::default(),
            })
        };
        let alice = DeviceId([1; 32]);
        let bob = DeviceId([2; 32]);
        client.peers.insert(
            bob,
            Peer::start(
                bob,
                server.listener.local_addr()?,
                session(Role::Initiator),
                None,
                source,
                Arc::clone(&client.notify),
            )?,
        );
        server.peers.insert(
            alice,
            Peer::start(
                alice,
                client.listener.local_addr()?,
                session(Role::Responder),
                None,
                destination.clone(),
                Arc::clone(&server.notify),
            )?,
        );
        let start = Instant::now();
        while !client.ready(&bob) || !server.ready(&alice) {
            assert!(start.elapsed() < Duration::from_secs(5));
            server.accept()?;
            thread::sleep(Duration::from_millis(1));
        }
        for psm in [135, 177] {
            server.advertise_l2cap(&alice, psm);
            while client.l2cap_psm(&bob) != Some(u16::from(psm)) {
                assert!(start.elapsed() < Duration::from_secs(8));
                thread::sleep(Duration::from_millis(2));
            }
        }
        let (a, mut from_sender) = UnixStream::pair()?;
        let (b, mut to_receiver) = UnixStream::pair()?;
        from_sender.set_read_timeout(Some(Duration::from_secs(5)))?;
        to_receiver.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut back_reader = to_receiver.try_clone()?;
        let mut back_writer = from_sender.try_clone()?;
        let back = thread::spawn(move || std::io::copy(&mut back_reader, &mut back_writer));
        let (joined, ready) = mpsc::channel();
        let cut = thread::spawn(move || -> io::Result<u64> {
            use std::io::Read;
            let mut handshake = (&mut from_sender).take(64);
            let _ = std::io::copy(&mut handshake, &mut to_receiver)?;
            let _ = joined.send(());
            let count = std::io::copy(&mut (&mut from_sender).take(256 * 1024), &mut to_receiver)?;
            from_sender.shutdown(std::net::Shutdown::Both)?;
            to_receiver.shutdown(std::net::Shutdown::Both)?;
            Ok(count)
        });
        client.attach(&bob, LaneProfile::USB_ACCESSORY, a)?;
        server.attach(&alice, LaneProfile::USB_ACCESSORY, b)?;
        ready
            .recv_timeout(Duration::from_secs(3))
            .map_err(io::Error::other)?;
        client.send(&bob, &path)?;
        let received = loop {
            match inbox
                .recv_timeout(Duration::from_secs(6))
                .map_err(io::Error::other)?
            {
                FileEvent::Receiving { .. } => continue,
                FileEvent::Received { path, .. } => break path,
                result => return Err(io::Error::other(format!("{result:?}"))),
            }
        };
        assert_eq!(
            cut.join()
                .map_err(|_| io::Error::other("forwarder stopped"))??,
            256 * 1024
        );
        let _ = back.join();
        assert_eq!(fs::read(received)?, data);
        assert_eq!(fs::read(destination.join("document"))?, b"original");
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
