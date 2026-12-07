use serde::{Deserialize, Serialize};

use crate::MultipathError;
use crate::object::{ChunkBitmap, ChunkLayout};

/// What a receiver keeps to continue an object after every lane died, or in a later session.
///
/// Only verified chunks count, each with the digest the receiver computed from its own bytes.
/// Nothing describes lanes or partial chunks: a chunk verified and was written, or it did not
/// happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeState {
    pub total_len: u64,
    pub chunk_len: u32,
    pub bitmap: Vec<u8>,
    /// One digest per chunk, all zero for a chunk the bitmap does not hold.
    pub digests: Vec<[u8; 32]>,
}

impl ResumeState {
    pub fn new(layout: &ChunkLayout, bitmap: &ChunkBitmap, digests: Vec<[u8; 32]>) -> Self {
        Self {
            total_len: layout.total_len(),
            chunk_len: layout.chunk_len(),
            bitmap: bitmap.to_bytes(),
            digests,
        }
    }

    pub fn layout(&self) -> Result<ChunkLayout, MultipathError> {
        ChunkLayout::new(self.total_len, self.chunk_len)
    }

    pub fn bitmap(&self) -> Result<ChunkBitmap, MultipathError> {
        ChunkBitmap::from_bytes(&self.bitmap, self.layout()?.count())
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, MultipathError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MultipathError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}
