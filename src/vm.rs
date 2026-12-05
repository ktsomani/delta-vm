//! Wasmtime execution, page-level delta restore, and logical branching.

use crate::cas::{hash_pages, CasStore, PageHash, PAGE_SIZE};
use crate::memo::{hash_action, MemoCache};
use crate::merkle::{MerkleTree, StateDiff, StateHash};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use wasmtime::{
    Config, Engine, ExternType, Global, Instance, InstanceAllocationStrategy, Memory, Module,
    Mutability, OptLevel, Store, Val, ValType,
};

/// Built-in guest: 256 Wasm pages (16 MiB) plus a mutable global.
///
/// `fill_page` writes exactly one 4KB delta-vm page via `memory.fill`.
/// `poke` stores a single byte. The native Wasm stack is outside linear memory,
/// so these exports do not dirty neighboring 4KB pages.
pub const GUEST_WAT: &str = r#"
(module
  (memory (export "memory") 256)
  (global $counter (export "counter") (mut i32) (i32.const 0))
  (func (export "poke") (param $addr i32) (param $val i32) (result i32)
    (i32.store8 (local.get $addr) (local.get $val))
    (global.set $counter (i32.add (global.get $counter) (i32.const 1)))
    (i32.load8_u (local.get $addr))
  )
  (func (export "fill_page") (param $page i32) (param $val i32) (result i32)
    (memory.fill
      (i32.mul (local.get $page) (i32.const 4096))
      (local.get $val)
      (i32.const 4096))
    (global.set $counter (i32.add (global.get $counter) (i32.const 1)))
    (local.get $val)
  )
  (func (export "get_counter") (result i32)
    (global.get $counter)
  )
)
"#;

pub fn guest_wasm() -> Vec<u8> {
    wat::parse_str(GUEST_WAT).expect("built-in guest WAT must parse")
}

#[derive(Debug)]
pub struct VmError {
    message: String,
}

impl VmError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for VmError {}

#[derive(Clone, Copy, Debug)]
pub struct BranchHandle {
    pub id: u64,
    pub state: StateHash,
}

#[derive(Clone, Debug)]
pub struct StepResult {
    pub next_state: StateHash,
    pub duration_us: u128,
    pub cache_hit: bool,
    pub output: Vec<u8>,
}

#[derive(Clone, Copy)]
enum GlobalKind {
    I32,
    I64,
    F32,
    F64,
}

#[derive(Clone, Copy)]
struct GlobalSlot {
    global: Global,
    kind: GlobalKind,
}

/// One live Wasmtime instance plus logical branches that share CAS pages.
pub struct DeltaVm {
    store: Store<()>,
    instance: Instance,
    linear_memory: Memory,
    globals: Vec<GlobalSlot>,
    /// 4KB pages copied into linear memory by the most recent `restore`.
    pub pages_written_on_last_restore: usize,
    /// Guest exports actually invoked. Memoization hits do not increment this.
    pub wasm_executions_count: AtomicUsize,
    cas: CasStore,
    merkle: MerkleTree,
    memo: MemoCache,
    vfs: BTreeMap<String, PageHash>,
    /// `Some` only when `linear_memory`, globals, and `vfs` match this hash.
    live_hash: Option<StateHash>,
    branches: RefCell<HashMap<u64, StateHash>>,
    next_branch: AtomicU64,
}

impl DeltaVm {
    /// Instantiate `wasm_bytes` with Wasmtime. The guest must export `memory`.
    pub fn load(wasm_bytes: &[u8]) -> Result<Self, VmError> {
        let mut config = Config::new();
        config.cranelift_opt_level(OptLevel::Speed);
        config.allocation_strategy(InstanceAllocationStrategy::OnDemand);
        let engine = Engine::new(&config).map_err(|err| VmError::new(err.to_string()))?;
        let module =
            Module::new(&engine, wasm_bytes).map_err(|err| VmError::new(err.to_string()))?;
        let mut store = Store::new(&engine, ());
        let instance =
            Instance::new(&mut store, &module, &[]).map_err(|err| VmError::new(err.to_string()))?;
        let linear_memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| VmError::new("guest does not export `memory`"))?;
        let size = linear_memory.data_size(&store);
        if !size.is_multiple_of(PAGE_SIZE) {
            return Err(VmError::new("exported memory is not a multiple of 4KB"));
        }
        // Commit the guest image before any timed snapshot. The first read of a
        // fresh Wasmtime memory pays Windows page faults; those are not hashing.
        prefault_memory(linear_memory.data_mut(&mut store));

        let mut globals = Vec::new();
        for export in module.exports() {
            let ExternType::Global(global_ty) = export.ty() else {
                continue;
            };
            if global_ty.mutability() != Mutability::Var {
                continue;
            }
            let kind = match global_ty.content() {
                ValType::I32 => GlobalKind::I32,
                ValType::I64 => GlobalKind::I64,
                ValType::F32 => GlobalKind::F32,
                ValType::F64 => GlobalKind::F64,
                _ => continue,
            };
            let global = instance
                .get_global(&mut store, export.name())
                .ok_or_else(|| VmError::new(format!("missing global export {}", export.name())))?;
            globals.push(GlobalSlot { global, kind });
        }

        Ok(Self {
            store,
            instance,
            linear_memory,
            globals,
            pages_written_on_last_restore: 0,
            wasm_executions_count: AtomicUsize::new(0),
            cas: CasStore::new(),
            merkle: MerkleTree::new(),
            memo: MemoCache::new(),
            vfs: BTreeMap::new(),
            live_hash: None,
            branches: RefCell::new(HashMap::new()),
            next_branch: AtomicU64::new(1),
        })
    }

    pub fn cas(&self) -> &CasStore {
        &self.cas
    }

    pub fn memo_len(&self) -> usize {
        self.memo.len()
    }

    /// Borrow the guest's live linear memory (`Memory::data`).
    pub fn memory(&self) -> &[u8] {
        self.linear_memory.data(&self.store)
    }

    /// Mutable view of live linear memory (`Memory::data_mut`).
    ///
    /// Clears the live state hash because the caller can change any byte.
    pub fn memory_mut(&mut self) -> &mut [u8] {
        self.live_hash = None;
        self.linear_memory.data_mut(&mut self.store)
    }

    pub fn write_file(&mut self, path: &str, data: &[u8]) -> PageHash {
        let hash = self.cas.insert_blob(data);
        self.vfs.insert(path.to_string(), hash);
        self.live_hash = None;
        hash
    }

    pub fn read_file(&self, path: &str) -> Option<std::sync::Arc<[u8]>> {
        let hash = self.vfs.get(path)?;
        self.cas.get_blob(hash)
    }

    pub fn diff(&self, hash_a: StateHash, hash_b: StateHash) -> Result<StateDiff, VmError> {
        self.merkle
            .diff(hash_a, hash_b)
            .ok_or_else(|| VmError::new("unknown state hash in diff"))
    }

    pub fn page_content_hash(&self, state: StateHash, index: usize) -> Result<PageHash, VmError> {
        self.merkle
            .page_hash(state, index)
            .ok_or_else(|| VmError::new(format!("page {index} is not in {state}")))
    }

    /// Hash every 4KB page into the CAS and return an immutable state identity.
    pub fn snapshot(&mut self) -> Result<StateHash, VmError> {
        let (page_hashes, missing_pages) = {
            let mem = self.linear_memory.data(&self.store);
            if !mem.len().is_multiple_of(PAGE_SIZE) {
                return Err(VmError::new("linear memory is not a multiple of 4KB"));
            }
            let page_hashes = hash_pages(mem);
            let mut missing_pages = Vec::new();
            let mut staged = HashSet::new();
            for (index, hash) in page_hashes.iter().enumerate() {
                if self.cas.contains_page(hash) || !staged.insert(*hash) {
                    continue;
                }
                let start = index * PAGE_SIZE;
                let mut page = [0u8; PAGE_SIZE];
                page.copy_from_slice(&mem[start..start + PAGE_SIZE]);
                missing_pages.push((*hash, page));
            }
            (page_hashes, missing_pages)
        };
        for (hash, page) in missing_pages {
            self.cas.insert_with_hash(hash, &page);
        }

        let globals = self.read_globals()?;
        let state = self.merkle.commit(page_hashes, globals, self.vfs.clone());
        self.live_hash = Some(state);
        Ok(state)
    }

    /// Copy only 4KB pages whose live hash differs from `hash`.
    ///
    /// The full linear memory is never passed to `copy_from_slice`. Each write
    /// is one page fetched from the CAS. `pages_written_on_last_restore` is the
    /// number of those pages.
    pub fn restore(&mut self, hash: StateHash) -> Result<(), VmError> {
        if self.live_hash == Some(hash) {
            self.pages_written_on_last_restore = 0;
            return Ok(());
        }

        let target = self
            .merkle
            .snapshot(hash)
            .ok_or_else(|| VmError::new(format!("unknown state {hash}")))?;

        let live_pages: Vec<PageHash> = if let Some(live) = self.live_hash {
            let live_snap = self
                .merkle
                .snapshot(live)
                .ok_or_else(|| VmError::new("live state hash is not in the merkle tree"))?;
            live_snap.page_hashes.to_vec()
        } else {
            let mem = self.linear_memory.data(&self.store);
            hash_pages(mem)
        };

        if live_pages.len() != target.page_hashes.len() {
            return Err(VmError::new(
                "refusing to restore a state with a different memory size",
            ));
        }

        let dirty: Vec<usize> = live_pages
            .iter()
            .zip(target.page_hashes.iter())
            .enumerate()
            .filter_map(|(index, (live, want))| (live != want).then_some(index))
            .collect();

        for index in &dirty {
            let want = target.page_hashes[*index];
            let page = self
                .cas
                .get_page(&want)
                .ok_or_else(|| VmError::new(format!("CAS is missing page {index} for {hash}")))?;
            let start = index * PAGE_SIZE;
            let mem = self.linear_memory.data_mut(&mut self.store);
            mem[start..start + PAGE_SIZE].copy_from_slice(page.as_ref());
        }

        self.restore_globals(&target.globals)?;
        self.vfs = target.vfs.as_ref().clone();
        self.pages_written_on_last_restore = dirty.len();
        self.live_hash = Some(hash);
        Ok(())
    }

    /// Register `count` logical branches that all reference `hash`.
    ///
    /// Branches are handles. They do not clone the Wasmtime memory image.
    pub fn fork(&self, hash: StateHash, count: usize) -> Vec<BranchHandle> {
        let mut branches = self.branches.borrow_mut();
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            let id = self.next_branch.fetch_add(1, Ordering::Relaxed);
            branches.insert(id, hash);
            handles.push(BranchHandle { id, state: hash });
        }
        handles
    }

    pub fn branch_state(&self, branch_id: u64) -> Option<StateHash> {
        self.branches.borrow().get(&branch_id).copied()
    }

    /// Execute `action_fn` on a branch, or return the memoized next state.
    ///
    /// On a cache miss the guest export runs inside Wasmtime, `wasm_executions_count`
    /// increments, and the post-state is snapshotted. On a hit Wasmtime is not called.
    pub fn step(
        &mut self,
        branch_id: u64,
        action_fn: &str,
        args: &[i32],
    ) -> Result<StepResult, VmError> {
        let started = Instant::now();
        let state = self
            .branches
            .borrow()
            .get(&branch_id)
            .copied()
            .ok_or_else(|| VmError::new(format!("unknown branch {branch_id}")))?;
        let action = hash_action(action_fn, args);

        if let Some((next_state, output)) = self.memo.lookup(state, action) {
            self.branches.borrow_mut().insert(branch_id, next_state);
            return Ok(StepResult {
                next_state,
                duration_us: started.elapsed().as_micros(),
                cache_hit: true,
                output,
            });
        }

        if self.live_hash != Some(state) {
            self.restore(state)?;
        }

        let output = self.call_export(action_fn, args)?;
        self.wasm_executions_count.fetch_add(1, Ordering::SeqCst);
        // The guest may have written any page. Force the next snapshot to rehash.
        self.live_hash = None;
        let next_state = self.snapshot()?;
        self.memo.insert(state, action, next_state, output.clone());
        self.branches.borrow_mut().insert(branch_id, next_state);

        Ok(StepResult {
            next_state,
            duration_us: started.elapsed().as_micros(),
            cache_hit: false,
            output,
        })
    }

    fn call_export(&mut self, action_fn: &str, args: &[i32]) -> Result<Vec<u8>, VmError> {
        match args.len() {
            0 => {
                let func = self
                    .instance
                    .get_typed_func::<(), i32>(&mut self.store, action_fn)
                    .map_err(|err| VmError::new(err.to_string()))?;
                let value = func
                    .call(&mut self.store, ())
                    .map_err(|err| VmError::new(err.to_string()))?;
                Ok(value.to_le_bytes().to_vec())
            }
            1 => {
                let func = self
                    .instance
                    .get_typed_func::<i32, i32>(&mut self.store, action_fn)
                    .map_err(|err| VmError::new(err.to_string()))?;
                let value = func
                    .call(&mut self.store, args[0])
                    .map_err(|err| VmError::new(err.to_string()))?;
                Ok(value.to_le_bytes().to_vec())
            }
            2 => {
                let func = self
                    .instance
                    .get_typed_func::<(i32, i32), i32>(&mut self.store, action_fn)
                    .map_err(|err| VmError::new(err.to_string()))?;
                let value = func
                    .call(&mut self.store, (args[0], args[1]))
                    .map_err(|err| VmError::new(err.to_string()))?;
                Ok(value.to_le_bytes().to_vec())
            }
            arity => Err(VmError::new(format!(
                "export `{action_fn}` called with unsupported arity {arity}"
            ))),
        }
    }

    fn read_globals(&mut self) -> Result<Vec<u8>, VmError> {
        let slots = self.globals.clone();
        let mut bytes = Vec::new();
        for slot in slots {
            let value = slot.global.get(&mut self.store);
            match (slot.kind, value) {
                (GlobalKind::I32, Val::I32(v)) => {
                    bytes.push(1);
                    bytes.extend(v.to_le_bytes());
                }
                (GlobalKind::I64, Val::I64(v)) => {
                    bytes.push(2);
                    bytes.extend(v.to_le_bytes());
                }
                (GlobalKind::F32, Val::F32(v)) => {
                    bytes.push(3);
                    bytes.extend(v.to_le_bytes());
                }
                (GlobalKind::F64, Val::F64(v)) => {
                    bytes.push(4);
                    bytes.extend(v.to_le_bytes());
                }
                _ => return Err(VmError::new("mutable global type changed")),
            }
        }
        Ok(bytes)
    }

    fn restore_globals(&mut self, bytes: &[u8]) -> Result<(), VmError> {
        let slots = self.globals.clone();
        let mut cursor = 0;
        for slot in slots {
            let tag = *bytes
                .get(cursor)
                .ok_or_else(|| VmError::new("truncated global snapshot"))?;
            cursor += 1;
            match (slot.kind, tag) {
                (GlobalKind::I32, 1) => {
                    let raw = read_array::<4>(bytes, cursor)?;
                    cursor += 4;
                    slot.global
                        .set(&mut self.store, Val::I32(i32::from_le_bytes(raw)))
                        .map_err(|err| VmError::new(err.to_string()))?;
                }
                (GlobalKind::I64, 2) => {
                    let raw = read_array::<8>(bytes, cursor)?;
                    cursor += 8;
                    slot.global
                        .set(&mut self.store, Val::I64(i64::from_le_bytes(raw)))
                        .map_err(|err| VmError::new(err.to_string()))?;
                }
                (GlobalKind::F32, 3) => {
                    let raw = read_array::<4>(bytes, cursor)?;
                    cursor += 4;
                    slot.global
                        .set(&mut self.store, Val::F32(u32::from_le_bytes(raw)))
                        .map_err(|err| VmError::new(err.to_string()))?;
                }
                (GlobalKind::F64, 4) => {
                    let raw = read_array::<8>(bytes, cursor)?;
                    cursor += 8;
                    slot.global
                        .set(&mut self.store, Val::F64(u64::from_le_bytes(raw)))
                        .map_err(|err| VmError::new(err.to_string()))?;
                }
                _ => return Err(VmError::new("global snapshot tag does not match export")),
            }
        }
        if cursor != bytes.len() {
            return Err(VmError::new("global snapshot has trailing bytes"));
        }
        Ok(())
    }
}

fn prefault_memory(mem: &mut [u8]) {
    let mut acc = 0u8;
    let mut index = 0;
    while index < mem.len() {
        acc |= mem[index];
        index += PAGE_SIZE;
    }
    if !mem.is_empty() {
        acc |= mem[mem.len() - 1];
    }
    std::hint::black_box(acc);
}

fn read_array<const N: usize>(bytes: &[u8], cursor: usize) -> Result<[u8; N], VmError> {
    let end = cursor + N;
    let slice = bytes
        .get(cursor..end)
        .ok_or_else(|| VmError::new("truncated global snapshot"))?;
    let mut array = [0u8; N];
    array.copy_from_slice(slice);
    Ok(array)
}
