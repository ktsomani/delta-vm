//! Behavioral locks for delta restore, CAS dedup, and memoization.

use delta_vm::{guest_wasm, DeltaVm};
use std::sync::atomic::Ordering;

const MEMORY_BYTES: usize = 16 * 1024 * 1024;
const PAGE_SIZE: usize = 4096;

fn load_guest() -> DeltaVm {
    let vm = DeltaVm::load(&guest_wasm()).expect("wasmtime instantiates the built-in guest");
    assert_eq!(vm.memory().len(), MEMORY_BYTES);
    vm
}

#[test]
fn restore_writes_one_page_after_a_single_byte_store() {
    let mut vm = load_guest();
    let root = vm.snapshot().expect("root snapshot");
    let before = vm.memory().to_vec();
    assert_eq!(before.len(), MEMORY_BYTES);

    let addr = 123_456usize;
    vm.memory_mut()[addr] = before[addr] ^ 0xff;
    assert_ne!(vm.memory()[addr], before[addr]);

    vm.restore(root).expect("delta restore");

    assert_eq!(vm.pages_written_on_last_restore, 1);
    assert_eq!(vm.memory(), before.as_slice());
}

#[test]
fn fork_dedup_keeps_physical_ram_under_25mb_and_hashes_bytes_not_indices() {
    let mut vm = load_guest();
    let root = vm.snapshot().expect("root snapshot");
    let branches = vm.fork(root, 100);
    assert_eq!(branches.len(), 100);

    for (index, branch) in branches.iter().enumerate() {
        let step = vm
            .step(branch.id, "fill_page", &[index as i32, (index as i32) + 1])
            .expect("branch mutation");
        let diff = vm.diff(root, step.next_state).expect("state diff");
        assert_eq!(diff.changed_pages, vec![index]);
        assert!(diff.changed_files.is_empty());
    }

    let logical = 100 * vm.memory().len();
    assert!(logical > 1024 * 1024 * 1024);
    let physical = vm.cas().physical_bytes();
    assert_eq!(physical, vm.cas().unique_pages() * PAGE_SIZE);
    assert!(physical < 25 * 1024 * 1024);

    let twins = vm.fork(root, 2);
    let left = vm
        .step(twins[0].id, "fill_page", &[200, 0x42])
        .expect("left identical fill");
    let right = vm
        .step(twins[1].id, "fill_page", &[201, 0x42])
        .expect("right identical fill");
    let left_hash = vm
        .page_content_hash(left.next_state, 200)
        .expect("page 200");
    let right_hash = vm
        .page_content_hash(right.next_state, 201)
        .expect("page 201");
    assert_eq!(left_hash, right_hash);

    let zero = vm.page_content_hash(root, 0).expect("zero page");
    assert_ne!(left_hash, zero);
    assert!(vm.cas().physical_bytes() < 25 * 1024 * 1024);
}

#[test]
fn memoization_skips_the_second_wasmtime_execution() {
    let mut vm = load_guest();
    let root = vm.snapshot().expect("root snapshot");
    let branches = vm.fork(root, 2);

    let first = vm
        .step(branches[0].id, "fill_page", &[3, 9])
        .expect("first execution");
    let second = vm
        .step(branches[1].id, "fill_page", &[3, 9])
        .expect("memoized execution");

    assert!(!first.cache_hit);
    assert!(second.cache_hit);
    assert_eq!(first.next_state, second.next_state);
    assert_ne!(first.next_state, root);
    assert_eq!(first.output, second.output);
    assert_eq!(vm.wasm_executions_count.load(Ordering::SeqCst), 1);
    assert_eq!(vm.memory()[3 * PAGE_SIZE], 9);
    assert_eq!(vm.memory()[3 * PAGE_SIZE + PAGE_SIZE - 1], 9);
    assert_eq!(vm.memory()[2 * PAGE_SIZE], 0);
    assert_eq!(vm.memory()[4 * PAGE_SIZE], 0);
}
