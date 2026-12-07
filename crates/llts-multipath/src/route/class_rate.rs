use crate::util::rate::kbps_of;

/// How fast one traffic class is being sent, so the router does not pin video to a lane that
/// cannot carry it.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClassRate {
    window_started_micros: u64,
    window_bytes: u64,
    kbps: u32,
}

impl ClassRate {
    const WINDOW_MICROS: u64 = 100_000;

    pub fn record(&mut self, bytes: usize, now_micros: u64) {
        self.window_bytes = self.window_bytes.saturating_add(bytes as u64);
        let elapsed = now_micros.saturating_sub(self.window_started_micros);
        if elapsed >= Self::WINDOW_MICROS {
            if let Some(sample) = kbps_of(self.window_bytes, elapsed) {
                self.kbps = if self.kbps == 0 {
                    sample
                } else {
                    let blended = (u64::from(sample) + 3 * u64::from(self.kbps)) / 4;
                    u32::try_from(blended).unwrap_or(u32::MAX)
                };
            }
            self.window_started_micros = now_micros;
            self.window_bytes = 0;
        }
    }

    pub const fn kbps(&self) -> u32 {
        self.kbps
    }
}
