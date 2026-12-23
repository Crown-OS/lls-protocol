use super::readiness::{wait, wake};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use llts_multipath::crypto::{Role, SessionTag};
use llts_multipath::medium::LaneProfile;
use llts_multipath::session::{MultipathSession, Output};
use llts_signaling::device::DeviceId;
use socket2::Socket;

use super::Connection;
use super::files::{ACTIVE_FILES, FileEvent, Files};
use super::radio::{Pressure, Radio};
use super::storage::Staged;
use super::transfer::Transfer;

pub(super) type Notify = Arc<dyn Fn(DeviceId, FileEvent) + Send + Sync>;

enum Command {
    Disk(llts_multipath::object::ObjectId, super::disk::Completion),
    Attach(Socket, LaneProfile),
    Snapshot(u64, Transfer, Box<Staged>),
    Dial(io::Result<TcpStream>),
    Address(SocketAddr),
    Radio(Pressure),
    Cancel(u32),
    Advertise(u8),
}

/// Only authenticated connections set ready. The application may fall back to
/// the legacy protocol until the peer demonstrates multipath support.
#[derive(Debug)]
pub(super) struct Peer {
    id: DeviceId,
    pub tag: SessionTag,
    pub role: Role,
    pub address: SocketAddr,
    commands: SyncSender<Command>,
    wake: Arc<UnixDatagram>,
    ready: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    access: Arc<AtomicU64>,
    snapshots: SyncSender<(u64, Transfer)>,
    sample_after: Instant,
    last_pressure: Pressure,
    pub endpoint: Arc<super::endpoint::Endpoint>,
    outstanding: Vec<(u32, std::sync::Weak<AtomicBool>)>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        wake(&self.wake);
    }
}

impl Peer {
    pub(super) fn start(
        id: DeviceId,
        address: SocketAddr,
        session: MultipathSession,
        backup: Option<UnixDatagram>,
        directory: PathBuf,
        notify: Notify,
    ) -> io::Result<Self> {
        let (commands, queue) = sync_channel(16);
        let (sender, receiver) = UnixDatagram::pair()?;
        sender.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        let wake_sender = Arc::new(sender);
        let ready = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let access = Arc::new(AtomicU64::new(0));
        let (snapshots, jobs) = sync_channel::<(u64, Transfer)>(ACTIVE_FILES);
        let signal = Arc::clone(&wake_sender);
        let sender = commands.clone();
        let permitted = Arc::clone(&access);
        let closing = Arc::clone(&stopped);
        let staging = directory.clone();
        thread::Builder::new()
            .name("llts-snapshot".into())
            .spawn(move || {
                super::storage::cleanup_staging(&staging);
                while let Ok((generation, mut transfer)) = jobs.recv() {
                    if closing.load(Ordering::Acquire) {
                        break;
                    }
                    if generation != permitted.load(Ordering::Acquire) || transfer.cancelled() {
                        continue;
                    }
                    transfer.progress(
                        0,
                        std::fs::symlink_metadata(&transfer.source).map_or(0, |m| m.len()),
                    );
                    match Staged::snapshot(&staging, &transfer.source, || {
                        transfer.cancelled()
                            || generation != permitted.load(Ordering::Acquire)
                            || closing.load(Ordering::Acquire)
                    }) {
                        Ok(stage) => {
                            if sender
                                .send(Command::Snapshot(generation, transfer, Box::new(stage)))
                                .is_err()
                            {
                                break;
                            }
                            wake(&signal);
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => transfer.finish(Err(error.to_string())),
                    }
                }
            })?;
        let handle = Self {
            id,
            access: Arc::clone(&access),
            tag: session.session_tag(),
            role: session.role(),
            address,
            commands: commands.clone(),
            wake: Arc::clone(&wake_sender),
            ready: Arc::clone(&ready),
            stopped: Arc::clone(&stopped),
            snapshots,
            sample_after: Instant::now(),
            last_pressure: Pressure::Idle,
            endpoint: Arc::default(),
            outstanding: Vec::new(),
        };
        let sender = commands.clone();
        let signal = Arc::clone(&wake_sender);
        let (disk, publisher) = super::disk::start(move |object, result| {
            let active = sender.send(Command::Disk(object, result)).is_ok();
            wake(&signal);
            active
        })?;
        let mut worker = Worker {
            id,
            session,
            backup,
            files: Files::new(directory, disk, publisher, id, Arc::clone(&notify)),
            notify,
            connections: Vec::new(),
            ready,
            commands,
            wake: wake_sender,
            address,
            endpoint: Arc::clone(&handle.endpoint),
            radio: Radio::default(),
            backoff: 1_000_000,
            dialing: false,
            retry_at: 0,
        };
        thread::Builder::new()
            .name("llts-files".into())
            .spawn(move || {
                if let Err(e) = worker.run(&queue, &stopped, &access, &receiver) {
                    worker.ready.store(false, Ordering::Release);
                    (worker.notify)(id, FileEvent::Failed(e.to_string()));
                }
            })?;
        Ok(handle)
    }

    pub(super) fn enabled(&self) -> bool {
        self.access.load(Ordering::Acquire).is_multiple_of(2)
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        if enabled != self.enabled() {
            self.ready.store(false, Ordering::Release);
            self.access.fetch_add(1, Ordering::AcqRel);
            wake(&self.wake);
        }
    }

    pub(super) fn update_address(&mut self, address: SocketAddr) {
        if self.address != address && self.commands.try_send(Command::Address(address)).is_ok() {
            self.address = address;
            wake(&self.wake);
        }
    }

    pub(super) fn share_radio(&mut self, metrics: Option<llts_core::session::PathMetrics>) {
        let now = Instant::now();
        if now < self.sample_after {
            return;
        }
        self.sample_after = now + Duration::from_millis(100);
        let pressure = Pressure::sample(metrics);
        if (pressure != Pressure::Idle || pressure != self.last_pressure)
            && self.commands.try_send(Command::Radio(pressure)).is_ok()
        {
            self.last_pressure = pressure;
            wake(&self.wake);
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.enabled() && self.ready.load(Ordering::Acquire)
    }

    pub(super) fn attach(&self, socket: Socket, profile: LaneProfile) -> io::Result<()> {
        if !self.enabled() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        socket.set_nonblocking(true)?;
        self.commands
            .try_send(Command::Attach(socket, profile))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        wake(&self.wake);
        Ok(())
    }

    pub(super) fn send(&mut self, path: PathBuf, notify: Notify) -> io::Result<u32> {
        if !self.ready() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.outstanding
            .retain(|(_, token)| token.strong_count() > 0);
        if self.outstanding.len() >= ACTIVE_FILES {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let transfer = Transfer::new(path, self.id, notify);
        let id = transfer.id;
        let token = Arc::downgrade(&transfer.cancel);
        if let Err(error) = self
            .snapshots
            .try_send((self.access.load(Ordering::Acquire), transfer))
        {
            let (std::sync::mpsc::TrySendError::Full((_, transfer))
            | std::sync::mpsc::TrySendError::Disconnected((_, transfer))) = error;
            transfer.reject();
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.outstanding.push((id, token));
        Ok(id)
    }

    pub(super) fn advertise(&self, psm: u8) {
        if self.ready() && self.commands.try_send(Command::Advertise(psm)).is_ok() {
            wake(&self.wake);
        }
    }

    pub(super) fn cancel(&self, id: u32) -> io::Result<()> {
        if let Some((_, token)) = self.outstanding.iter().find(|(key, _)| *key == id)
            && let Some(cancel) = token.upgrade()
        {
            cancel.store(true, Ordering::Release);
        } else {
            self.commands
                .try_send(Command::Cancel(id))
                .map_err(|_| io::ErrorKind::WouldBlock)?;
        }
        wake(&self.wake);
        Ok(())
    }
}

fn tune_tcp(stream: TcpStream) -> io::Result<Socket> {
    stream.set_nonblocking(true)?;
    stream.set_nodelay(true)?;
    let socket = Socket::from(stream);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = socket.set_tcp_notsent_lowat(32768);
    Ok(socket)
}

pub(super) fn accept_tcp(peer: &Peer, stream: TcpStream) -> io::Result<()> {
    peer.attach(tune_tcp(stream)?, LaneProfile::WIFI_STREAM)
}

struct Worker {
    id: DeviceId,
    address: SocketAddr,
    session: MultipathSession,
    backup: Option<UnixDatagram>,
    files: Files,
    notify: Notify,
    connections: Vec<Connection<Socket>>,
    ready: Arc<AtomicBool>,
    commands: SyncSender<Command>,
    wake: Arc<UnixDatagram>,
    dialing: bool,
    retry_at: u64,
    backoff: u64,
    endpoint: Arc<super::endpoint::Endpoint>,
    radio: Radio,
}

impl Worker {
    fn run(
        &mut self,
        queue: &Receiver<Command>,
        stopped: &AtomicBool,
        access: &AtomicU64,
        signal: &UnixDatagram,
    ) -> io::Result<()> {
        let mut generation = 0;
        let origin = Instant::now();
        let mut delay = Duration::ZERO;
        while !stopped.load(Ordering::Acquire) {
            let mut command = queue.recv_timeout(Duration::ZERO);
            if !delay.is_zero() && matches!(command, Err(RecvTimeoutError::Timeout)) {
                wait(signal, self.backup.as_ref(), &self.connections, delay)?;
                command = queue.recv_timeout(Duration::ZERO);
            }
            delay = Duration::ZERO;
            if stopped.load(Ordering::Acquire) {
                break;
            }
            let current = access.load(Ordering::Acquire);
            if current != generation {
                self.connections.clear();
                self.ready.store(false, Ordering::Release);
                self.endpoint.receive(&super::endpoint::advertisement(0));
                self.session.revoke();
                if self.files.abort() {
                    (self.notify)(
                        self.id,
                        FileEvent::Failed("File sharing was disabled".into()),
                    );
                }
                self.retry_at = 0;
                self.backoff = 1_000_000;
                generation = current;
            }
            if let Ok(Command::Address(address)) = command {
                self.address = address;
                self.retry_at = 0;
                continue;
            }
            if let Some(backup) = &self.backup {
                let mut bytes = [0; 4096];
                for _ in 0..32 {
                    let Ok(count) = backup.recv(&mut bytes) else {
                        break;
                    };
                    if generation.is_multiple_of(2) {
                        self.session.send_backup_control(bytes.split_at(count).0);
                    }
                }
            }
            if !generation.is_multiple_of(2) {
                self.dialing = false;
                delay = Duration::from_secs(60);
                continue;
            }
            let now = u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX);
            match command {
                Ok(Command::Disk(object, result)) => {
                    if let Err(error) = self.files.complete(&mut self.session, object, result, now)
                    {
                        log::warn!("File completion: {error}");
                    }
                }
                Ok(Command::Advertise(psm)) => {
                    let _ = self.session.send_packet(
                        llts_multipath::route::TrafficClass::Control,
                        &super::endpoint::advertisement(psm),
                        now,
                    );
                }
                Ok(Command::Radio(pressure)) => self.radio.apply(&mut self.session, pressure),
                Ok(Command::Cancel(id)) => self.files.cancel_receive(&mut self.session, id, now),
                Ok(Command::Attach(socket, profile)) => self.attach(socket, profile, now),
                Ok(Command::Dial(result)) => {
                    self.dialing = false;
                    self.retry_at = now.saturating_add(self.backoff);
                    self.backoff = if result.is_ok() {
                        1_000_000
                    } else {
                        (self.backoff * 2).min(60_000_000)
                    };
                    if let Ok(socket) = result.and_then(tune_tcp) {
                        self.attach(socket, LaneProfile::WIFI_STREAM, now);
                    }
                }
                Ok(Command::Snapshot(epoch, transfer, file)) => {
                    if epoch != generation || transfer.cancelled() {
                        continue;
                    }
                    self.files.offer(&mut self.session, *file, transfer, now);
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Ok(Command::Address(_)) | Err(RecvTimeoutError::Timeout) => {}
            }
            self.files.cancel_requested(&mut self.session, now);
            if let Err(error) = self.dial(now) {
                self.dialing = false;
                self.retry_at = now.saturating_add(3_000_000);
                log::warn!("File lane dial: {error}");
            }
            let mut progress = false;
            self.connections.retain_mut(|connection| {
                match connection.service(&mut self.session, now) {
                    Ok(worked) => {
                        progress |= worked;
                        true
                    }
                    Err(_) => {
                        connection.detach(&mut self.session);
                        false
                    }
                }
            });
            self.ready.store(
                self.connections.iter().any(|c| c.lane().is_some()),
                Ordering::Release,
            );
            if self
                .session
                .next_timeout()
                .is_some_and(|deadline| deadline <= now)
            {
                if let Err(error) = self.session.handle_timeout(now) {
                    log::warn!("File timeout: {error}");
                }
                progress = true;
            }
            while !stopped.load(Ordering::Acquire)
                && access.load(Ordering::Acquire) == generation
                && let Some(output) = self.session.poll_output()
            {
                if matches!(output, Output::LaneAuthenticated(_)) {
                    self.session.set_wifi_bulk_limit(self.radio.limit);
                }
                if matches!(
                    output,
                    Output::LaneAuthenticated(_) | Output::ObjectFinished { .. }
                ) {
                    log::info!(
                        "LLTS file lanes for {}: {:?}",
                        self.id,
                        self.session.lane_reports()
                    );
                }
                if let Output::Packet {
                    class: llts_multipath::route::TrafficClass::Control,
                    bytes,
                    ..
                } = output
                {
                    if !self.endpoint.receive(&bytes)
                        && let Some(backup) = &self.backup
                        && bytes.len() <= 4096
                    {
                        let _ = backup.send(&bytes);
                    }
                } else if let Output::PeerClosingLane(lane) = output {
                    self.connections.retain(|c| c.lane() != Some(lane));
                    self.session.detach_lane(lane);
                } else {
                    if let Err(error) = self.files.dispatch(&mut self.session, output, now) {
                        log::warn!("File operation: {error}");
                    }
                }
                progress = true;
            }
            if !progress {
                let mut deadline = self.session.next_timeout().unwrap_or(u64::MAX);
                if self.session.role() == Role::Initiator
                    && !self.dialing
                    && !self
                        .connections
                        .iter()
                        .any(|connection| connection.profile() == LaneProfile::WIFI_STREAM)
                {
                    deadline = deadline.min(self.retry_at);
                }
                delay = Duration::from_micros(deadline.saturating_sub(now).clamp(100, 5_000_000));
            }
        }
        Ok(())
    }

    fn attach(&mut self, socket: Socket, profile: LaneProfile, now: u64) {
        if self.connections.len() < 12
            && let Ok(connection) = Connection::new(socket, profile, &mut self.session, now)
        {
            self.connections.push(connection);
        }
    }

    fn dial(&mut self, now: u64) -> io::Result<()> {
        if self.session.role() != Role::Initiator
            || self.dialing
            || now < self.retry_at
            || self
                .connections
                .iter()
                .any(|c| c.profile() == LaneProfile::WIFI_STREAM)
        {
            return Ok(());
        }
        let address = self.address;
        let sender = self.commands.clone();
        let signal = Arc::clone(&self.wake);
        self.dialing = true;
        thread::Builder::new()
            .name("llts-dial".into())
            .spawn(move || {
                let _ = sender.send(Command::Dial(TcpStream::connect_timeout(
                    &address,
                    Duration::from_secs(3),
                )));
                wake(&signal);
            })?;
        Ok(())
    }
}
