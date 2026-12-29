use libra_core::storage::{
    StorageBackendKind as Kind,
    manifest::{detect_storage_authority, resolve_storage_layout},
};

use crate::command::{assert_cli_success, run_libra_command};

fn recipe() -> (&'static str, Kind) {
    let redb = cfg!(feature = "storage-redb");
    let stable = cfg!(feature = "stable-channel");
    let channel = if redb && !stable { "beta" } else { "stable" };
    let sqlite =
        cfg!(feature = "storage-sqlite") && (!redb || (stable && !cfg!(feature = "redb-default")));
    (channel, if sqlite { Kind::Sqlite } else { Kind::Redb })
}

#[test]
fn sqr29_short_and_long_version_match_recipe() {
    let dir = tempfile::tempdir().unwrap();
    let (channel, default) = recipe();
    assert_eq!(Kind::compiled_release_channel(), channel);
    assert_eq!(Kind::compiled_default(), default);
    let first = format!("libra {}\n", env!("CARGO_PKG_VERSION"));
    for (flag, expected) in [
        ("-V", first.clone()),
        (
            "--version",
            format!("{first}channel: {channel} (default storage: {default})\n"),
        ),
    ] {
        let output = run_libra_command(&[flag], dir.path());
        assert_cli_success(&output, flag);
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(output.stderr.is_empty(), "{output:?}");
    }
}

#[test]
fn sqr487_init_and_reopen_match_default_authority() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join(".libra");
    let (_, expected) = recipe();
    assert_eq!(Kind::compiled_default(), expected);
    for cmd in ["init", "status"] {
        assert_cli_success(&run_libra_command(&[cmd], dir.path()), cmd);
        let authority = detect_storage_authority(&storage).unwrap();
        assert_eq!(authority.backend(), Some(expected));
        let db = match resolve_storage_layout(&storage).unwrap() {
            Some(layout) => layout.git_db_path,
            None => {
                assert_eq!(expected, Kind::Sqlite);
                storage.join("libra.db")
            }
        };
        assert!(db.is_file(), "missing {}", db.display());
    }
}
