//! Deduplicated 4KB page store. Identity is the BLAKE3 hash of page bytes.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// Wasmtime linear memory is sliced into pages of this size.
pub const PAGE_SIZE: usize = 4096;

/// BLAKE3 digest of a 4KB page. The page index is not part of the preimage.
pub type PageHash = [u8; 32];

/// Content-addressed store of deduplicated 4KB pages and variable-length blobs.
///
/// `unique_pages` and `physical_bytes` count only the 4KB page map.
pub struct CasStore {
    map: HashMap<PageHash, Arc<[u8; PAGE_SIZE]>>,
    blobs: HashMap<PageHash, Arc<[u8]>>,
}

impl CasStore {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            blobs: HashMap::new(),
        }
    }

    pub fn unique_pages(&self) -> usize {
        self.map.len()
    }

    /// Physical RAM retained for deduplicated pages. Strictly `map.len() * 4096`.
    pub fn physical_bytes(&self) -> usize {
        self.map.len() * PAGE_SIZE
    }

    pub fn contains_page(&self, hash: &PageHash) -> bool {
        self.map.contains_key(hash)
    }

    pub fn insert_page(&mut self, page: &[u8]) -> PageHash {
        assert_eq!(page.len(), PAGE_SIZE, "CAS pages are 4096 bytes");
        let hash = hash_page(page);
        self.insert_with_hash(hash, page);
        hash
    }

    pub fn insert_with_hash(&mut self, hash: PageHash, page: &[u8]) {
        debug_assert_eq!(page.len(), PAGE_SIZE);
        self.map.entry(hash).or_insert_with(|| {
            let mut buf = [0u8; PAGE_SIZE];
            buf.copy_from_slice(page);
            Arc::new(buf)
        });
    }

    pub fn get_page(&self, hash: &PageHash) -> Option<Arc<[u8; PAGE_SIZE]>> {
        self.map.get(hash).cloned()
    }

    pub fn insert_blob(&mut self, data: &[u8]) -> PageHash {
        let hash = *blake3::hash(data).as_bytes();
        self.blobs
            .entry(hash)
            .or_insert_with(|| Arc::<[u8]>::from(data));
        hash
    }

    pub fn get_blob(&self, hash: &PageHash) -> Option<Arc<[u8]>> {
        self.blobs.get(hash).cloned()
    }
}

impl Default for CasStore {
    fn default() -> Self {
        Self::new()
    }
}

/// BLAKE3 of the canonical all-zero 4KB page.
pub fn zero_page_hash() -> PageHash {
    static HASH: OnceLock<PageHash> = OnceLock::new();
    *HASH.get_or_init(|| *blake3::hash(&[0u8; PAGE_SIZE]).as_bytes())
}

/// Hash one 4KB page. Identical bytes always produce the same digest,
/// independent of the page's index in linear memory.
pub fn hash_page(page: &[u8]) -> PageHash {
    debug_assert_eq!(page.len(), PAGE_SIZE);
    if is_zero_page(page) {
        zero_page_hash()
    } else {
        *blake3::hash(page).as_bytes()
    }
}

/// Hash every 4KB page in `mem`. `mem.len()` must be a multiple of [`PAGE_SIZE`].
pub fn hash_pages(mem: &[u8]) -> Vec<PageHash> {
    assert!(
        mem.len().is_multiple_of(PAGE_SIZE),
        "linear memory must be a multiple of 4KB"
    );
    let page_count = mem.len() / PAGE_SIZE;
    let mut hashes = vec![[0u8; 32]; page_count];
    let zero = zero_page_hash();
    for (index, slot) in hashes.iter_mut().enumerate() {
        let begin = index * PAGE_SIZE;
        let page = &mem[begin..begin + PAGE_SIZE];
        *slot = if is_zero_page(page) {
            zero
        } else {
            *blake3::hash(page).as_bytes()
        };
    }
    hashes
}

fn is_zero_page(page: &[u8]) -> bool {
    page.chunks_exact(8).all(|chunk| {
        let mut word = [0u8; 8];
        word.copy_from_slice(chunk);
        u64::from_ne_bytes(word) == 0
    }) && page.len().is_multiple_of(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_bytes_share_one_physical_page() {
        let mut cas = CasStore::new();
        let mut page_a = [0u8; PAGE_SIZE];
        let mut page_b = [0u8; PAGE_SIZE];
        page_a[0] = 7;
        page_b[0] = 7;
        let ha = cas.insert_page(&page_a);
        let hb = cas.insert_page(&page_b);
        assert_eq!(ha, hb);
        assert_eq!(cas.unique_pages(), 1);
        assert_eq!(cas.physical_bytes(), PAGE_SIZE);
        assert_eq!(cas.physical_bytes(), cas.unique_pages() * PAGE_SIZE);
    }

    #[test]
    fn zero_short_circuit_matches_blake3() {
        let page = [0u8; PAGE_SIZE];
        assert_eq!(hash_page(&page), *blake3::hash(&page).as_bytes());
    }
}
