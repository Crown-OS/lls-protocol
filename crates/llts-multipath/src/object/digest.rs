use blake3::hazmat::{
    ChainingValue, HasherExt, Mode, left_subtree_len, merge_subtrees_non_root, merge_subtrees_root,
};

use crate::MultipathError;
use crate::object::ChunkLayout;

/// The digest a chunk travels with.
///
/// For an object of several chunks this is the chunk's BLAKE3 chaining value at its offset: the
/// same bytes at another offset give another value, so a chunk cannot be replayed elsewhere in
/// the object. For a single-chunk object it is the object's root hash.
pub fn chunk_digest(
    layout: &ChunkLayout,
    index: u32,
    payload: &[u8],
) -> Result<[u8; 32], MultipathError> {
    let expected = layout
        .len_at(index)
        .ok_or(MultipathError::ChunkOutOfRange {
            index,
            count: layout.count(),
        })?;
    if payload.len() != expected as usize {
        return Err(MultipathError::ChunkLengthMismatch {
            index,
            expected,
            actual: payload.len(),
        });
    }
    if layout.is_single_chunk() {
        return Ok(*blake3::hash(payload).as_bytes());
    }
    let offset = layout
        .byte_offset(index)
        .ok_or(MultipathError::ChunkOutOfRange {
            index,
            count: layout.count(),
        })?;
    let mut hasher = blake3::Hasher::new();
    hasher.set_input_offset(offset);
    hasher.update(payload);
    Ok(hasher.finalize_non_root())
}

/// Folds every chunk's digest into the object's root hash, which equals `blake3::hash` of the
/// whole object.
pub fn fold_root(digests: &[[u8; 32]], layout: &ChunkLayout) -> Result<[u8; 32], MultipathError> {
    if layout.is_single_chunk() {
        return match digests {
            [only] => Ok(*only),
            [] if layout.total_len() == 0 => Ok(*blake3::hash(&[]).as_bytes()),
            _ => Err(MultipathError::RootMismatch),
        };
    }
    if digests.len() != layout.count() as usize {
        return Err(MultipathError::RootMismatch);
    }
    let (left, right) = split(digests, layout.total_len(), layout.chunk_len())?;
    Ok(*merge_subtrees_root(&left, &right, Mode::Hash).as_bytes())
}

fn fold_subtree(
    digests: &[ChainingValue],
    len: u64,
    chunk_len: u32,
) -> Result<ChainingValue, MultipathError> {
    if let [only] = digests {
        return Ok(*only);
    }
    let (left, right) = split(digests, len, chunk_len)?;
    Ok(merge_subtrees_non_root(&left, &right, Mode::Hash))
}

fn split(
    digests: &[ChainingValue],
    len: u64,
    chunk_len: u32,
) -> Result<(ChainingValue, ChainingValue), MultipathError> {
    if digests.len() < 2 || len <= u64::from(chunk_len) {
        return Err(MultipathError::RootMismatch);
    }
    let left_len = left_subtree_len(len);
    if !left_len.is_multiple_of(u64::from(chunk_len)) {
        return Err(MultipathError::UnalignedSubtree(left_len));
    }
    let boundary = usize::try_from(left_len / u64::from(chunk_len))
        .map_err(|_| MultipathError::UnalignedSubtree(left_len))?;
    let (left, right) = digests
        .split_at_checked(boundary)
        .ok_or(MultipathError::RootMismatch)?;
    Ok((
        fold_subtree(left, left_len, chunk_len)?,
        fold_subtree(right, len - left_len, chunk_len)?,
    ))
}
