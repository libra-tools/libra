//! Canonical repository-relative path keys for the index.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use git_internal::internal::index::IndexEntry;

pub fn normalize(path: &str) -> Cow<'_, str> {
    #[cfg(windows)]
    if path.contains('\\') {
        return Cow::Owned(path.replace('\\', "/"));
    }
    Cow::Borrowed(path)
}

pub fn key_from_path(path: &Path) -> Option<String> {
    path.to_str().map(|path| normalize(path).into_owned())
}

/// Convert a canonical index path into a native worktree path.
///
/// The index key must remain `/`-separated, but filesystem APIs on Windows
/// expect native separators.
pub fn native_path(path: &Path) -> PathBuf {
    let text = normalize(&path.to_string_lossy()).into_owned();
    PathBuf::from(text.replace('/', std::path::MAIN_SEPARATOR_STR))
}

pub fn canonicalize_entry(entry: &mut IndexEntry) {
    let name = normalize(&entry.name).into_owned();
    if name != entry.name {
        entry.name = name;
        entry.flags.name_length = entry.name.len() as u16;
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use git_internal::internal::index::Index;
    use git_internal::{hash::ObjectHash, internal::index::IndexEntry};

    use super::*;

    fn hash() -> ObjectHash {
        let bytes = vec![1; git_internal::hash::get_hash_kind().size()];
        ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &bytes).expect("hash")
    }

    #[cfg(windows)]
    #[test]
    fn normalizes_windows_separators() {
        assert_eq!(normalize(r"alpha\beta\file.txt"), "alpha/beta/file.txt");
        assert_eq!(normalize("alpha/beta/file.txt"), "alpha/beta/file.txt");
        assert_eq!(
            key_from_path(Path::new(r"alpha\beta\file.txt")).as_deref(),
            Some("alpha/beta/file.txt")
        );
    }

    #[cfg(windows)]
    #[test]
    fn canonicalizes_entry() {
        let mut entry = IndexEntry::new_from_blob(r"alpha\beta\file.txt".to_string(), hash(), 0);
        canonicalize_entry(&mut entry);
        assert_eq!(entry.name, "alpha/beta/file.txt");
        assert_eq!(entry.flags.name_length, entry.name.len() as u16);
        let mut index = Index::new();
        index.add(entry);
        assert!(index.get("alpha/beta/file.txt", 0).is_some());
    }

    #[cfg(not(windows))]
    #[test]
    fn preserves_literal_backslashes_on_unix() {
        let literal = r"alpha\beta\file.txt";
        assert_eq!(normalize(literal), literal);
        assert_eq!(key_from_path(Path::new(literal)).as_deref(), Some(literal));
        let mut entry = IndexEntry::new_from_blob(literal.to_string(), hash(), 0);
        canonicalize_entry(&mut entry);
        assert_eq!(entry.name, literal);
    }
}
