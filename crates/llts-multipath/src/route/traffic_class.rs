use llts_wire::StreamClass;
use llts_wire::packet::{PacketHeader, PacketKind};

use crate::MultipathError;

/// What a frame carries, which fixes its priority on a lane and how its lane is chosen.
///
/// Declared from most to least urgent, and the byte values follow the same order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TrafficClass {
    /// Session control, feedback, NACKs, probes, and this layer's own control messages.
    Control = 0,
    /// Pointer and key events.
    Input = 1,
    Audio = 2,
    Video = 3,
    /// llts reliable application data: messages, clipboard, notifications, small blobs.
    Data = 4,
    /// Slices of bulk objects: files and large blobs.
    Bulk = 5,
}

impl TrafficClass {
    pub const COUNT: usize = 6;

    pub const fn from_byte(byte: u8) -> Result<Self, MultipathError> {
        match byte {
            0 => Ok(Self::Control),
            1 => Ok(Self::Input),
            2 => Ok(Self::Audio),
            3 => Ok(Self::Video),
            4 => Ok(Self::Data),
            5 => Ok(Self::Bulk),
            other => Err(MultipathError::UnknownTrafficClass(other)),
        }
    }

    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    pub const fn index(self) -> usize {
        self as usize
    }

    /// The class of one plaintext llts datagram, read from its header.
    ///
    /// Media and repair go by their stream, so video parity rides with its video. NACKs,
    /// feedback, probes and handshakes are small and gate everything else, so they are control,
    /// whichever stream they name.
    pub fn of_llts_datagram(datagram: &[u8]) -> Result<Self, MultipathError> {
        let (header, _) =
            PacketHeader::read_from(datagram).map_err(|_| MultipathError::Truncated {
                needed: PacketHeader::ENCODED_LEN,
                available: datagram.len(),
            })?;
        Ok(match (header.kind, header.stream.class()) {
            (PacketKind::Media | PacketKind::Repair | PacketKind::Control, Some(class)) => {
                Self::of_stream(class)
            }
            _ => Self::Control,
        })
    }

    const fn of_stream(class: StreamClass) -> Self {
        match class {
            StreamClass::Control => Self::Control,
            StreamClass::Input => Self::Input,
            StreamClass::Audio => Self::Audio,
            StreamClass::Video => Self::Video,
            StreamClass::Data => Self::Data,
        }
    }
}
