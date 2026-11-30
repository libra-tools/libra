//! Shared `test-bridge-hooks` seam slots used by status observation and bridge tests.
//!
//! All slots exist ONLY under `#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]`
//! so release and default builds carry zero fault-injection state.

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
use std::path::{Path, PathBuf};

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static CLASSIFICATION_WINDOW_REWRITE: std::sync::Mutex<Option<PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static CLASSIFICATION_WINDOW_DIRECTORY: std::sync::Mutex<Option<PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FORCED_CAPTURE_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FORCED_RECAPTURE_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FORCED_ENTRY_FAILURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FORCE_OBSERVATION_ROOT_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FORCED_VANISHING_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FORCED_WORKTREE_METADATA_FAILURE: std::sync::Mutex<Option<PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static REMOVE_AFTER_STAGED_CAPTURE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static CLASSIFICATION_DIGEST_WINDOW_REWRITE: std::sync::Mutex<Option<PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static STAGED_ABSENCE_RECREATE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
fn forced_path_matches(seam: &std::sync::Mutex<Option<PathBuf>>, path: &Path) -> bool {
    let mut guard = seam.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_deref() != Some(path) {
        return false;
    }
    *guard = None;
    true
}

/// Test seam: rewrite a path between the classification read and the verification of its observation.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_classification_window_rewrite_for_test(path: Option<PathBuf>) {
    *CLASSIFICATION_WINDOW_REWRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

/// Test seam: replace a path with a directory between the classification read and the verification.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_classification_window_directory_for_test(path: Option<PathBuf>) {
    *CLASSIFICATION_WINDOW_DIRECTORY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

/// Fire the classification window rewrite/directory seams if armed.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn rewrite_in_classification_window() {
    if let Some(path) = CLASSIFICATION_WINDOW_DIRECTORY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::create_dir_all(&path);
    }
    let Some(path) = CLASSIFICATION_WINDOW_REWRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    else {
        return;
    };
    let _ = std::fs::write(path, b"changed during the status scan\n");
}

#[cfg(not(all(feature = "test-bridge-hooks", debug_assertions)))]
pub fn rewrite_in_classification_window() {}

/// Test seam: make the content capture of a path fail.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_forced_capture_failure_for_test(path: Option<PathBuf>) {
    *FORCED_CAPTURE_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn take_forced_capture_failure(path: &Path) -> bool {
    forced_path_matches(&FORCED_CAPTURE_FAILURE, path)
}

/// Test seam: make the capture of an already observed path fail.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_forced_recapture_failure_for_test(path: Option<PathBuf>) {
    *FORCED_RECAPTURE_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn take_forced_recapture_failure(path: &Path) -> bool {
    forced_path_matches(&FORCED_RECAPTURE_FAILURE, path)
}

/// Test seam: make the metadata capture of a path fail.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_forced_entry_failure_for_test(path: Option<PathBuf>) {
    *FORCED_ENTRY_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn take_forced_entry_failure(path: &Path) -> bool {
    forced_path_matches(&FORCED_ENTRY_FAILURE, path)
}

/// Test seam: make the observation root unpinnable.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_force_observation_root_failure_for_test(enabled: bool) {
    FORCE_OBSERVATION_ROOT_FAILURE.store(enabled, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn take_force_observation_root_failure() -> bool {
    FORCE_OBSERVATION_ROOT_FAILURE.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Test seam: make a path vanish while its identity is captured.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_forced_vanishing_path_for_test(path: Option<PathBuf>) {
    *FORCED_VANISHING_PATH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn take_forced_vanishing_path(path: &Path) -> bool {
    forced_path_matches(&FORCED_VANISHING_PATH, path)
}

/// Test seam: make the worktree metadata read of a path fail.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_forced_worktree_metadata_failure_for_test(path: Option<PathBuf>) {
    *FORCED_WORKTREE_METADATA_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn take_forced_worktree_metadata_failure(path: &Path) -> bool {
    forced_path_matches(&FORCED_WORKTREE_METADATA_FAILURE, path)
}

/// Test seam: remove a path after the staged capture.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_remove_after_staged_capture_for_test(path: Option<PathBuf>) {
    *REMOVE_AFTER_STAGED_CAPTURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn remove_after_staged_capture() {
    let Some(path) = REMOVE_AFTER_STAGED_CAPTURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    else {
        return;
    };
    let _ = std::fs::remove_file(path);
}

#[cfg(not(all(feature = "test-bridge-hooks", debug_assertions)))]
pub fn remove_after_staged_capture() {}

/// Test seam: rewrite a changed file after the second classification hash.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_classification_digest_window_rewrite_for_test(path: Option<PathBuf>) {
    *CLASSIFICATION_DIGEST_WINDOW_REWRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn rewrite_after_second_classification_hash() {
    let Some(path) = CLASSIFICATION_DIGEST_WINDOW_REWRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    else {
        return;
    };
    let _ = std::fs::write(path, b"changed after the second classification hash\\n");
}

#[cfg(not(all(feature = "test-bridge-hooks", debug_assertions)))]
pub fn rewrite_after_second_classification_hash() {}

/// Test seam: recreate a staged deletion before the untracked walk observes it.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn set_staged_absence_recreate_for_test(path: Option<PathBuf>) {
    *STAGED_ABSENCE_RECREATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub fn recreate_staged_absence_before_untracked_walk() {
    let Some(path) = STAGED_ABSENCE_RECREATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    else {
        return;
    };
    let _ = std::fs::write(path, b"recreated before untracked walk\n");
}

#[cfg(not(all(feature = "test-bridge-hooks", debug_assertions)))]
pub fn recreate_staged_absence_before_untracked_walk() {}
