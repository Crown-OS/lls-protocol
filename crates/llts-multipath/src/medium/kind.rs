use core::fmt;

use serde::{Deserialize, Serialize};

use crate::MultipathError;

/// A way two devices can reach each other.
///
/// The first six byte values are the ones `ffsp-protocol` and `Medium.kt` use, so a lane record
/// written by either reads the same here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Medium {
    Loopback = 1,
    WifiInfra = 2,
    WifiDirect = 3,
    UsbAccessory = 4,
    BluetoothLe = 5,
    BluetoothClassic = 6,
    /// Bluetooth LE connection-oriented channels: several times the rate of RFCOMM on recent
    /// phones, with credit-based flow control instead of a serial-port emulation.
    BluetoothL2cap = 7,
}

impl Medium {
    pub const fn from_byte(byte: u8) -> Result<Self, MultipathError> {
        match byte {
            1 => Ok(Self::Loopback),
            2 => Ok(Self::WifiInfra),
            3 => Ok(Self::WifiDirect),
            4 => Ok(Self::UsbAccessory),
            5 => Ok(Self::BluetoothLe),
            6 => Ok(Self::BluetoothClassic),
            7 => Ok(Self::BluetoothL2cap),
            other => Err(MultipathError::UnknownMedium(other)),
        }
    }

    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

impl fmt::Display for Medium {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Loopback => "loopback",
            Self::WifiInfra => "Wi-Fi",
            Self::WifiDirect => "Wi-Fi Direct",
            Self::UsbAccessory => "USB",
            Self::BluetoothLe => "Bluetooth LE",
            Self::BluetoothClassic => "Bluetooth",
            Self::BluetoothL2cap => "Bluetooth L2CAP",
        })
    }
}
