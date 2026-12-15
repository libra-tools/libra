//! Core object load/save, commit resolution, index-entry verification, and
//! inverted promisor lazy-fetch port.

use std::{fs, io, path::Path, sync::OnceLock};

use git_internal::{errors::GitError, hash::ObjectHash, internal::object::ObjectTrait};

use crate::{
    internal::replace,
    utils::{client_storage::ClientStorage, util},
};

/// Cross-crate port implemented by root `libra` so `libra-core` object reads
/// can trigger promisor lazy-fetch without depending on `command::fetch`.
#[doc(hidden)]
pub trait CoreLazyFetchPort: Send + Sync {
    fn lazy_fetch_missing_object(&self, hash: &ObjectHash) -> Option<Vec<u8>>;
}

static LAZY_FETCH_PORT: OnceLock<&'static dyn CoreLazyFetchPort> = OnceLock::new();

/// Register the root-provided promisor lazy-fetch implementation.
///
/// Idempotent: subsequent calls after the first registration are no-ops.
#[doc(hidden)]
pub fn register_lazy_fetch_port(port: &'static dyn CoreLazyFetchPort) {
    let _ = LAZY_FETCH_PORT.set(port);
}

fn lazy_fetch_missing_object(hash: &ObjectHash) -> Option<Vec<u8>> {
    if util::is_lazy_fetch_suppressed()
        || matches!(
            crate::utils::read_policy::read_policy(),
            crate::utils::read_policy::ReadPolicy::LocalOnly
        )
    {
        return None;
    }
    LAZY_FETCH_PORT
        .get()
        .and_then(|port| port.lazy_fetch_missing_object(hash))
}

/// Try the promisor lazy fetch for `hash`; returns `true` when it landed.
pub fn try_lazy_fetch_object(hash: &ObjectHash) -> bool {
    lazy_fetch_missing_object(hash).is_some()
}

pub fn load_object<T>(hash: &ObjectHash) -> Result<T, GitError>
where
    T: ObjectTrait,
{
    let hash = replace::resolve(*hash);
    let storage = util::try_objects_storage().map_err(GitError::IOError)?;
    let data = match storage.get(&hash) {
        Ok(data) => data,
        Err(error) => match lazy_fetch_missing_object(&hash) {
            Some(data) => data,
            None => return Err(error),
        },
    };
    T::from_bytes(&data.to_vec(), hash)
}

pub fn load_object_raw<T>(hash: &ObjectHash) -> Result<T, GitError>
where
    T: ObjectTrait,
{
    let storage = util::try_objects_storage().map_err(GitError::IOError)?;
    let data = storage.get(hash)?;
    T::from_bytes(&data.to_vec(), *hash)
}

pub fn save_object<T>(object: &T, obj_id: &ObjectHash) -> Result<(), GitError>
where
    T: ObjectTrait,
{
    let storage = util::objects_storage()?;
    save_object_to_storage(&storage, object, obj_id)
}

pub fn save_object_to_storage<T>(
    storage: &ClientStorage,
    object: &T,
    obj_id: &ObjectHash,
) -> Result<(), GitError>
where
    T: ObjectTrait,
{
    let data = object.to_data()?;
    storage.put(obj_id, &data, object.get_type())?;
    Ok(())
}

pub async fn get_target_commit(
    branch_or_commit: &str,
) -> Result<ObjectHash, Box<dyn std::error::Error>> {
    util::get_commit_base(branch_or_commit)
        .await
        .map_err(|e| e.into())
}

/// Build an index entry whose volatile stat fields are kept only when proven to
/// match `pre_read`.
pub fn verified_index_entry(
    name: &Path,
    hash: ObjectHash,
    workdir: &Path,
    pre_read: Option<&fs::Metadata>,
) -> io::Result<git_internal::internal::index::IndexEntry> {
    use git_internal::internal::index::Time;

    let mut entry = git_internal::internal::index::IndexEntry::new_from_file(name, hash, workdir)?;
    crate::utils::index_path::canonicalize_entry(&mut entry);
    if !pre_read.is_some_and(|pre_read| entry_stat_matches_metadata(&entry, pre_read)) {
        entry.ctime = Time::from_system_time(std::time::UNIX_EPOCH);
        entry.mtime = Time::from_system_time(std::time::UNIX_EPOCH);
        entry.dev = 0;
        entry.ino = 0;
        entry.uid = 0;
        entry.gid = 0;
    }
    Ok(entry)
}

fn entry_stat_matches_metadata(
    entry: &git_internal::internal::index::IndexEntry,
    metadata: &fs::Metadata,
) -> bool {
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    fn stat_times(metadata: &fs::Metadata) -> (SystemTime, SystemTime) {
        use std::{os::unix::fs::MetadataExt, time::Duration};

        fn at(seconds: i64, nanos: i64) -> SystemTime {
            if seconds < 0 {
                return UNIX_EPOCH;
            }
            let nanos = u32::try_from(nanos)
                .ok()
                .filter(|nanos| *nanos < 1_000_000_000)
                .unwrap_or(0);
            UNIX_EPOCH + Duration::new(seconds as u64, nanos)
        }
        (
            at(metadata.ctime(), metadata.ctime_nsec()),
            at(metadata.mtime(), metadata.mtime_nsec()),
        )
    }
    #[cfg(not(unix))]
    fn stat_times(metadata: &fs::Metadata) -> (SystemTime, SystemTime) {
        (
            metadata
                .created()
                .or_else(|_| metadata.modified())
                .unwrap_or(UNIX_EPOCH),
            metadata
                .modified()
                .or_else(|_| metadata.created())
                .unwrap_or(UNIX_EPOCH),
        )
    }

    let (ctime, mtime) = stat_times(metadata);
    crate::utils::stat_diff::entry_stat_matches(entry, ctime, mtime, metadata.len())
}
