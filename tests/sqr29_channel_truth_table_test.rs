#[path = "helpers/gc14.rs"]
mod gc14;

use libra_core::storage::{
    StorageBackendKind as Kind,
    backend::{has_redb_default, has_stable_channel},
    has_redb_backend, has_sqlite_backend,
};

#[test]
fn sqr29_recipes_and_live_default() -> std::io::Result<()> {
    use Kind::{Redb, Sqlite};
    let live = (
        has_sqlite_backend(),
        has_redb_backend(),
        has_stable_channel(),
        has_redb_default(),
    );
    assert_eq!(
        live,
        (
            cfg!(feature = "storage-sqlite"),
            cfg!(feature = "storage-redb"),
            cfg!(feature = "stable-channel"),
            cfg!(feature = "redb-default")
        )
    );
    let mut matched = false;
    for (caps, channel, engine) in [
        ((true, true, true, false), "stable", Sqlite),
        ((true, true, false, false), "beta", Redb),
        ((true, false, false, false), "stable", Sqlite),
        ((true, true, true, true), "stable", Redb),
        ((false, true, false, false), "beta", Redb),
        ((false, true, true, false), "stable", Redb),
        ((false, true, true, true), "stable", Redb),
        ((true, false, true, false), "stable", Sqlite),
        ((true, true, false, true), "beta", Redb),
        ((false, true, false, true), "beta", Redb),
    ] {
        let (s, r, stable, default) = caps;
        assert_eq!(
            Kind::compiled_default_for_caps(s, r, stable, default),
            engine
        );
        assert_eq!(
            Kind::compiled_release_channel_for_caps(s, r, stable, default),
            channel
        );
        if caps != live {
            continue;
        }
        matched = true;
        assert_eq!(Kind::compiled_default(), engine);
        assert_eq!(Kind::compiled_release_channel(), channel);
        let env = gc14::Gc14TestEnv::new()?;
        let dir = tempfile::tempdir_in(env.root())?;
        assert_eq!(
            Kind::resolve_with_capabilities(dir.path(), None, s, r).unwrap(),
            engine
        );
        let first = format!("libra {}\n", env!("CARGO_PKG_VERSION"));
        for (flag, expected) in [
            ("-V", first.clone()),
            (
                "--version",
                format!("{first}channel: {channel} (default storage: {engine})\n"),
            ),
        ] {
            let out = env.probe(&[flag])?;
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, expected.as_bytes());
        }
        for args in [&["init"][..], &["rev-parse", "--show-toplevel"]] {
            let output = env
                .command(dir.path(), args)
                .env_remove("LIBRA_STORAGE_BACKEND")
                .output()?;
            assert!(output.status.success(), "{args:?}: {output:?}");
        }
        let authority =
            libra_core::storage::manifest::detect_storage_authority(&dir.path().join(".libra"))
                .unwrap();
        assert_eq!(authority.backend(), Some(engine));
    }
    assert!(matched);
    Ok(())
}
