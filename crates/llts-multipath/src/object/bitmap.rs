use crate::MultipathError;

const BITS_PER_WORD: u32 = u64::BITS;
const WORDS_PER_PAGE: usize = ChunkBitmap::PAGE_BYTES / size_of::<u64>();

/// Which chunks have arrived and verified.
///
/// One bit per chunk. Persisting it, with the digests, is the whole of resume: chunks verify on
/// their own, so a restart needs no other state.
///
/// A bitmap of the largest object is 512 KiB, which no control frame can hold. It travels in
/// pages of [`ChunkBitmap::PAGE_BYTES`], and only pages that hold a chunk are sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkBitmap {
    words: Box<[u64]>,
    count: u32,
    completed: u32,
}

impl ChunkBitmap {
    /// Small enough for one control frame on every lane, Bluetooth LE included.
    pub const PAGE_BYTES: usize = 2048;

    pub fn new(count: u32) -> Self {
        Self {
            words: vec![0; count.div_ceil(BITS_PER_WORD) as usize].into_boxed_slice(),
            count,
            completed: 0,
        }
    }

    /// Records a chunk as present, returning whether this was new.
    pub fn insert(&mut self, index: u32) -> bool {
        let Some((word, mask)) = self.locate(index) else {
            return false;
        };
        let Some(slot) = self.words.get_mut(word) else {
            return false;
        };
        if *slot & mask != 0 {
            return false;
        }
        *slot |= mask;
        self.completed += 1;
        true
    }

    pub fn contains(&self, index: u32) -> bool {
        self.locate(index)
            .and_then(|(word, mask)| self.words.get(word).map(|slot| slot & mask != 0))
            .unwrap_or(false)
    }

    pub const fn count(&self) -> u32 {
        self.count
    }

    pub const fn completed(&self) -> u32 {
        self.completed
    }

    pub const fn remaining(&self) -> u32 {
        self.count - self.completed
    }

    pub const fn is_complete(&self) -> bool {
        self.completed == self.count
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect()
    }

    pub fn from_bytes(bytes: &[u8], count: u32) -> Result<Self, MultipathError> {
        let expected = count.div_ceil(BITS_PER_WORD) as usize * size_of::<u64>();
        if bytes.len() != expected {
            return Err(MultipathError::BitmapLength {
                expected,
                actual: bytes.len(),
            });
        }
        let mut bitmap = Self::new(count);
        for (slot, word) in bitmap.words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *slot = u64::from_le_bytes(*word);
        }
        let used_bits = count % BITS_PER_WORD;
        if used_bits != 0
            && let Some(last) = bitmap.words.last_mut()
        {
            *last &= (1u64 << used_bits) - 1;
        }
        bitmap.completed = bitmap.words.iter().map(|word| word.count_ones()).sum();
        Ok(bitmap)
    }

    /// How many pages of [`Self::PAGE_BYTES`] the bitmap fills.
    pub fn page_count(&self) -> u32 {
        u32::try_from(self.words.len().div_ceil(WORDS_PER_PAGE)).unwrap_or(u32::MAX)
    }

    /// The bytes of one page, or `None` when the page holds no chunk.
    pub fn page(&self, page: u32) -> Option<Vec<u8>> {
        let words = self.page_words(page)?;
        words
            .iter()
            .any(|word| *word != 0)
            .then(|| words.iter().flat_map(|word| word.to_le_bytes()).collect())
    }

    /// Adds the chunks of one page that [`Self::page`] made on the other end.
    pub fn merge_page(&mut self, page: u32, bytes: &[u8]) -> Result<(), MultipathError> {
        let start = (page as usize).saturating_mul(WORDS_PER_PAGE);
        let expected = self.page_words(page).map_or(0, size_of_val);
        if expected == 0 || bytes.len() != expected {
            return Err(MultipathError::BitmapLength {
                expected,
                actual: bytes.len(),
            });
        }
        let last_word = self.words.len().saturating_sub(1);
        let used_bits = self.count % BITS_PER_WORD;
        for (position, word) in bytes.as_chunks::<8>().0.iter().enumerate() {
            let index = start + position;
            let mut bits = u64::from_le_bytes(*word);
            if index == last_word && used_bits != 0 {
                bits &= (1u64 << used_bits) - 1;
            }
            if let Some(slot) = self.words.get_mut(index) {
                self.completed += (bits & !*slot).count_ones();
                *slot |= bits;
            }
        }
        Ok(())
    }

    fn page_words(&self, page: u32) -> Option<&[u64]> {
        let start = (page as usize).checked_mul(WORDS_PER_PAGE)?;
        let end = start.saturating_add(WORDS_PER_PAGE).min(self.words.len());
        self.words.get(start..end).filter(|words| !words.is_empty())
    }

    const fn locate(&self, index: u32) -> Option<(usize, u64)> {
        if index >= self.count {
            return None;
        }
        Some((
            (index / BITS_PER_WORD) as usize,
            1u64 << (index % BITS_PER_WORD),
        ))
    }
}
