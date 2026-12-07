use bitflags::bitflags;

use crate::medium::Medium;

/// The radio or bus a lane contends for.
///
/// Lanes in one group share airtime, so the scheduler gives bulk work to only the fastest lane
/// of each group. That stops Wi-Fi Direct from taking airtime from infrastructure Wi-Fi on the
/// same chip, and Bluetooth from taking it from 2.4 GHz Wi-Fi on a combo chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RadioGroup {
    WifiChipset,
    BluetoothChipset,
    Usb,
    /// Never contends: tests and the bench.
    Loopback,
}

/// What a lane promises about the frames it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Delivery {
    /// Every frame arrives once, in order, or the lane fails: TCP, a USB bulk pipe, RFCOMM,
    /// an L2CAP channel. The nonce counter runs implicitly and bulk chunks may use the lane.
    Ordered,
    /// Frames can be lost or reordered: UDP. Each frame names its counter and the receiver
    /// keeps a replay window. Only packets that bring their own recovery go here.
    Datagram,
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct LaneFlags: u8 {
        const CONTROL_CAPABLE = 1 << 0;
        const BULK_CAPABLE = 1 << 1;
        /// The user may pay for these bytes, so bulk work avoids the lane.
        const METERED = 1 << 2;
    }
}

/// The largest frame a stream lane carries: a slice of up to 64 KiB with its headers and tag,
/// with room for a control message that holds object metadata.
pub const MAX_STREAM_FRAME_LEN: usize = 128 * 1024;

/// What to expect from a lane before anything has been measured.
///
/// The rate and round-trip hints are priors only. Each lane's estimator replaces them as soon as
/// data flows, and a lane gets one chunk at a time until a delivery has measured it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneProfile {
    pub medium: Medium,
    pub radio_group: RadioGroup,
    pub delivery: Delivery,
    /// Largest whole frame the lane carries, header and tag included.
    pub max_frame_len: usize,
    pub bandwidth_hint_kbps: u32,
    pub rtt_hint_micros: u32,
    pub flags: LaneFlags,
}

const CONTROL_AND_BULK: LaneFlags = LaneFlags::CONTROL_CAPABLE.union(LaneFlags::BULK_CAPABLE);

impl LaneProfile {
    pub const LOOPBACK: Self = Self {
        medium: Medium::Loopback,
        radio_group: RadioGroup::Loopback,
        delivery: Delivery::Ordered,
        max_frame_len: MAX_STREAM_FRAME_LEN,
        bandwidth_hint_kbps: 8_000_000,
        rtt_hint_micros: 10,
        flags: CONTROL_AND_BULK,
    };

    /// TCP over the LAN: the bulk lane for Wi-Fi.
    pub const WIFI_STREAM: Self = Self {
        medium: Medium::WifiInfra,
        radio_group: RadioGroup::WifiChipset,
        delivery: Delivery::Ordered,
        max_frame_len: MAX_STREAM_FRAME_LEN,
        bandwidth_hint_kbps: 400_000,
        rtt_hint_micros: 4_000,
        flags: CONTROL_AND_BULK,
    };

    /// UDP over the LAN: the llts media path. No head-of-line blocking, so input, audio and
    /// video prefer it, but it carries no bulk chunks: one lost datagram would cost a whole
    /// chunk.
    pub const WIFI_DATAGRAM: Self = Self {
        medium: Medium::WifiInfra,
        radio_group: RadioGroup::WifiChipset,
        delivery: Delivery::Datagram,
        max_frame_len: 1_472,
        bandwidth_hint_kbps: 400_000,
        rtt_hint_micros: 3_000,
        flags: LaneFlags::CONTROL_CAPABLE,
    };

    pub const WIFI_DIRECT_STREAM: Self = Self {
        medium: Medium::WifiDirect,
        radio_group: RadioGroup::WifiChipset,
        delivery: Delivery::Ordered,
        max_frame_len: MAX_STREAM_FRAME_LEN,
        bandwidth_hint_kbps: 240_000,
        rtt_hint_micros: 6_000,
        flags: CONTROL_AND_BULK,
    };

    /// Android Open Accessory bulk endpoints. CRC and hardware retry underneath, sub-millisecond
    /// latency, and usually a phone that is charging.
    pub const USB_ACCESSORY: Self = Self {
        medium: Medium::UsbAccessory,
        radio_group: RadioGroup::Usb,
        delivery: Delivery::Ordered,
        max_frame_len: MAX_STREAM_FRAME_LEN,
        bandwidth_hint_kbps: 280_000,
        rtt_hint_micros: 500,
        flags: CONTROL_AND_BULK,
    };

    /// Slow, and still worth a share: the scheduler gives it work only while it would finish
    /// before the fast lanes run out.
    pub const BLUETOOTH_RFCOMM: Self = Self {
        medium: Medium::BluetoothClassic,
        radio_group: RadioGroup::BluetoothChipset,
        delivery: Delivery::Ordered,
        max_frame_len: MAX_STREAM_FRAME_LEN,
        bandwidth_hint_kbps: 1_600,
        rtt_hint_micros: 30_000,
        flags: CONTROL_AND_BULK,
    };

    pub const BLUETOOTH_L2CAP: Self = Self {
        medium: Medium::BluetoothL2cap,
        radio_group: RadioGroup::BluetoothChipset,
        delivery: Delivery::Ordered,
        max_frame_len: MAX_STREAM_FRAME_LEN,
        bandwidth_hint_kbps: 1_200,
        rtt_hint_micros: 20_000,
        flags: CONTROL_AND_BULK,
    };

    /// Control only: a GATT characteristic carries a few hundred bytes at a time.
    pub const BLUETOOTH_LE: Self = Self {
        medium: Medium::BluetoothLe,
        radio_group: RadioGroup::BluetoothChipset,
        delivery: Delivery::Ordered,
        max_frame_len: 4 * 1024,
        bandwidth_hint_kbps: 400,
        rtt_hint_micros: 60_000,
        flags: LaneFlags::CONTROL_CAPABLE,
    };

    pub const fn carries_bulk(&self) -> bool {
        self.flags.contains(LaneFlags::BULK_CAPABLE)
            && !self.flags.contains(LaneFlags::METERED)
            && matches!(self.delivery, Delivery::Ordered)
    }

    pub const fn carries_control(&self) -> bool {
        self.flags.contains(LaneFlags::CONTROL_CAPABLE)
    }

    pub const fn is_ordered(&self) -> bool {
        matches!(self.delivery, Delivery::Ordered)
    }

    /// Whether two lanes share airtime.
    pub fn contends_with(&self, other: &Self) -> bool {
        self.radio_group != RadioGroup::Loopback && self.radio_group == other.radio_group
    }
}
