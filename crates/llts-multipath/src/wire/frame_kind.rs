use crate::MultipathError;

/// What a lane frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    /// The first frame each end sends on a lane: the session tag in the clear, and a tag that
    /// proves the sender holds the lane key.
    Hello = 1,
    /// One handshake message, in the clear, for a session whose first lane is not UDP.
    Handshake = 2,
    /// One llts packet, routed by its traffic class.
    Packet = 3,
    /// Part of one chunk of a bulk object.
    Slice = 4,
    /// A [`ControlMessage`](crate::control::ControlMessage) of this layer.
    Control = 5,
}

impl FrameKind {
    pub const fn from_byte(byte: u8) -> Result<Self, MultipathError> {
        match byte {
            1 => Ok(Self::Hello),
            2 => Ok(Self::Handshake),
            3 => Ok(Self::Packet),
            4 => Ok(Self::Slice),
            5 => Ok(Self::Control),
            other => Err(MultipathError::UnknownFrameKind(other)),
        }
    }

    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    /// Whether the frame ends in an AEAD tag. A handshake message establishes the keys, so it
    /// cannot be sealed by them.
    pub const fn is_sealed(self) -> bool {
        !matches!(self, Self::Handshake)
    }
}
