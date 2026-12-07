use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::wire::LaneId;

const LANE_KEY_CONTEXT: &str = "crownos.llts.multipath.v1 lane key";
const SESSION_TAG_CONTEXT: &str = "crownos.llts.multipath.v1 session tag";

/// Which end of the session a key seals for.
///
/// Each direction has its own key, so the two ends never share a nonce counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// The end that allocates lane identifiers.
    Initiator,
    Responder,
}

impl Role {
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Initiator => 1,
            Self::Responder => 2,
        }
    }

    pub const fn peer(self) -> Self {
        match self {
            Self::Initiator => Self::Responder,
            Self::Responder => Self::Initiator,
        }
    }
}

/// A public name for a session, sent in the clear in each lane hello.
///
/// It lets a runtime find the session a new connection belongs to before any key is used. It is
/// derived one way from the secret, so it reveals nothing about the keys.
pub type SessionTag = [u8; 8];

/// The key that seals one lane in one direction.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct LaneKey([u8; 32]);

impl LaneKey {
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl core::fmt::Debug for LaneKey {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("LaneKey(redacted)")
    }
}

/// The secret a completed handshake leaves for this session.
///
/// It must be fresh for each session, from the Noise split of a handshake that just ran. A
/// long-term pairing secret must never be used here: lane identifiers restart at
/// [`LaneId::FIRST`] in each session, so a reused secret would reuse every nonce.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SessionSecret([u8; 32]);

impl SessionSecret {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// A distinct key for each lane and direction.
    pub fn lane_key(&self, sender: Role, lane: LaneId) -> LaneKey {
        let mut hasher = blake3::Hasher::new_derive_key(LANE_KEY_CONTEXT);
        hasher.update(&self.0);
        hasher.update(&[sender.as_byte()]);
        hasher.update(&lane.as_u16().to_le_bytes());
        LaneKey(*hasher.finalize().as_bytes())
    }

    pub fn session_tag(&self) -> SessionTag {
        let mut hasher = blake3::Hasher::new_derive_key(SESSION_TAG_CONTEXT);
        hasher.update(&self.0);
        let mut tag = [0; 8];
        hasher.finalize_xof().fill(&mut tag);
        tag
    }
}

impl core::fmt::Debug for SessionSecret {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SessionSecret(redacted)")
    }
}
