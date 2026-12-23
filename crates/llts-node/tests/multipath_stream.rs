#![cfg(unix)]
use llts_multipath::crypto::{Role, SessionSecret};
use llts_multipath::medium::LaneProfile;
use llts_multipath::route::TrafficClass;
use llts_multipath::session::{MultipathSession, Output, SessionConfig};
use llts_node::multipath::Connection;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;

struct SlowStream {
    socket: UnixStream,
    blocked: bool,
}

impl Read for SlowStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let (prefix, _) = buffer.split_at_mut(buffer.len().min(7));
        self.socket.read(prefix)
    }
}

impl Write for SlowStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.blocked = !self.blocked;
        if self.blocked {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.socket.write(buffer.split_at(buffer.len().min(11)).0)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

#[test]
fn stream_resumes_short_writes_without_resealing() -> Result<(), Box<dyn std::error::Error>> {
    let (a, b) = UnixStream::pair()?;
    let make = |socket: UnixStream, role| -> io::Result<_> {
        socket.set_nonblocking(true)?;
        let mut session = MultipathSession::new(SessionConfig {
            role,
            secret: SessionSecret::from_bytes([47; 32]),
            tuning: Default::default(),
        });
        let connection = Connection::new(
            SlowStream {
                socket,
                blocked: false,
            },
            LaneProfile::USB_ACCESSORY,
            &mut session,
            0,
        )?;
        Ok((session, connection))
    };
    let (mut left, mut sender) = make(a, Role::Initiator)?;
    let (mut right, mut receiver) = make(b, Role::Responder)?;
    let mut sent = false;
    let mut arrived = Vec::new();
    for tick in 0..5000 {
        sender.service(&mut left, tick)?;
        receiver.service(&mut right, tick)?;
        if sender.lane().is_some() && !sent {
            for value in 0..10 {
                left.send_packet(TrafficClass::Data, &[value; 4096], tick)?;
            }
            sent = true;
        }
        while let Some(output) = right.poll_output() {
            if let Output::Packet { bytes, .. } = output {
                arrived.push(bytes);
            }
        }
        if arrived.len() == 10 {
            break;
        }
    }
    assert_eq!(arrived, (0..10).map(|v| vec![v; 4096]).collect::<Vec<_>>());
    Ok(())
}
