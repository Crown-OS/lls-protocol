//! Only authenticated ordered lanes carry these messages. A one-byte heartbeat
//! is separate from UDP probes so that their replay and path measurements stay independent.
use std::io;
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

use llts_core::clock::Instant;
use llts_wire::packet::{PacketHeader, PacketKind};

use super::connection::Connection;

#[derive(Debug)]
pub(super) struct Backup {
    pub(super) socket: UnixDatagram,
    last_udp: Instant,
    requested: Option<Instant>,
}

const SILENCE: Duration = Duration::from_millis(1500);
const REQUEST: u8 = 1;
const ALIVE: u8 = 0;

impl Backup {
    pub(super) fn new(now: Instant) -> io::Result<(Self, UnixDatagram)> {
        let (socket, lane) = UnixDatagram::pair()?;
        socket.set_nonblocking(true)?;
        lane.set_nonblocking(true)?;
        Ok((
            Self {
                socket,
                last_udp: now,
                requested: None,
            },
            lane,
        ))
    }

    pub(super) const fn received_udp(&mut self, now: Instant) {
        self.last_udp = now;
    }

    const fn heartbeat(&mut self, bytes: &[u8], now: Instant) -> bool {
        match bytes {
            [REQUEST] => self.requested = Some(now),
            [ALIVE] => {}
            _ => return false,
        }
        true
    }

    pub(super) fn forward(&self, kind: PacketKind, sealed: &[u8], now: Instant) {
        let silent = now.saturating_elapsed_since(self.last_udp) >= SILENCE;
        if !silent
            && !self
                .requested
                .is_some_and(|last| now.saturating_elapsed_since(last) < SILENCE)
        {
            return;
        }
        match kind {
            PacketKind::Control => {
                let _ = self.socket.send(sealed);
            }
            PacketKind::Probe => {
                let _ = self.socket.send(&[if silent { REQUEST } else { ALIVE }]);
            }
            _ => {}
        }
    }
}

impl Connection {
    pub(super) fn drain_backup(&mut self, now: Instant) {
        let Some(backup) = &mut self.backup else {
            return;
        };
        let mut buffer = [0; 4096];
        for _ in 0..32 {
            let Ok(count) = backup.socket.recv(&mut buffer) else {
                break;
            };
            let (bytes, _) = buffer.split_at_mut(count);
            if backup.heartbeat(bytes, now) {
                self.core.note_backup_alive(now);
                continue;
            }
            let Ok((header, _)) = PacketHeader::read_from(bytes) else {
                continue;
            };
            if header.stream.session_tag() != self.local_tag || header.kind != PacketKind::Control {
                continue;
            }
            let Ok(len) = self.keys.receiving.open(bytes, now) else {
                continue;
            };
            let _ = self.core.receive_backup_control(now, bytes.split_at(len).0);
        }
    }
}

#[test]
fn udp_recovery_ends_both_directions_of_backup() -> io::Result<()> {
    let start = Instant::from_micros(0);
    let (mut sender, outbound) = Backup::new(start)?;
    let (mut receiver, replies) = Backup::new(start)?;
    let mut buffer = [0; 64];
    let lost = start.saturating_add(SILENCE);
    sender.forward(PacketKind::Probe, b"udp probe", lost);
    let count = outbound.recv(&mut buffer)?;
    assert_eq!(buffer.split_at(count).0, &[REQUEST]);
    receiver.received_udp(lost);
    assert!(receiver.heartbeat(buffer.split_at(count).0, lost));
    receiver.forward(PacketKind::Control, b"control", lost);
    let count = replies.recv(&mut buffer)?;
    assert_eq!(buffer.split_at(count).0, b"control");
    receiver.forward(PacketKind::Probe, b"udp probe", lost);
    let count = replies.recv(&mut buffer)?;
    assert_eq!(buffer.split_at(count).0, &[ALIVE]);
    assert!(sender.heartbeat(buffer.split_at(count).0, lost));

    let restored = lost.saturating_add(SILENCE);
    for (backup, channel) in [(&mut sender, outbound), (&mut receiver, replies)] {
        backup.received_udp(restored);
        backup.forward(PacketKind::Probe, b"udp probe", restored);
        backup.forward(PacketKind::Control, b"control", restored);
        assert_eq!(
            channel.recv(&mut buffer).err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
    }
    Ok(())
}
