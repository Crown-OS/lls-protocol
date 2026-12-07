use crate::medium::Medium;

/// The order in which to bring mediums up when nothing is arranged yet.
///
/// Bluetooth needs no network setup and no cable, only a pairing that already exists, so it is
/// the one medium that can come up unattended. Once it carries control frames, the others are
/// arranged over it: this end sends its address for Wi-Fi, and asks the phone to become a USB
/// accessory. A cable that is already plugged in comes next, and then the network.
pub fn bring_up_order(available: &[Medium]) -> Vec<Medium> {
    let rank = |medium: &Medium| match medium {
        Medium::BluetoothClassic | Medium::BluetoothL2cap | Medium::BluetoothLe => 0,
        Medium::UsbAccessory => 1,
        Medium::WifiInfra => 2,
        Medium::WifiDirect => 3,
        Medium::Loopback => 4,
    };
    let mut order = available.to_vec();
    order.sort_by_key(|medium| (rank(medium), *medium));
    order.dedup();
    order
}
