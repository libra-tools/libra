//! Crash-safe atomic file writes with debug-only checkout fault-injection seam (I671-01).

use std::{io, path::Path};

pub use libra_core::utils::atomic_write::{
    init_sync_data_from_env, remove_durably, remove_file_allow_readonly, set_sync_data,
    sync_data_enabled,
};

#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomicWriteFailSeam {
    PreReplace,
    PostReplace,
}

#[cfg(debug_assertions)]
fn resolve_fail_seam(
    libra_test: Option<&str>,
    fail_mode: Option<&str>,
) -> Option<AtomicWriteFailSeam> {
    if libra_test != Some("1") {
        return None;
    }
    match fail_mode.map(str::trim) {
        Some("pre-replace") => Some(AtomicWriteFailSeam::PreReplace),
        Some("post-replace") => Some(AtomicWriteFailSeam::PostReplace),
        _ => None,
    }
}

fn write_atomic_with_seam(
    path: &Path,
    bytes: &[u8],
    fsync: bool,
    #[allow(unused_variables)] libra_test: Option<&str>,
    #[allow(unused_variables)] fail_mode: Option<&str>,
) -> io::Result<()> {
    #[cfg(debug_assertions)]
    let seam = resolve_fail_seam(libra_test, fail_mode);

    #[cfg(debug_assertions)]
    if matches!(seam, Some(AtomicWriteFailSeam::PreReplace)) {
        return Err(io::Error::other(
            "injected pre-replace atomic write failure",
        ));
    }

    #[cfg(debug_assertions)]
    let effective_fsync = if matches!(seam, Some(AtomicWriteFailSeam::PostReplace)) {
        false
    } else {
        fsync
    };
    #[cfg(not(debug_assertions))]
    let effective_fsync = fsync;

    libra_core::utils::atomic_write::write_atomic(path, bytes, effective_fsync)?;

    #[cfg(debug_assertions)]
    if matches!(seam, Some(AtomicWriteFailSeam::PostReplace)) {
        return Err(io::Error::other(
            "injected post-replace atomic write fsync failure",
        ));
    }

    Ok(())
}

/// Atomically write `bytes` to `path`.
///
/// In debug builds with `LIBRA_TEST=1`, honors `LIBRA_TEST_ATOMIC_WRITE_FAIL`
/// (`pre-replace` or `post-replace`) for integration-level durability fault
/// injection. Release builds and invocations without `LIBRA_TEST=1` ignore the
/// variable.
pub fn write_atomic(path: &Path, bytes: &[u8], fsync: bool) -> io::Result<()> {
    #[cfg(debug_assertions)]
    {
        let libra_test = std::env::var("LIBRA_TEST").ok();
        let fail_mode = std::env::var("LIBRA_TEST_ATOMIC_WRITE_FAIL").ok();
        write_atomic_with_seam(
            path,
            bytes,
            fsync,
            libra_test.as_deref(),
            fail_mode.as_deref(),
        )
    }
    #[cfg(not(debug_assertions))]
    {
        write_atomic_with_seam(path, bytes, fsync, None, None)
    }
}

#[cfg(test)]
#[test]
fn test_seam_ignored_without_libra_test() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("index");

    // Without LIBRA_TEST=1, both pre-replace and post-replace seam values must be ignored.
    write_atomic_with_seam(&target, b"first", true, None, Some("pre-replace"))?;
    assert_eq!(std::fs::read(&target)?, b"first");

    write_atomic_with_seam(&target, b"second", true, Some("0"), Some("post-replace"))?;
    assert_eq!(std::fs::read(&target)?, b"second");

    write_atomic_with_seam(&target, b"third", true, None, Some("post-replace"))?;
    assert_eq!(std::fs::read(&target)?, b"third");

    Ok(())
}
