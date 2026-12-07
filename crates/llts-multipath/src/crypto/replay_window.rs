const WORD_BITS: u64 = 64;
const WORDS: usize = 16;
const TOTAL_BITS: u64 = WORD_BITS * WORDS as u64;

/// Remembers which of the last 960 counters a datagram lane accepted, so each is accepted once.
///
/// A ring of bits cleared a word at a time as the window slides, the layout WireGuard and
/// `llts-transport` use. One word is slack, so clearing ahead never erases a live bit.
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    highest: u64,
    seen_any: bool,
    bits: [u64; WORDS],
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayWindow {
    pub const DEPTH: u64 = TOTAL_BITS - WORD_BITS;

    pub const fn new() -> Self {
        Self {
            highest: 0,
            seen_any: false,
            bits: [0; WORDS],
        }
    }

    pub const fn highest(&self) -> u64 {
        self.highest
    }

    pub fn admits(&self, counter: u64) -> bool {
        if !self.seen_any || counter > self.highest {
            return true;
        }
        if counter.saturating_add(Self::DEPTH) < self.highest {
            return false;
        }
        let (word, mask) = Self::locate(counter);
        self.bits.get(word).is_some_and(|bits| bits & mask == 0)
    }

    pub fn record(&mut self, counter: u64) {
        if !self.seen_any || counter > self.highest {
            let current_word = self.highest / WORD_BITS;
            let advance = (counter / WORD_BITS)
                .saturating_sub(current_word)
                .min(WORDS as u64);
            for step in 1..=advance {
                if let Some(bits) = self.bits.get_mut(Self::word_index(current_word + step)) {
                    *bits = 0;
                }
            }
            self.highest = counter;
            self.seen_any = true;
        }
        let (word, mask) = Self::locate(counter);
        if let Some(bits) = self.bits.get_mut(word) {
            *bits |= mask;
        }
    }

    const fn locate(counter: u64) -> (usize, u64) {
        (
            Self::word_index(counter / WORD_BITS),
            1 << (counter % WORD_BITS),
        )
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "the modulus keeps the index below WORDS"
    )]
    const fn word_index(word: u64) -> usize {
        (word % WORDS as u64) as usize
    }
}
