# delta-vm

A native Rust Wasmtime sandbox that forks 100 branches in 45µs, with real BLAKE3 content-addressed deduplication and a 1-page delta restore.

One live Wasmtime instance runs a real guest. Snapshots hash its linear memory into 4KB pages and store them in a content-addressed page map. Forks are logical handles, so 100 branches of the 16MB guest stay near 101 physical pages instead of 1.6GB. Restore compares page hashes and copies only the pages that differ. On the recorded Windows x64 bench, `fork_latency_us` was 45, `physical_dedup_ram_bytes` was 413696, and `pages_written_on_last_restore` was 1.

## Layout

| Module | Role |
| --- | --- |
| `src/cas.rs` | Deduplicated 4KB pages keyed by BLAKE3. `physical_bytes()` is `unique_pages() * 4096`. |
| `src/merkle.rs` | State hash over page hashes, mutable globals, and the virtual filesystem. `diff` returns changed page indexes and file paths. |
| `src/vm.rs` | Wasmtime load, snapshot, delta restore, fork, and `step`. |
| `src/memo.rs` | `(state, action) → next state` cache. A hit does not call the guest. |
| `src/main.rs` | `delta-vm bench` CLI. |

The built-in guest is WAT compiled with `wat::parse_str`. It exports 16MB of linear memory (`256` Wasm pages), a mutable `counter` global, `fill_page`, and `poke`.

## Requirements

- Rust 1.95 or newer (Wasmtime 51)
- Windows x64. The engine uses Wasmtime's native runtime: no Docker and no WSL.

## Build, test, bench

```bash
cargo build --release
cargo test
cargo run --release -- bench --branches 100
```

`bench` loads the 16MB guest, snapshots it, forks N branches, runs a distinct `fill_page` on each branch, repeats those actions to hit the memo cache, then rewinds to the root hash. Every printed latency and counter comes from `std::time::Instant`, the page store, or the live execution counters.

Example fields:

- `snapshot_latency_us` — time to hash the live guest into the CAS
- `fork_latency_us` — time to register N branch handles
- `logical_ram_bytes` — `branches * guest memory`
- `physical_dedup_ram_bytes` — bytes retained in the page map
- `pages_written_on_last_restore` — 4KB pages copied by the rewind
- `wasm_executions_count`, `memo_hits`, `memo_hit_rate`

## Library sketch

```rust
let mut vm = DeltaVm::load(&guest_wasm())?;
let root = vm.snapshot()?;
let branches = vm.fork(root, 100);
let step = vm.step(branches[0].id, "fill_page", &[0, 1])?;
vm.restore(root)?;
```

`step` looks up `(StateHash, action hash)` first. On a miss it restores that branch, calls the exported Wasm function, increments `wasm_executions_count`, snapshots, and stores the next state. On a hit it returns the cached next state and does not invoke Wasmtime.
