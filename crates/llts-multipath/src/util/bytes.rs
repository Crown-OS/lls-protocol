//! Little-endian field access that returns `None` instead of panicking at a short buffer.

pub(crate) fn read_u16_le(source: &[u8], at: usize) -> Option<u16> {
    source
        .get(at..at.checked_add(2)?)?
        .try_into()
        .ok()
        .map(u16::from_le_bytes)
}

pub(crate) fn read_u32_le(source: &[u8], at: usize) -> Option<u32> {
    source
        .get(at..at.checked_add(4)?)?
        .try_into()
        .ok()
        .map(u32::from_le_bytes)
}

pub(crate) fn read_u24_le(source: &[u8], at: usize) -> Option<u32> {
    let [low, mid, high]: [u8; 3] = source.get(at..at.checked_add(3)?)?.try_into().ok()?;
    Some(u32::from_le_bytes([low, mid, high, 0]))
}

pub(crate) const fn u24_le(value: u32) -> [u8; 3] {
    let [low, mid, high, _] = value.to_le_bytes();
    [low, mid, high]
}
