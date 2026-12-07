use chacha20poly1305::Nonce;

/// `counter:u64 LE ‖ 0:u32`. The key is unique per lane and direction, so the counter alone
/// makes the nonce unique.
pub(crate) fn lane_nonce(counter: u64) -> Nonce {
    let [a, b, c, d, e, f, g, h] = counter.to_le_bytes();
    Nonce::from([a, b, c, d, e, f, g, h, 0, 0, 0, 0])
}

/// Rebuilds a 64-bit counter from its low 32 bits, choosing the value nearest `highest`.
pub(crate) const fn extend_counter(highest: u64, low: u32) -> u64 {
    const SPAN: u64 = 1 << 32;
    let candidate = (highest & !(SPAN - 1)) | low as u64;
    if candidate.saturating_add(SPAN / 2) < highest && candidate <= u64::MAX - SPAN {
        candidate + SPAN
    } else if candidate > highest.saturating_add(SPAN / 2) && candidate >= SPAN {
        candidate - SPAN
    } else {
        candidate
    }
}
