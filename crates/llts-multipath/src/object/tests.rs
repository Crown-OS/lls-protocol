#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use super::{ChunkBitmap, ChunkLayout, chunk_digest, fold_root};
use crate::MultipathError;

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index * 31 % 251) as u8).collect()
}

#[test]
fn chunk_length_grows_with_the_object() {
    assert_eq!(
        ChunkLayout::for_len(300_000).unwrap().chunk_len(),
        64 * 1024
    );
    assert_eq!(
        ChunkLayout::for_len(10_000_000).unwrap().chunk_len(),
        256 * 1024
    );
    assert_eq!(
        ChunkLayout::for_len(4 << 30).unwrap().chunk_len(),
        1024 * 1024
    );
    assert!(ChunkLayout::new(10, 100_000).is_err());
}

#[test]
fn folded_digests_equal_the_blake3_hash_of_the_whole() {
    for len in [1usize, 65_536, 65_537, 300_001, 1 << 20, 3 * (1 << 20) + 17] {
        let bytes = payload(len);
        let layout = ChunkLayout::for_len(len as u64).unwrap();
        let digests: Vec<[u8; 32]> = (0..layout.count())
            .map(|index| {
                let start = layout.byte_offset(index).unwrap() as usize;
                let end = start + layout.len_at(index).unwrap() as usize;
                chunk_digest(&layout, index, &bytes[start..end]).unwrap()
            })
            .collect();
        assert_eq!(
            fold_root(&digests, &layout).unwrap(),
            *blake3::hash(&bytes).as_bytes(),
            "length {len}"
        );
    }
}

#[test]
fn a_chunk_digest_depends_on_its_offset() {
    let layout = ChunkLayout::for_len(256 * 1024).unwrap();
    let chunk = payload(64 * 1024);
    assert_ne!(
        chunk_digest(&layout, 0, &chunk).unwrap(),
        chunk_digest(&layout, 1, &chunk).unwrap()
    );
    assert!(matches!(
        chunk_digest(&layout, 0, &chunk[1..]),
        Err(MultipathError::ChunkLengthMismatch { .. })
    ));
}

#[test]
fn the_bitmap_round_trips_and_ignores_bits_past_the_end() {
    let mut bitmap = ChunkBitmap::new(70);
    assert!(bitmap.insert(0));
    assert!(!bitmap.insert(0));
    assert!(bitmap.insert(69));
    let mut bytes = bitmap.to_bytes();
    bytes[15] |= 0x80;
    let parsed = ChunkBitmap::from_bytes(&bytes, 70).unwrap();
    assert_eq!(parsed.completed(), 2);
    assert!(parsed.contains(69));
}

#[test]
fn a_bitmap_travels_in_pages_that_skip_empty_ones() {
    let count = 3 * (ChunkBitmap::PAGE_BYTES as u32 * 8) + 100;
    let mut sent = ChunkBitmap::new(count);
    for index in [0, 7, count - 1] {
        sent.insert(index);
    }
    assert_eq!(sent.page_count(), 4);
    let pages: Vec<(u32, Vec<u8>)> = (0..sent.page_count())
        .filter_map(|page| sent.page(page).map(|bits| (page, bits)))
        .collect();
    assert_eq!(
        pages.iter().map(|(page, _)| *page).collect::<Vec<_>>(),
        [0, 3]
    );
    assert!(
        pages
            .iter()
            .all(|(_, bits)| bits.len() <= ChunkBitmap::PAGE_BYTES)
    );
    let mut received = ChunkBitmap::new(count);
    for (page, bits) in &pages {
        received.merge_page(*page, bits).unwrap();
        received.merge_page(*page, bits).unwrap();
    }
    assert_eq!(received, sent);
    assert!(received.merge_page(4, &pages[0].1).is_err());
    assert!(received.merge_page(0, &[0; 8]).is_err());
}
