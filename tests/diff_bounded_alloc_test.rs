//! Peak heap allocation tests for bounded MCP diff (`MC-37` AC-7 & AC-8).
//!
//! Uses a dedicated integration test binary with a counting `#[global_allocator]`
//! so allocator instrumentation does not perturb any other test target.
#![recursion_limit = "256"]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering},
};

use git_internal::internal::{
    index::{Index, IndexEntry},
    object::blob::Blob,
};
use libra::{
    command::diff::{DiffArgs, run_diff_for_service_bounded},
    utils::{object_ext::BlobExt, path, test},
};
use tempfile::tempdir;

struct CountingAllocator;

static CURRENT_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn record_alloc(size: usize) {
    let current = CURRENT_BYTES.fetch_add(size, Ordering::Relaxed) + size;
    PEAK_BYTES.fetch_max(current, Ordering::Relaxed);
}

fn record_dealloc(size: usize) {
    // Saturating decrement guards against any allocation observed before
    // counter initialization.
    let _ = CURRENT_BYTES.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        Some(cur.saturating_sub(size))
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        record_dealloc(layout.size());
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                record_alloc(new_size - layout.size());
            } else {
                record_dealloc(layout.size() - new_size);
            }
        }
        new_ptr
    }
}

/// Serialize tests within this dedicated allocator binary without adding
/// `#[serial]` attributes that would require `tests/SERIAL_REGISTRY.tsv` edits.
static ALLOC_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const PEAK_HEAP_LIMIT_BYTES: usize = 16 * 1024 * 1024;

async fn setup_staged_fixture(paths: Vec<String>) -> (tempfile::TempDir, test::ChangeDirGuard) {
    let temp = tempdir().expect("tempdir");
    test::setup_with_new_libra_in(temp.path()).await;
    let guard = test::ChangeDirGuard::new(temp.path());

    let content = "line\n";
    let blob = Blob::from_content(content);
    blob.try_save().expect("save blob");
    let size = u32::try_from(content.len()).expect("content size fits u32");

    let mut index = Index::new();
    for name in paths {
        index.add(IndexEntry::new_from_blob(name, blob.id, size));
    }
    index.save(path::index()).expect("save index");
    // Drop index and paths before returning so measurement starts cleanly from
    // the pre-generated on-disk fixture.
    drop(index);
    (temp, guard)
}

#[tokio::test]
async fn peak_heap_with_long_paths() {
    let _lock = ALLOC_TEST_LOCK.lock().await;
    let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);

    let seg = "d".repeat(199);
    let prefix: String = (0..19).map(|_| format!("{seg}/")).collect();
    let paths: Vec<String> = (0..1500)
        .map(|i| {
            let mut p = format!("{prefix}f{i:04}_");
            while p.len() < 4000 {
                p.push('p');
            }
            p
        })
        .collect();
    let (_temp, _guard) = setup_staged_fixture(paths).await;

    let baseline = CURRENT_BYTES.load(Ordering::SeqCst);
    PEAK_BYTES.store(baseline, Ordering::SeqCst);

    let output = run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
        .await
        .expect("bounded staged diff");

    let peak_delta = PEAK_BYTES.load(Ordering::SeqCst).saturating_sub(baseline);
    assert!(
        output.files_omitted > 0,
        "1500 long-path files must trigger entry budget omission"
    );
    assert!(
        peak_delta <= PEAK_HEAP_LIMIT_BYTES,
        "peak heap delta for 1500 long paths exceeded 16 MiB: {peak_delta} bytes"
    );
}

#[tokio::test]
async fn peak_heap_with_escaped_paths() {
    let _lock = ALLOC_TEST_LOCK.lock().await;
    let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);

    let ctrl = "\x01\x02\x03\x04\x05\x06\x07\x08".repeat(40);
    let paths: Vec<String> = (0..3000)
        .map(|i| format!("esc/{ctrl}_{i:04}.txt"))
        .collect();
    let (_temp, _guard) = setup_staged_fixture(paths).await;

    let baseline = CURRENT_BYTES.load(Ordering::SeqCst);
    PEAK_BYTES.store(baseline, Ordering::SeqCst);

    let output = run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
        .await
        .expect("bounded staged diff");

    let peak_delta = PEAK_BYTES.load(Ordering::SeqCst).saturating_sub(baseline);
    assert!(
        output.files_omitted > 0,
        "3000 escaped-path files must trigger entry budget omission"
    );
    assert!(
        peak_delta <= PEAK_HEAP_LIMIT_BYTES,
        "peak heap delta for 3000 escaped paths exceeded 16 MiB: {peak_delta} bytes"
    );
}
