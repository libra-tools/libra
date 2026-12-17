//! Core pack-index (`.idx` v1/v2) builder primitives shared by `pack_writer`,
//! `local` storage, and `command::index_pack`.

pub mod support;
pub mod v1;
pub mod v2;

use std::{io::Read, path::Path};

use git_internal::{errors::GitError, hash::HashKind};
pub use v1::{build_index_v1, build_index_v1_inner};
pub use v2::{build_index_v2, build_index_v2_inner};

use crate::utils::{
    atomic_write::write_atomic,
    client_storage::ClientStorage,
    thin_pack::{ThinPackLimits, complete_thin_pack_bytes_with_limits_and_budget},
};

/// Complete a thin pack file on disk in place (`index-pack --stdin --fix-thin`)
/// by resolving external `REF_DELTA` bases from `storage` (loose objects and
/// existing packfiles), appending those bases to the pack stream, updating the
/// pack object count header, and recalculating the trailing checksum.
///
/// Returns `Ok(true)` if external bases were appended and written, `Ok(false)`
/// if the pack was already self-contained.
pub fn complete_thin_pack_file(
    pack_file: &str,
    storage: Option<&ClientStorage>,
    hash_kind: HashKind,
) -> Result<bool, GitError> {
    complete_thin_pack_file_with_limits(pack_file, storage, hash_kind, ThinPackLimits::default())
}

/// Complete a thin pack file on disk in place under explicit [`ThinPackLimits`].
pub fn complete_thin_pack_file_with_limits(
    pack_file: &str,
    storage: Option<&ClientStorage>,
    hash_kind: HashKind,
    limits: ThinPackLimits,
) -> Result<bool, GitError> {
    let pack_path = Path::new(pack_file);
    let file = std::fs::File::open(pack_path)?;
    let meta_len = file.metadata()?.len();
    let max_input_u64 = u64::try_from(limits.max_input_bytes).unwrap_or(u64::MAX);
    if meta_len > max_input_u64 {
        return Err(GitError::InvalidPackFile(format!(
            "thin pack file '{}' size {} exceeds limit of {} bytes",
            pack_path.display(),
            meta_len,
            limits.max_input_bytes
        )));
    }

    let mut pack_bytes = Vec::new();
    let initial_cap = usize::try_from(meta_len)
        .unwrap_or(limits.max_input_bytes)
        .min(limits.max_input_bytes)
        .min(1024 * 1024);
    pack_bytes.try_reserve(initial_cap).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory to allocate thin pack input buffer".into())
    })?;
    let mut reader = file.take(max_input_u64.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if pack_bytes.len().saturating_add(n) > limits.max_input_bytes {
            return Err(GitError::InvalidPackFile(format!(
                "thin pack file '{}' exceeds input limit of {} bytes",
                pack_path.display(),
                limits.max_input_bytes
            )));
        }
        pack_bytes.try_reserve(n).map_err(|_| {
            GitError::InvalidPackFile("insufficient memory while reading thin pack input".into())
        })?;
        pack_bytes.extend_from_slice(&buf[..n]);
    }
    // Windows cannot replace the pack file while this read handle is still
    // open, even though the completed bytes are already in memory.
    drop(reader);

    let completed = complete_thin_pack_bytes_with_limits_and_budget(
        &pack_bytes,
        hash_kind,
        limits,
        |base_oid, remaining_decoded| {
            let Some(store) = storage else {
                return Err(GitError::ObjectNotFound(base_oid.to_string()));
            };
            let limit_u64 = u64::try_from(remaining_decoded).unwrap_or(u64::MAX);
            let (data, obj_type) = store.get_typed_with_limit(base_oid, limit_u64)?;
            Ok((obj_type, data))
        },
    )?;
    if let Some(updated_bytes) = completed {
        write_atomic(pack_path, &updated_bytes, true)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::object::types::ObjectType,
    };

    use super::*;
    use crate::utils::thin_pack::{ThinPackEntry, delta_encode, encode_thin_pack};

    #[test]
    fn complete_thin_pack_file_enforces_input_size_limit_before_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pack_path = dir.path().join("oversized.pack");
        std::fs::write(&pack_path, vec![b'P'; 256]).expect("write pack fixture");

        let limits = ThinPackLimits {
            max_input_bytes: 128,
            ..ThinPackLimits::default()
        };
        let err = complete_thin_pack_file_with_limits(
            pack_path.to_str().expect("utf8 path"),
            None,
            HashKind::Sha1,
            limits,
        )
        .expect_err("oversized pack file must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_))
                && err.to_string().contains("exceeds limit of 128 bytes"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn complete_thin_pack_file_completes_thin_pack_and_bounds_external_base_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("mkdir objects");
        let storage = ClientStorage::try_init(objects_dir).expect("init client storage");

        let base_bytes = b"thin-pack external base blob payload\n".repeat(16);
        let base_oid =
            ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, &base_bytes)
                .expect("hash base");
        storage
            .put(&base_oid, &base_bytes, ObjectType::Blob)
            .expect("store base blob");

        let mut derived_bytes = base_bytes.clone();
        derived_bytes.extend_from_slice(b"derived suffix\n");
        let derived_oid = ObjectHash::from_type_and_data_for_kind(
            HashKind::Sha1,
            ObjectType::Blob,
            &derived_bytes,
        )
        .expect("hash derived");
        let delta = delta_encode(&base_bytes, &derived_bytes);

        let thin_pack = encode_thin_pack(&[ThinPackEntry {
            hash: derived_oid,
            obj_type: ObjectType::Blob,
            data: delta,
            delta_base: Some(base_oid),
        }])
        .expect("encode thin pack");

        let pack_path = dir.path().join("thin.pack");
        std::fs::write(&pack_path, &thin_pack).expect("write thin pack");

        // Decoded budget too small to materialize external base must fail closed
        // without rewriting the pack file.
        let tight_limits = ThinPackLimits {
            max_decoded_bytes: base_bytes.len() / 2,
            ..ThinPackLimits::default()
        };
        let err = complete_thin_pack_file_with_limits(
            pack_path.to_str().expect("utf8 path"),
            Some(&storage),
            HashKind::Sha1,
            tight_limits,
        )
        .expect_err("decoded budget smaller than external base must fail closed");
        assert!(
            err.to_string().contains("exceeds") || err.to_string().contains("unresolved"),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            std::fs::read(&pack_path).expect("read unmodified thin pack"),
            thin_pack,
            "failed completion must not modify thin pack on disk"
        );

        // Normal completion appends the external base and subsequent call is a no-op.
        let completed = complete_thin_pack_file(
            pack_path.to_str().expect("utf8 path"),
            Some(&storage),
            HashKind::Sha1,
        )
        .expect("complete thin pack");
        assert!(completed, "first completion must append external base");
        let second = complete_thin_pack_file(
            pack_path.to_str().expect("utf8 path"),
            Some(&storage),
            HashKind::Sha1,
        )
        .expect("already-complete pack should return Ok(false)");
        assert!(!second, "completed pack must already be self-contained");
    }
}
