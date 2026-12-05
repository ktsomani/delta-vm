//! Deterministic trajectory memoizer.
//!
//! The key is `(StateHash, ActionHash)`. A hit returns the previously observed
//! next state and guest output without invoking Wasmtime.

use crate::merkle::StateHash;
use std::collections::HashMap;

#[derive(Default)]
pub struct MemoCache {
    map: HashMap<(StateHash, [u8; 32]), (StateHash, Vec<u8>)>,
}

impl MemoCache {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    pub fn lookup(&self, state: StateHash, action: [u8; 32]) -> Option<(StateHash, Vec<u8>)> {
        self.map.get(&(state, action)).cloned()
    }

    pub fn insert(&mut self, state: StateHash, action: [u8; 32], next: StateHash, output: Vec<u8>) {
        self.map.insert((state, action), (next, output));
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Canonical digest of an exported guest function name and its i32 arguments.
pub fn hash_action(name: &str, args: &[i32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"delta-vm-action-v1");
    hasher.update(&(name.len() as u64).to_le_bytes());
    hasher.update(name.as_bytes());
    hasher.update(&(args.len() as u64).to_le_bytes());
    for arg in args {
        hasher.update(&arg.to_le_bytes());
    }
    *hasher.finalize().as_bytes()
}
