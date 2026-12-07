use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::aead::{AeadInOut, KeyInit};

use super::nonce::{extend_counter, lane_nonce};
use super::{LaneKey, ReplayWindow, SessionTag};
use crate::MultipathError;
use crate::medium::Delivery;
use crate::wire::{FrameHeader, FrameKind, LaneId, TAG_LEN};

#[derive(Debug)]
enum Counter {
    /// The next counter the lane must deliver.
    Ordered { next: u64 },
    /// Datagrams name their counter; each is accepted once.
    Datagram { window: ReplayWindow },
}

/// Opens the frames one lane receives.
pub struct LaneOpener {
    cipher: ChaCha20Poly1305,
    lane: LaneId,
    counter: Counter,
}

impl core::fmt::Debug for LaneOpener {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("LaneOpener")
            .field("lane", &self.lane)
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

impl LaneOpener {
    pub fn new(key: &LaneKey, lane: LaneId, delivery: Delivery) -> Self {
        let counter = match delivery {
            Delivery::Ordered => Counter::Ordered { next: 0 },
            Delivery::Datagram => Counter::Datagram {
                window: ReplayWindow::new(),
            },
        };
        Self {
            cipher: ChaCha20Poly1305::new(key.as_bytes().into()),
            lane,
            counter,
        }
    }

    /// Authenticates and decrypts a whole frame in place, returning its header and plaintext.
    pub fn open<'a>(
        &mut self,
        frame: &'a mut [u8],
    ) -> Result<(FrameHeader, &'a [u8]), MultipathError> {
        let header = FrameHeader::parse(frame)?;
        self.check_lane(header)?;
        let counter = self.admit(header)?;
        let frame_len = frame.len();
        let (header_bytes, rest) =
            frame
                .split_at_mut_checked(FrameHeader::LEN)
                .ok_or(MultipathError::Truncated {
                    needed: FrameHeader::LEN,
                    available: frame_len,
                })?;
        if rest.len() != header.body_len() + TAG_LEN {
            return Err(MultipathError::Truncated {
                needed: header.frame_len(),
                available: frame_len,
            });
        }
        let (body, tag) = rest.split_at_mut(header.body_len());
        let tag: [u8; TAG_LEN] = (&*tag)
            .try_into()
            .map_err(|_| MultipathError::NotAuthentic)?;
        let aad: &[u8] = header_bytes;
        let opened = match header.kind() {
            FrameKind::Hello => self.cipher.decrypt_inout_detached(
                &lane_nonce(counter),
                &[aad, &*body].concat(),
                InOutBuf::from(&mut [][..]),
                &tag.into(),
            ),
            _ => self.cipher.decrypt_inout_detached(
                &lane_nonce(counter),
                aad,
                InOutBuf::from(&mut *body),
                &tag.into(),
            ),
        };
        opened.map_err(|_| MultipathError::NotAuthentic)?;
        self.commit(counter);
        Ok((header, body))
    }

    /// Opens the lane's hello and checks that it names `expected`.
    pub fn open_hello(
        &mut self,
        frame: &mut [u8],
        expected: &SessionTag,
    ) -> Result<(), MultipathError> {
        if FrameHeader::parse(frame)?.kind() != FrameKind::Hello {
            return Err(MultipathError::HelloRequired(self.lane));
        }
        let (_, tag) = self.open(frame)?;
        if tag == expected {
            Ok(())
        } else {
            Err(MultipathError::ForeignSession)
        }
    }

    /// Reads the session tag a hello names, before any key is chosen, so a runtime can find the
    /// session a fresh connection belongs to.
    pub fn peek_hello(frame: &[u8]) -> Result<(LaneId, SessionTag), MultipathError> {
        let header = FrameHeader::parse(frame)?;
        if header.kind() != FrameKind::Hello {
            return Err(MultipathError::HelloRequired(header.lane()));
        }
        let tag = frame
            .get(FrameHeader::LEN..FrameHeader::LEN + 8)
            .and_then(|bytes| SessionTag::try_from(bytes).ok())
            .ok_or(MultipathError::Truncated {
                needed: FrameHeader::LEN + 8,
                available: frame.len(),
            })?;
        Ok((header.lane(), tag))
    }

    fn check_lane(&self, header: FrameHeader) -> Result<(), MultipathError> {
        if header.lane() == self.lane && header.kind().is_sealed() {
            Ok(())
        } else {
            Err(MultipathError::NotAuthentic)
        }
    }

    fn admit(&self, header: FrameHeader) -> Result<u64, MultipathError> {
        match &self.counter {
            Counter::Ordered { next } => {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "the header carries the low 32 bits of the counter by design"
                )]
                let expected = *next as u32;
                if expected == header.sequence() {
                    Ok(*next)
                } else {
                    Err(MultipathError::SequenceDesync {
                        lane: self.lane,
                        expected,
                        received: header.sequence(),
                    })
                }
            }
            Counter::Datagram { window } => {
                let counter = extend_counter(window.highest(), header.sequence());
                if window.admits(counter) {
                    Ok(counter)
                } else {
                    Err(MultipathError::Replayed {
                        lane: self.lane,
                        counter,
                    })
                }
            }
        }
    }

    fn commit(&mut self, counter: u64) {
        match &mut self.counter {
            Counter::Ordered { next } => *next = counter.saturating_add(1),
            Counter::Datagram { window } => window.record(counter),
        }
    }
}
