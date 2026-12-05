//! Content-addressed, time-traveling Wasmtime engine.
//!
//! Live linear memory is sliced into 4KB pages, stored in a BLAKE3 CAS, and
//! restored by overwriting only the pages whose hashes differ.

pub mod cas;
pub mod memo;
pub mod merkle;
pub mod vm;

pub use cas::{hash_page, CasStore, PageHash, PAGE_SIZE};
pub use memo::{hash_action, MemoCache};
pub use merkle::{MerkleTree, StateDiff, StateHash};
pub use vm::{guest_wasm, BranchHandle, DeltaVm, StepResult, VmError};
