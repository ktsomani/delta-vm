//! Merkle identity of a live VM: memory page hashes, mutable globals, and VFS.

use crate::cas::PageHash;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// Immutable identity of a fully snapshotted VM state.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct StateHash(pub [u8; 32]);

impl StateHash {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Display for StateHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Pages and VFS paths whose content hashes differ between two states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateDiff {
    pub changed_pages: Vec<usize>,
    pub changed_files: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub page_hashes: Arc<[PageHash]>,
    pub globals: Arc<[u8]>,
    pub vfs: Arc<BTreeMap<String, PageHash>>,
}

/// Map from [`StateHash`] to the page hashes, globals, and VFS that produced it.
#[derive(Default)]
pub struct MerkleTree {
    states: HashMap<StateHash, Snapshot>,
}

impl MerkleTree {
    pub fn new() -> Self {
        Self {
            states: HashMap::new(),
        }
    }

    pub fn commit(
        &mut self,
        page_hashes: Vec<PageHash>,
        globals: Vec<u8>,
        vfs: BTreeMap<String, PageHash>,
    ) -> StateHash {
        let hash = hash_state(&page_hashes, &globals, &vfs);
        let state = StateHash(hash);
        self.states.entry(state).or_insert_with(|| Snapshot {
            page_hashes: Arc::from(page_hashes),
            globals: Arc::from(globals),
            vfs: Arc::new(vfs),
        });
        state
    }

    pub(crate) fn snapshot(&self, hash: StateHash) -> Option<Snapshot> {
        self.states.get(&hash).cloned()
    }

    pub fn page_hash(&self, state: StateHash, index: usize) -> Option<PageHash> {
        self.states
            .get(&state)
            .and_then(|snap| snap.page_hashes.get(index).copied())
    }

    /// Exact indices of 4KB pages and VFS paths that differ between two states.
    pub fn diff(&self, hash_a: StateHash, hash_b: StateHash) -> Option<StateDiff> {
        let left = self.states.get(&hash_a)?;
        let right = self.states.get(&hash_b)?;

        let pages = left.page_hashes.len().max(right.page_hashes.len());
        let mut changed_pages = Vec::new();
        for index in 0..pages {
            if left.page_hashes.get(index) != right.page_hashes.get(index) {
                changed_pages.push(index);
            }
        }

        let mut names = BTreeSet::new();
        names.extend(left.vfs.keys().cloned());
        names.extend(right.vfs.keys().cloned());
        let mut changed_files = Vec::new();
        for name in names {
            if left.vfs.get(&name) != right.vfs.get(&name) {
                changed_files.push(name);
            }
        }

        Some(StateDiff {
            changed_pages,
            changed_files,
        })
    }

    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}

pub fn hash_state(
    pages: &[PageHash],
    globals: &[u8],
    vfs: &BTreeMap<String, PageHash>,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"delta-vm-state-v1");
    hasher.update(&(pages.len() as u64).to_le_bytes());
    for page in pages {
        hasher.update(page);
    }
    hasher.update(&(globals.len() as u64).to_le_bytes());
    hasher.update(globals);
    hasher.update(&(vfs.len() as u64).to_le_bytes());
    for (path, hash) in vfs {
        hasher.update(&(path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update(hash);
    }
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_lists_page_indices_and_vfs_paths() {
        let mut tree = MerkleTree::new();
        let zero = [0u8; 32];
        let one = [1u8; 32];
        let two = [2u8; 32];

        let mut vfs_a = BTreeMap::new();
        vfs_a.insert("keep.txt".to_string(), zero);
        vfs_a.insert("old.txt".to_string(), one);
        let hash_a = tree.commit(vec![zero, one, zero], vec![0, 0, 0, 0], vfs_a);

        let mut vfs_b = BTreeMap::new();
        vfs_b.insert("keep.txt".to_string(), zero);
        vfs_b.insert("new.txt".to_string(), two);
        let hash_b = tree.commit(vec![zero, two, zero], vec![1, 0, 0, 0], vfs_b);

        let diff = tree.diff(hash_a, hash_b).expect("both states exist");
        assert_eq!(diff.changed_pages, vec![1]);
        assert_eq!(
            diff.changed_files,
            vec!["new.txt".to_string(), "old.txt".to_string()]
        );
    }
}
