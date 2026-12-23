use super::MultipathSession;
use crate::MultipathError;
use crate::crypto::{Role, SessionSecret, SessionTag};
use crate::medium::LaneProfile;
use crate::wire::LaneId;

/// One per candidate connection. Exchange these records before reserving a
/// session slot. The Noise initiator sends its record first on any medium.
#[derive(Debug)]
pub struct LaneChallenge {
    lane: LaneId,
    profile: LaneProfile,
    bytes: [u8; 32],
}

/// Pending proof for one connection. A failed attempt consumes no lane slot.
pub struct LaneProof {
    lane: LaneId,
    profile: LaneProfile,
    transcript: [u8; 64],
    response: [u8; 32],
}

impl core::fmt::Debug for LaneProof {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LaneProof")
            .field("lane", &self.lane)
            .finish_non_exhaustive()
    }
}

impl LaneChallenge {
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// A routing hint only. Authentication happens in `attach_lane`.
    pub const fn identify(bytes: &[u8; 32]) -> (SessionTag, LaneId) {
        let (tag, rest) = bytes.split_at(8);
        let mut session_tag = [0; 8];
        session_tag.copy_from_slice(tag);
        let [low, high, ..] = rest else {
            unreachable!()
        };
        (session_tag, LaneId::new(u16::from_le_bytes([*low, *high])))
    }
}

impl LaneProof {
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.response
    }
}

impl MultipathSession {
    /// Allocate directly when the new connection itself carries the invitation.
    /// This also works when the last established lane has gone away.
    pub fn allocate_lane(&mut self) -> Result<LaneId, MultipathError> {
        if self.role != Role::Initiator {
            return Err(MultipathError::NotInitiator);
        }
        self.allocator.allocate()
    }

    /// Release an uncommitted id when the initiator never sent a proof.
    pub fn abandon_candidate(&mut self, lane: LaneId) {
        if self.role == Role::Initiator
            && !self.retired.contains(&lane)
            && !self.lanes.contains_key(&lane)
        {
            self.allocator.release_unused(lane);
        }
    }

    pub fn challenge_lane(
        &self,
        lane: LaneId,
        profile: LaneProfile,
    ) -> Result<LaneChallenge, MultipathError> {
        if lane.as_u16() == 0 || (self.role == Role::Initiator && !self.allocator.was_issued(lane))
        {
            return Err(MultipathError::UnknownLane(lane));
        }
        if self.retired.contains(&lane) {
            return Err(MultipathError::LaneRetired(lane));
        }
        if self.lanes.contains_key(&lane) {
            return Err(MultipathError::LaneAlreadyIssued(lane));
        }
        if self.lanes.len() >= 16 {
            return Err(MultipathError::Backpressure);
        }
        if !(128..=crate::medium::MAX_STREAM_FRAME_LEN).contains(&profile.max_frame_len) {
            return Err(MultipathError::InvalidProfile);
        }
        let mut bytes = [0; 32];
        let (tag, rest) = bytes.split_at_mut(8);
        tag.copy_from_slice(&self.tag);
        let (id, rest) = rest.split_at_mut(2);
        id.copy_from_slice(&lane.as_u16().to_le_bytes());
        let (protocol, rest) = rest.split_at_mut(3);
        protocol.copy_from_slice(&[
            3,
            self.role.as_byte() | (u8::from(profile.is_ordered()) << 7),
            profile.medium.as_byte(),
        ]);
        let (limit, nonce) = rest.split_at_mut(3);
        let length =
            u32::try_from(profile.max_frame_len).map_err(|_| MultipathError::InvalidProfile)?;
        limit.copy_from_slice(length.to_le_bytes().split_at(3).0);
        getrandom::fill(nonce)?;
        Ok(LaneChallenge {
            lane,
            profile,
            bytes,
        })
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "a challenge is consumed once"
    )]
    pub fn prove_lane(
        &self,
        local: LaneChallenge,
        peer: &[u8; 32],
    ) -> Result<LaneProof, MultipathError> {
        let (prefix, rest) = peer.split_at(10);
        let (protocol, rest) = rest.split_at(3);
        let [a, b, c, ..] = rest else {
            return Err(MultipathError::InvalidProfile);
        };
        let peer_limit = u32::from_le_bytes([*a, *b, *c, 0]) as usize;
        if !(128..=crate::medium::MAX_STREAM_FRAME_LEN).contains(&peer_limit) {
            return Err(MultipathError::InvalidProfile);
        }
        let (expected, _) = local.bytes.split_at(10);
        if prefix != expected
            || protocol
                != [
                    3,
                    self.role.peer().as_byte() | (u8::from(local.profile.is_ordered()) << 7),
                    local.profile.medium.as_byte(),
                ]
        {
            return Err(MultipathError::NotAuthentic);
        }
        let (first, second) = match self.role {
            Role::Initiator => (&local.bytes, peer),
            Role::Responder => (peer, &local.bytes),
        };
        let mut transcript = [0; 64];
        let (left, right) = transcript.split_at_mut(32);
        left.copy_from_slice(first);
        right.copy_from_slice(second);
        let response = self.lane_proof(self.role, local.lane, &transcript).into();
        Ok(LaneProof {
            lane: local.lane,
            profile: LaneProfile {
                max_frame_len: local.profile.max_frame_len.min(peer_limit),
                ..local.profile
            },
            transcript,
            response,
        })
    }

    fn lane_proof(&self, sender: Role, lane: LaneId, transcript: &[u8; 64]) -> blake3::Hash {
        let key = self.secret.lane_key(sender, lane);
        blake3::keyed_hash(key.as_bytes(), transcript)
    }

    /// Commit the slot only after checking the reply to our fresh challenge.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "a candidate can only be committed once"
    )]
    pub fn attach_lane(
        &mut self,
        proof: LaneProof,
        reply: &[u8; 32],
        now_micros: u64,
    ) -> Result<(), MultipathError> {
        let LaneProof {
            lane,
            profile,
            transcript,
            ..
        } = proof;
        if self.lane_proof(self.role.peer(), lane, &transcript) != blake3::Hash::from(*reply) {
            return Err(MultipathError::NotAuthentic);
        }
        if self.lanes.len() >= 16 {
            return Err(MultipathError::Backpressure);
        }
        if !(128..=crate::medium::MAX_STREAM_FRAME_LEN).contains(&profile.max_frame_len) {
            return Err(MultipathError::InvalidProfile);
        }
        if self.role == Role::Responder && !self.allocator.was_issued(lane) {
            self.allocator.adopt(lane)?;
        }
        let mut binding = blake3::Hasher::new_derive_key("crownos.llts.multipath.v2 lane traffic");
        binding.update(self.secret.lane_key(Role::Initiator, lane).as_bytes());
        binding.update(self.secret.lane_key(Role::Responder, lane).as_bytes());
        binding.update(&transcript);
        let keys = SessionSecret::from_bytes(binding.finalize().into());
        self.install_lane(lane, profile, &keys, now_micros)
    }
}
