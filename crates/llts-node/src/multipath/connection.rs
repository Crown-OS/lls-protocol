use std::io::{self, Read, Write};

use llts_multipath::crypto::Role;
use llts_multipath::medium::LaneProfile;
use llts_multipath::session::{LaneChallenge, LaneProof, MultipathSession};
use llts_multipath::wire::{FrameHeader, LaneId};

#[derive(Debug)]
enum State {
    Waiting,
    Challenge(LaneChallenge),
    Proof(LaneProof),
    Attached,
}

/// A nonblocking duplex byte stream. Only this writer may pull sealed frames
/// from its lane. Partial sends retain the exact remaining ciphertext.
#[derive(Debug)]
pub struct Connection<S> {
    stream: S,
    profile: LaneProfile,
    state: State,
    lane: LaneId,
    input: Vec<u8>,
    received: usize,
    output: Vec<u8>,
    written: usize,
    flushing: bool,
    last_read: u64,
}

impl<S: Read + Write> Connection<S> {
    pub fn new(
        stream: S,
        profile: LaneProfile,
        session: &mut MultipathSession,
        now: u64,
    ) -> io::Result<Self> {
        if !profile.is_ordered() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut connection = Self {
            stream,
            profile,
            state: State::Waiting,
            lane: LaneId::FIRST,
            input: vec![0; 32],
            received: 0,
            output: Vec::new(),
            written: 0,
            flushing: false,
            last_read: now,
        };
        if session.role() == Role::Initiator {
            connection.lane = session.allocate_lane().map_err(io::Error::other)?;
            let challenge = session
                .challenge_lane(connection.lane, profile)
                .map_err(io::Error::other)?;
            connection.output.extend_from_slice(challenge.bytes());
            connection.state = State::Challenge(challenge);
        }
        Ok(connection)
    }

    pub(super) fn detach(&self, session: &mut MultipathSession) {
        if let Some(lane) = self.lane() {
            session.detach_lane(lane);
        } else {
            session.abandon_candidate(self.lane);
        }
    }

    pub const fn lane(&self) -> Option<LaneId> {
        if matches!(self.state, State::Attached) {
            Some(self.lane)
        } else {
            None
        }
    }

    pub const fn wants_write(&self) -> bool {
        self.written < self.output.len() || self.flushing
    }

    pub(super) fn descriptor(&self) -> std::os::fd::RawFd
    where
        S: std::os::fd::AsRawFd,
    {
        self.stream.as_raw_fd()
    }

    pub const fn profile(&self) -> LaneProfile {
        self.profile
    }

    /// Service one bounded turn. On error the caller must drop the stream and
    /// detach its lane, if authentication completed.
    pub fn service(&mut self, session: &mut MultipathSession, now: u64) -> io::Result<bool> {
        let idle = now.saturating_sub(self.last_read);
        if idle
            > if self.lane().is_some() {
                20_000_000
            } else {
                5_000_000
            }
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut progress = false;
        for _ in 0..32 {
            let mut worked = false;
            if !self.wants_write() && self.lane().is_some() {
                self.output = session
                    .poll_transmit(self.lane, now)
                    .map_err(io::Error::other)?
                    .unwrap_or_default();
                self.written = 0;
            }
            if self.written < self.output.len() {
                let (_, remaining) = self.output.split_at(self.written);
                match self.stream.write(remaining) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(count) => {
                        self.written += count;
                        self.flushing = self.written == self.output.len();
                        worked = true;
                    }
                    Err(error) if temporary(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            if self.flushing {
                match self.stream.flush() {
                    Ok(()) => {
                        self.flushing = false;
                        worked = true;
                    }
                    Err(error) if temporary(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            if self.lane().is_some() || !self.wants_write() {
                let (_, room) = self.input.split_at_mut(self.received);
                match self.stream.read(room) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(count) => {
                        if self.lane().is_some() {
                            self.last_read = now;
                        }
                        self.received += count;
                        worked = true;
                        if self.received == self.input.len() {
                            self.consume(session, now)?;
                        }
                    }
                    Err(error) if temporary(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            if !worked {
                break;
            }
            progress = true;
        }
        Ok(progress)
    }

    fn consume(&mut self, session: &mut MultipathSession, now: u64) -> io::Result<()> {
        if self.lane().is_some() {
            if self.received == FrameHeader::LEN {
                let header = FrameHeader::parse(&self.input).map_err(io::Error::other)?;
                if !header.kind().is_sealed() || header.frame_len() > self.profile.max_frame_len {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.input.resize(header.frame_len(), 0);
                return Ok(());
            }
            match session.receive_frame(self.lane, &mut self.input, now) {
                Ok(())
                | Err(
                    llts_multipath::MultipathError::Backpressure
                    | llts_multipath::MultipathError::UnknownObject(_),
                ) => {}
                Err(error) => return Err(io::Error::other(error)),
            }
            self.last_read = now;
            self.input.resize(FrameHeader::LEN, 0);
        } else {
            let record: &[u8; 32] = self.input.as_slice().try_into().map_err(io::Error::other)?;
            self.output.clear();
            self.written = 0;
            let state = std::mem::replace(&mut self.state, State::Waiting);
            match state {
                State::Waiting | State::Challenge(_) => {
                    let challenge = if let State::Challenge(challenge) = state {
                        challenge
                    } else {
                        let (tag, lane) = LaneChallenge::identify(record);
                        if tag != session.session_tag() {
                            return Err(io::ErrorKind::PermissionDenied.into());
                        }
                        self.lane = lane;
                        let challenge = session
                            .challenge_lane(lane, self.profile)
                            .map_err(io::Error::other)?;
                        self.output.extend_from_slice(challenge.bytes());
                        challenge
                    };
                    let proof = session
                        .prove_lane(challenge, record)
                        .map_err(io::Error::other)?;
                    if session.role() == Role::Responder {
                        self.output.extend_from_slice(proof.bytes());
                    }
                    self.state = State::Proof(proof);
                }
                State::Proof(proof) => {
                    let response = *proof.bytes();
                    session
                        .attach_lane(proof, record, now)
                        .map_err(io::Error::other)?;
                    if session.role() == Role::Initiator {
                        self.output.extend_from_slice(&response);
                    }
                    self.state = State::Attached;
                    self.last_read = now;
                    self.input.resize(FrameHeader::LEN, 0);
                }
                State::Attached => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        self.received = 0;
        Ok(())
    }
}

fn temporary(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}
