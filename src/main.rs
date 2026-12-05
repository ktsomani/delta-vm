//! `delta-vm bench` measures snapshot, fork, deduplicated RAM, delta restore,
//! and trajectory memoization against a real Wasmtime guest.

use clap::{Parser, Subcommand};
use delta_vm::{guest_wasm, DeltaVm, VmError};
use std::sync::atomic::Ordering;
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "delta-vm",
    about = "Content-addressed, time-traveling WebAssembly execution engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Snapshot a 16MB guest, fork branches, memoize duplicate actions, and rewind.
    Bench {
        /// Number of logical branches forked from the root snapshot.
        #[arg(long, default_value_t = 100)]
        branches: usize,
    },
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Bench { branches } => bench(branches),
    };
    if let Err(err) = result {
        eprintln!("delta-vm: {err}");
        std::process::exit(1);
    }
}

fn bench(branches: usize) -> Result<(), VmError> {
    let wasm = guest_wasm();
    let mut vm = DeltaVm::load(&wasm)?;
    let memory_bytes = vm.memory().len();
    let page_count = memory_bytes / 4096;
    if branches > page_count {
        return Err(VmError::new(format!(
            "branch count {branches} exceeds guest page count {page_count}"
        )));
    }

    vm.write_file(
        "agent/manifest.txt",
        format!("delta-vm branches={branches} memory={memory_bytes}\n").as_bytes(),
    );
    let manifest = vm
        .read_file("agent/manifest.txt")
        .ok_or_else(|| VmError::new("manifest vanished from the virtual filesystem"))?;

    let snapshot_started = Instant::now();
    let root = vm.snapshot()?;
    let snapshot_latency_us = snapshot_started.elapsed().as_micros();

    let fork_started = Instant::now();
    let handles = vm.fork(root, branches);
    let fork_latency_us = fork_started.elapsed().as_micros();

    let mut memo_hits: u64 = 0;
    let mut memo_misses: u64 = 0;
    let mut first_branch_state = None;
    for (index, handle) in handles.iter().enumerate() {
        let value = i32::try_from(index + 1).unwrap_or(i32::MAX);
        let step = vm.step(handle.id, "fill_page", &[index as i32, value])?;
        if step.cache_hit {
            memo_hits += 1;
        } else {
            memo_misses += 1;
        }
        if index == 0 {
            first_branch_state = Some(step.next_state);
        }
    }

    let duplicates = vm.fork(root, branches);
    for (index, handle) in duplicates.iter().enumerate() {
        let value = i32::try_from(index + 1).unwrap_or(i32::MAX);
        let step = vm.step(handle.id, "fill_page", &[index as i32, value])?;
        if step.cache_hit {
            memo_hits += 1;
        } else {
            memo_misses += 1;
        }
    }

    let sample_diff = match first_branch_state {
        Some(state) => vm.diff(root, state)?,
        None => vm.diff(root, root)?,
    };

    vm.restore(root)?;

    let logical_ram_bytes = memory_bytes.saturating_mul(branches);
    let physical_ram_bytes = vm.cas().physical_bytes();
    let unique_pages = vm.cas().unique_pages();
    let pages_written = vm.pages_written_on_last_restore;
    let wasm_executions = vm.wasm_executions_count.load(Ordering::SeqCst);
    let memo_total = memo_hits + memo_misses;
    let memo_hit_rate = if memo_total == 0 {
        0.0
    } else {
        memo_hits as f64 / memo_total as f64
    };

    println!("delta-vm bench");
    println!("guest_wasm_bytes: {}", wasm.len());
    println!("guest_memory_bytes: {memory_bytes}");
    println!("manifest_bytes: {}", manifest.len());
    println!("branches: {branches}");
    println!("root_state: {root}");
    println!("snapshot_latency_us: {snapshot_latency_us}");
    println!("fork_latency_us: {fork_latency_us}");
    println!("logical_ram_bytes: {logical_ram_bytes}");
    println!("physical_dedup_ram_bytes: {physical_ram_bytes}");
    println!("unique_pages: {unique_pages}");
    println!("pages_written_on_last_restore: {pages_written}");
    println!("wasm_executions_count: {wasm_executions}");
    println!("memo_hits: {memo_hits}");
    println!("memo_misses: {memo_misses}");
    println!("memo_hit_rate: {memo_hit_rate:.6}");
    println!(
        "sample_branch_changed_pages: {}",
        sample_diff.changed_pages.len()
    );
    println!(
        "sample_branch_changed_files: {}",
        sample_diff.changed_files.len()
    );
    Ok(())
}
