//! Bulk objects: anything too large for one llts message, cut into chunks that verify alone.

mod attempt;
mod bitmap;
mod digest;
mod id;
mod layout;
mod offer;
mod resume;

pub use attempt::AttemptId;
pub use bitmap::ChunkBitmap;
pub use digest::{chunk_digest, fold_root};
pub use id::ObjectId;
pub use layout::ChunkLayout;
pub use offer::{MAX_METADATA_LEN, ObjectOffer};
pub use resume::ResumeState;

#[cfg(test)]
mod tests;
