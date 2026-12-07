use crate::MultipathError;

/// How an object divides into chunks.
///
/// The chunk length is a power of two between [`ChunkLayout::MIN_CHUNK_LEN`] and
/// [`ChunkLayout::MAX_CHUNK_LEN`]. Any power-of-two multiple of BLAKE3's 1 KiB chunk lands on a
/// subtree boundary at every aligned offset, which is what lets a chunk verify alone, in any
/// order.
///
/// `ffsp-protocol` uses 1 MiB for everything. That is right for a large file on fast lanes,
/// but a 300 KB photo would be one chunk on one lane, and a stalled megabyte on Bluetooth takes
/// seconds to notice. Here an object gets about [`ChunkLayout::TARGET_CHUNKS`] chunks, so a small
/// object still stripes and a stall is noticed in proportion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLayout {
    total_len: u64,
    chunk_len: u32,
    count: u32,
}

impl ChunkLayout {
    pub const MIN_CHUNK_LEN: u32 = 64 * 1024;
    /// The most chunks one object may have: 4 TiB at the largest chunk length. A receiver keeps
    /// a digest per chunk, so without a cap a peer could name a length that exhausts memory.
    pub const MAX_CHUNKS: u32 = 1 << 22;
    pub const MAX_CHUNK_LEN: u32 = 1024 * 1024;
    const TARGET_CHUNKS: u64 = 64;

    /// The layout this end would choose for an object of `total_len` bytes.
    pub fn for_len(total_len: u64) -> Result<Self, MultipathError> {
        let wanted = (total_len / Self::TARGET_CHUNKS).max(1);
        let chunk_len = wanted
            .checked_next_power_of_two()
            .unwrap_or(u64::MAX)
            .clamp(
                u64::from(Self::MIN_CHUNK_LEN),
                u64::from(Self::MAX_CHUNK_LEN),
            );
        let chunk_len = u32::try_from(chunk_len).unwrap_or(Self::MAX_CHUNK_LEN);
        Self::new(total_len, chunk_len)
    }

    /// The layout an offer names, refusing a chunk length that would not verify alone.
    pub fn new(total_len: u64, chunk_len: u32) -> Result<Self, MultipathError> {
        if !chunk_len.is_power_of_two()
            || !(Self::MIN_CHUNK_LEN..=Self::MAX_CHUNK_LEN).contains(&chunk_len)
        {
            return Err(MultipathError::UnalignedSubtree(u64::from(chunk_len)));
        }
        let count = total_len.div_ceil(u64::from(chunk_len));
        let count = u32::try_from(count)
            .ok()
            .filter(|count| *count <= Self::MAX_CHUNKS)
            .ok_or(MultipathError::ObjectTooLarge(total_len))?;
        Ok(Self {
            total_len,
            chunk_len,
            count,
        })
    }

    pub const fn total_len(&self) -> u64 {
        self.total_len
    }

    pub const fn chunk_len(&self) -> u32 {
        self.chunk_len
    }

    pub const fn count(&self) -> u32 {
        self.count
    }

    /// One chunk or less has no parent nodes, so its digest is the object's root hash.
    pub const fn is_single_chunk(&self) -> bool {
        self.count <= 1
    }

    pub const fn byte_offset(&self, index: u32) -> Option<u64> {
        if index >= self.count {
            return None;
        }
        Some(index as u64 * self.chunk_len as u64)
    }

    /// Length of one chunk: every chunk is `chunk_len` except possibly the last.
    pub fn len_at(&self, index: u32) -> Option<u32> {
        let offset = self.byte_offset(index)?;
        let remaining = self.total_len.checked_sub(offset)?;
        u32::try_from(remaining.min(u64::from(self.chunk_len))).ok()
    }

    pub const fn check_index(&self, index: u32) -> Result<(), MultipathError> {
        if index < self.count {
            Ok(())
        } else {
            Err(MultipathError::ChunkOutOfRange {
                index,
                count: self.count,
            })
        }
    }
}
