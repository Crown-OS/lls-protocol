#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{LaneIdAllocator, LaneProfile, Medium, bring_up_order};
use crate::MultipathError;
use crate::wire::LaneId;

#[test]
fn medium_bytes_match_ffsp() {
    for (medium, byte) in [
        (Medium::Loopback, 1),
        (Medium::WifiInfra, 2),
        (Medium::WifiDirect, 3),
        (Medium::UsbAccessory, 4),
        (Medium::BluetoothLe, 5),
        (Medium::BluetoothClassic, 6),
    ] {
        assert_eq!(medium.as_byte(), byte);
        assert_eq!(Medium::from_byte(byte).unwrap(), medium);
    }
}

#[test]
fn the_allocator_never_reissues() {
    let mut allocator = LaneIdAllocator::new();
    assert_eq!(allocator.allocate().unwrap(), LaneId::FIRST);
    allocator.adopt(LaneId::new(5)).unwrap();
    assert_eq!(allocator.allocate().unwrap(), LaneId::new(6));
    assert!(matches!(
        allocator.adopt(LaneId::new(5)),
        Err(MultipathError::LaneAlreadyIssued(_))
    ));
}

#[test]
fn a_datagram_lane_never_carries_bulk() {
    assert!(!LaneProfile::WIFI_DATAGRAM.carries_bulk());
    assert!(LaneProfile::WIFI_STREAM.carries_bulk());
    assert!(LaneProfile::WIFI_STREAM.contends_with(&LaneProfile::WIFI_DIRECT_STREAM));
    assert!(!LaneProfile::LOOPBACK.contends_with(&LaneProfile::LOOPBACK));
}

#[test]
fn bluetooth_comes_up_first() {
    assert_eq!(
        bring_up_order(&[
            Medium::WifiInfra,
            Medium::UsbAccessory,
            Medium::BluetoothClassic
        ]),
        vec![
            Medium::BluetoothClassic,
            Medium::UsbAccessory,
            Medium::WifiInfra
        ]
    );
}
