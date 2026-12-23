//! An authenticated control frame advertises the current dynamic LE listener.
//! LLTS datagrams always have a header and cannot be two bytes long.
use std::sync::Mutex;
use std::time::{Duration, Instant};

const L2CAP: u8 = b'L';
const LEASE: Duration = Duration::from_secs(8);

pub(super) const fn advertisement(psm: u8) -> [u8; 2] {
    [L2CAP, psm]
}

#[derive(Debug, Default)]
pub(super) struct Endpoint(Mutex<Option<(Instant, u8)>>);

impl Endpoint {
    pub(super) fn receive(&self, bytes: &[u8]) -> bool {
        let [L2CAP, psm] = bytes else { return false };
        *self.0.lock().unwrap_or_else(|err| err.into_inner()) =
            (*psm >= 0x80).then(|| (Instant::now(), *psm));
        true
    }

    pub(super) fn current(&self) -> Option<u16> {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .filter(|(received, _)| received.elapsed() < LEASE)
            .map(|(_, psm)| u16::from(psm))
    }
}

#[test]
fn listener_updates_expire_and_do_not_capture_parent_control() {
    let endpoint = Endpoint::default();
    assert!(endpoint.receive(&advertisement(137)));
    assert!(!endpoint.receive(&[1]));
    assert!(!endpoint.receive(&[L2CAP, 0, 1]));
    assert_eq!(endpoint.current(), Some(137));
    assert!(endpoint.receive(&advertisement(255)));
    assert_eq!(endpoint.current(), Some(255));
    assert!(endpoint.receive(&advertisement(0)));
    assert_eq!(endpoint.current(), None);
    let expired = Endpoint(Mutex::new(Some((Instant::now() - LEASE, 140))));
    assert_eq!(expired.current(), None);
}
