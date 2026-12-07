//! Conversions between bytes, kilobits per second and microseconds, in integers.

/// Microseconds a lane at `kbps` needs to carry `bytes`.
pub(crate) const fn drain_micros(bytes: u64, kbps: u32) -> u64 {
    let kbps = if kbps == 0 { 1 } else { kbps };
    bytes.saturating_mul(8_000) / kbps as u64
}

/// The rate at which `bytes` crossed in `elapsed_micros`.
pub(crate) fn kbps_of(bytes: u64, elapsed_micros: u64) -> Option<u32> {
    if elapsed_micros == 0 {
        return None;
    }
    Some(u32::try_from(bytes.saturating_mul(8_000) / elapsed_micros).unwrap_or(u32::MAX))
}

/// Bytes a lane at `kbps` carries in `micros`.
pub(crate) const fn bytes_in(kbps: u32, micros: u64) -> u64 {
    (kbps as u64).saturating_mul(micros) / 8_000
}
