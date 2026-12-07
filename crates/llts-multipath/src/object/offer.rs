use serde::{Deserialize, Serialize};

use crate::MultipathError;
use crate::object::{ChunkLayout, ObjectId};

/// Largest metadata an offer carries. Metadata is the application's own description of the
/// object (a file name, a MIME type, a blob key), opaque to this layer.
pub const MAX_METADATA_LEN: usize = 4 * 1024;

/// What a sender proposes to move.
///
/// This layer never interprets `metadata`: a file name, a blob key and a clipboard MIME type all
/// travel the same way, and the application checks them. That is what lets one layer carry files,
/// message attachments, contact photos and clipboard images alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectOffer {
    pub object: ObjectId,
    pub total_len: u64,
    pub chunk_len: u32,
    /// The root hash, when the sender knows it before reading: content it hashed earlier, or a
    /// resumed object. The receiver checks the final root against it as well.
    pub root: Option<[u8; 32]>,
    pub metadata: Vec<u8>,
}

impl ObjectOffer {
    pub fn layout(&self) -> Result<ChunkLayout, MultipathError> {
        ChunkLayout::new(self.total_len, self.chunk_len)
    }

    pub fn check(&self) -> Result<(), MultipathError> {
        if self.metadata.len() > MAX_METADATA_LEN {
            return Err(MultipathError::MetadataTooLong(self.metadata.len()));
        }
        self.layout().map(drop)
    }
}
