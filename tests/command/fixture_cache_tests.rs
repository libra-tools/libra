use std::process::{Child, Command, ExitStatus};

use super::*;
use crate::command::{assert_cli_success, run_libra_command_with_env};

fn test_cache() -> (TempDir, Cache) {
    #[cfg(unix)]
    let parent = {
        use std::os::unix::fs::PermissionsExt;

        Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
            .unwrap()
    };
    #[cfg(not(unix))]
    let parent = private_tempdir().unwrap();
    let cache_parent = parent.path().canonicalize().unwrap();
    #[cfg(windows)]
    let cache_parent = {
        let private = cache_parent.join("private");
        libra_core::utils::windows_fs::create_private_directory(&private).unwrap();
        private
    };
    let cache = Cache::open(cache_parent.join("cache")).unwrap();
    (parent, cache)
}

#[test]
fn disable_flag_uses_only_truthy_values() {
    for value in ["1", "True", "YES", " on "] {
        assert!(is_true(Some(OsStr::new(value))));
    }
    for value in ["0", "false", "", "no", "off", "other"] {
        assert!(!is_true(Some(OsStr::new(value))));
    }
    assert!(!is_true(None));
}

#[test]
fn builder_change_invalidates_all_derived_keys() {
    let source = include_bytes!("tag_test.rs");
    let modified =
        std::str::from_utf8(source)
            .unwrap()
            .replacen("write c1 f", "changed F1 input", 1);
    assert_ne!(source.as_slice(), modified.as_bytes());
    let binary = blake3::hash(b"cli");
    for name in [
        "tag533_f1",
        "tag533_fn",
        "tag533_fsig",
        "tag533_fsig_with_bad",
        "tag533_fsort",
    ] {
        let original = fixture_key(
            name,
            &[source, b"input"],
            StorageBackendKind::Sqlite,
            binary,
        );
        assert_ne!(
            original,
            fixture_key(
                name,
                &[modified.as_bytes(), b"input"],
                StorageBackendKind::Sqlite,
                binary
            )
        );
        assert_ne!(
            original,
            fixture_key(
                name,
                &[source, b"other input"],
                StorageBackendKind::Sqlite,
                binary
            )
        );
        assert_ne!(
            original,
            fixture_key(name, &[source, b"input"], StorageBackendKind::Redb, binary)
        );
        assert_ne!(
            original,
            fixture_key(
                name,
                &[source, b"input"],
                StorageBackendKind::Sqlite,
                blake3::hash(b"new cli")
            )
        );
    }
}

#[test]
fn cli_digest_detects_in_place_change_with_same_size_and_mtime() {
    let parent = tempfile::tempdir().unwrap();
    let binary = parent.path().join("binary");
    fs::write(&binary, "old").unwrap();
    let mtime = fs::metadata(&binary).unwrap().modified().unwrap();
    let old = binary_digest(&binary).unwrap();
    let mut file = File::create(&binary).unwrap();
    file.write_all(b"new").unwrap();
    file.set_modified(mtime).unwrap();
    assert_eq!(fs::metadata(&binary).unwrap().modified().unwrap(), mtime);
    drop(file);
    assert_ne!(old, binary_digest(&binary).unwrap());
}

#[cfg(unix)]
#[test]
fn rejects_untrusted_roots_and_linked_payloads() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (parent, _cache) = test_cache();
    let path = parent.path().canonicalize().unwrap();
    let public = path.join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(Cache::open(public.clone()).is_err());
    assert!(Cache::open(public.join("cache")).is_err());
    let linked = path.join("linked");
    symlink(&public, &linked).unwrap();
    assert!(Cache::open(linked.clone()).is_err());
    assert!(Cache::open(linked.join("cache")).is_err());

    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    symlink(&public, source.path().join("escape")).unwrap();
    assert!(copy_tree(source.path(), target.path(), false).is_err());
    assert!(!target.path().join("escape").exists());
}

fn skeleton() -> TempDir {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join(".libra-test-home/.libra/vault-keys")).unwrap();
    fs::create_dir(repo.path().join(".libra")).unwrap();
    fs::write(repo.path().join(".libra/libra.db"), "fake test db").unwrap();
    fs::write(repo.path().join(".libra/vault.db"), "fake test vault").unwrap();
    fs::write(
        repo.path()
            .join(".libra-test-home/.libra/vault-keys/test-id"),
        "fake test key",
    )
    .unwrap();
    repo
}

#[test]
fn damaged_entry_rebuilds_and_unsafe_publication_returns_fresh() {
    let (_parent, cache) = test_cache();
    let backend = StorageBackendKind::Sqlite;
    let key = blake3::hash(b"repair");
    let entry = cache.root.join(key.to_hex().as_str());
    let build = || {
        let repo = skeleton();
        fs::write(repo.path().join("work"), "valid").unwrap();
        repo
    };
    cache.materialize("repair", &key, backend, build).unwrap();
    fs::write(entry.join("repo/work"), "wrong").unwrap();
    let fixed = cache.materialize("repair", &key, backend, build).unwrap();
    assert_eq!(fs::read(fixed.path().join("work")).unwrap(), b"valid");
    cache
        .materialize("repair", &key, backend, || panic!("repair should be a hit"))
        .unwrap();

    let key = blake3::hash(b"wal");
    let wal = ".libra-test-home/.libra/config.db-wal";
    let fresh = cache
        .materialize("wal", &key, backend, || {
            let repo = skeleton();
            fs::write(repo.path().join(wal), "pending journal").unwrap();
            repo
        })
        .unwrap();
    assert!(fresh.path().join(wal).is_file());
    assert!(!cache.root.join(key.to_hex().as_str()).exists());
}

#[test]
fn retention_removes_expired_entries_without_unlinking_locks() {
    let (_parent, cache) = test_cache();
    let key = blake3::hash(b"expired entry").to_hex();
    let entry = cache.root.join(key.as_str());
    let file = File::create(&entry).unwrap();
    file.set_modified(SystemTime::now() - RETENTION - Duration::from_secs(60))
        .unwrap();
    drop(file);

    let lock = cache.entry_lock(&key).unwrap();
    acquire(&lock, true).unwrap();
    cache.sweep();
    assert!(entry.is_file(), "an active reader prevents eviction");
    drop(lock);

    fs::remove_file(cache.root.join("sweep-stamp")).unwrap();
    cache.sweep();
    assert!(!entry.exists());
    assert!(cache.root.join(format!("lock-{}", &key[..2])).is_file());
}

const WORKER_TEST: &str = "command::fixture_cache::tests::fixture_cache_worker";
const WORKER_KEY: &[u8] = b"multi-process lock test";

#[test]
#[ignore = "subprocess entry point for fixture cache lock tests"]
fn fixture_cache_worker() {
    let Some(root) = env::var_os("LIBRA_FIXTURE_LOCK_TEST_ROOT") else {
        return;
    };
    let cache = Cache::open(PathBuf::from(root)).unwrap();
    let key = blake3::hash(WORKER_KEY);
    if env::var_os("LIBRA_FIXTURE_LOCK_TEST_HOLD").is_some() {
        let lock = cache.entry_lock(&key.to_hex()).unwrap();
        acquire(&lock, false).unwrap();
        fs::create_dir(cache.root.join(format!("stage-{}-abandoned", key.to_hex()))).unwrap();
        fs::write(cache.root.join("holder-ready"), "").unwrap();
        thread::sleep(Duration::from_secs(60));
        return;
    }
    cache
        .materialize("workers", &key, StorageBackendKind::Sqlite, || {
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(cache.root.join("builder-ran"))
                .expect("only one worker may build");
            thread::sleep(Duration::from_millis(120));
            skeleton()
        })
        .unwrap();
}

fn spawn_worker(cache: &Cache, hold: bool) -> Child {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", WORKER_TEST])
        .env("LIBRA_FIXTURE_LOCK_TEST_ROOT", &cache.root)
        .env_remove("LIBRA_FIXTURE_LOCK_TEST_HOLD");
    if hold {
        command.env("LIBRA_FIXTURE_LOCK_TEST_HOLD", "1");
    }
    command.spawn().unwrap()
}

fn reap(child: &mut Child, deadline: Instant) -> ExitStatus {
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("fixture worker failed to finish before the deadline");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn concurrent_workers_publish_once() {
    let (_parent, cache) = test_cache();
    let mut workers: Vec<_> = (0..4).map(|_| spawn_worker(&cache, false)).collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    for worker in &mut workers {
        assert!(reap(worker, deadline).success());
    }
    assert!(cache.root.join("builder-ran").exists());
    assert!(
        cache
            .root
            .join(blake3::hash(WORKER_KEY).to_hex().as_str())
            .join(READY)
            .exists()
    );
}

#[test]
fn killed_lock_holder_allows_another_worker_to_publish() {
    let (_parent, cache) = test_cache();
    let mut holder = spawn_worker(&cache, true);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cache.root.join("holder-ready").is_file() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let mut successor = spawn_worker(&cache, false);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(cache.root.join("holder-ready").is_file());
    assert!(reap(&mut successor, Instant::now() + Duration::from_secs(5)).success());
    assert!(cache.root.join("builder-ran").exists());
    assert!(
        !cache
            .root
            .join(format!(
                "stage-{}-abandoned",
                blake3::hash(WORKER_KEY).to_hex()
            ))
            .exists()
    );
}

#[test]
fn cached_cli_repos_preserve_backend_vault_and_write_isolation() {
    let (_parent, cache) = test_cache();
    for backend in [StorageBackendKind::Sqlite, StorageBackendKind::Redb]
        .into_iter()
        .filter(|backend| backend.is_compiled())
    {
        let cli = |repo: &Path, args: &[&str]| {
            let output = run_libra_command_with_env(
                args,
                repo,
                &[("LIBRA_STORAGE_BACKEND", backend.as_str())],
            );
            assert_cli_success(&output, &format!("{backend} {args:?}"));
            output.stdout
        };
        let key = fixture_key("dual-backend", &[], backend, blake3::hash(b"test"));
        let fresh = cache
            .materialize("dual-backend", &key, backend, || {
                let repo = tempfile::tempdir().unwrap();
                cli(repo.path(), &["init"]);
                cli(repo.path(), &["config", "user.name", "Test User"]);
                cli(repo.path(), &["config", "user.email", "test@example.com"]);
                fs::write(repo.path().join("tracked"), b"initial\n").unwrap();
                cli(repo.path(), &["add", "tracked"]);
                cli(repo.path(), &["commit", "-m", "base", "--no-verify"]);
                cli(repo.path(), &["tag", "-s", "-m", "template", "template"]);
                repo
            })
            .unwrap();
        let warm = || {
            cache
                .materialize("dual-backend", &key, backend, || {
                    panic!("expected cache hit")
                })
                .unwrap()
        };
        let first = warm();
        let second = warm();
        for repo in [&first, &second] {
            validate_layout(repo.path(), backend).unwrap();
            assert_eq!(
                cli(repo.path(), &["show-ref"]),
                cli(fresh.path(), &["show-ref"])
            );
            cli(repo.path(), &["tag", "-v", "template"]);
        }
        thread::scope(|scope| {
            scope.spawn(|| cli(first.path(), &["tag", "-s", "-m", "one", "one"]));
            scope.spawn(|| cli(second.path(), &["tag", "-s", "-m", "two", "two"]));
        });
        for (repo, own, other) in [(&first, "one", "two"), (&second, "two", "one")] {
            assert_eq!(
                cli(repo.path(), &["tag", "-l", own]),
                format!("{own}\n").as_bytes()
            );
            assert!(cli(repo.path(), &["tag", "-l", other]).is_empty());
            cli(repo.path(), &["tag", "-v", own]);
        }
        let pristine = warm();
        assert_eq!(cli(pristine.path(), &["tag", "-l"]), b"template\n");
    }
}

#[test]
fn expanded_family_sources_and_parameters_invalidate_keys() {
    let binary = blake3::hash(b"cli");
    let families: [(&str, &[u8]); 4] = [
        ("rebase-success", include_bytes!("rebase_test.rs")),
        (
            "format-patch-subjects",
            include_bytes!("format_patch_test.rs"),
        ),
        (
            "cherry-pick-conflict",
            include_bytes!("cherry_pick_test.rs"),
        ),
        ("log-lo-f1", include_bytes!("log_test.rs")),
    ];
    for (name, source) in families {
        let mut mutated = source.to_vec();
        mutated.push(b'\n');
        let base = fixture_key(
            name,
            &[source, b"a", b"bc"],
            StorageBackendKind::Sqlite,
            binary,
        );
        assert_ne!(
            base,
            fixture_key(
                name,
                &[&mutated, b"a", b"bc"],
                StorageBackendKind::Sqlite,
                binary
            )
        );
        // Framed inputs prevent boundary collisions (`["a", "bc"]` vs `["ab", "c"]`).
        assert_ne!(
            base,
            fixture_key(
                name,
                &[source, b"ab", b"c"],
                StorageBackendKind::Sqlite,
                binary
            )
        );
        assert_ne!(
            base,
            fixture_key(
                name,
                &[source, b"a", b"bc"],
                StorageBackendKind::Redb,
                binary
            )
        );
    }
}

#[test]
fn shared_base_fixtures_preserve_isolation_and_backend() {
    let (_parent, cache) = test_cache();
    for backend in [StorageBackendKind::Sqlite, StorageBackendKind::Redb]
        .into_iter()
        .filter(|backend| backend.is_compiled())
    {
        let cli = |repo: &Path, args: &[&str]| {
            let output = run_libra_command_with_env(
                args,
                repo,
                &[("LIBRA_STORAGE_BACKEND", backend.as_str())],
            );
            assert_cli_success(&output, &format!("{backend} {args:?}"));
            output.stdout
        };
        let key = fixture_key("shared-committed-repo", &[], backend, blake3::hash(b"base"));
        let built = cache
            .materialize("shared-committed-repo", &key, backend, || {
                let repo = tempfile::tempdir().unwrap();
                cli(repo.path(), &["init"]);
                cli(repo.path(), &["config", "user.name", "Test User"]);
                cli(repo.path(), &["config", "user.email", "test@example.com"]);
                fs::write(repo.path().join("tracked.txt"), "tracked\n").unwrap();
                cli(repo.path(), &["add", "tracked.txt"]);
                cli(repo.path(), &["commit", "-m", "base", "--no-verify"]);
                repo
            })
            .unwrap();
        let copy_a = cache
            .materialize("shared-committed-repo", &key, backend, || {
                panic!("expected warm hit for shared-committed-repo")
            })
            .unwrap();
        let copy_b = cache
            .materialize("shared-committed-repo", &key, backend, || {
                panic!("expected warm hit for shared-committed-repo")
            })
            .unwrap();
        validate_layout(copy_a.path(), backend).unwrap();
        validate_layout(copy_b.path(), backend).unwrap();
        assert_eq!(
            cli(copy_a.path(), &["rev-parse", "HEAD"]),
            cli(built.path(), &["rev-parse", "HEAD"])
        );
        fs::write(copy_a.path().join("extra.txt"), "only in a\n").unwrap();
        cli(copy_a.path(), &["add", "extra.txt"]);
        cli(copy_a.path(), &["commit", "-m", "only a", "--no-verify"]);
        assert_ne!(
            cli(copy_a.path(), &["rev-parse", "HEAD"]),
            cli(copy_b.path(), &["rev-parse", "HEAD"])
        );
        assert!(!copy_b.path().join("extra.txt").exists());
    }
}

#[test]
fn wave2_family_sources_parameters_and_vault_mode_invalidate_keys() {
    let binary = blake3::hash(b"cli");
    let families: [(&str, &[u8]); 3] = [
        ("pull-pl-f1", include_bytes!("pull_test.rs")),
        ("checkout-csr12-libra", include_bytes!("checkout_test.rs")),
        ("diff-t4047-dirstat-libra", include_bytes!("diff_test.rs")),
    ];
    for (name, source) in families {
        let mut mutated = source.to_vec();
        mutated.push(b'\n');
        let base = fixture_key_with_vault(
            name,
            &[source, &[0u8]],
            StorageBackendKind::Sqlite,
            true,
            binary,
        );
        assert_ne!(
            base,
            fixture_key_with_vault(
                name,
                &[&mutated, &[0u8]],
                StorageBackendKind::Sqlite,
                true,
                binary,
            )
        );
        assert_ne!(
            base,
            fixture_key_with_vault(
                name,
                &[source, &[1u8]],
                StorageBackendKind::Sqlite,
                true,
                binary,
            )
        );
        assert_ne!(
            base,
            fixture_key_with_vault(
                name,
                &[source, &[0u8]],
                StorageBackendKind::Sqlite,
                false,
                binary,
            )
        );
        assert_ne!(
            base,
            fixture_key_with_vault(
                name,
                &[source, &[0u8]],
                StorageBackendKind::Redb,
                true,
                binary,
            )
        );
    }
}

#[test]
fn vaultless_fixtures_preserve_dual_backend_isolation_and_reject_unexpected_vault() {
    let (_parent, cache) = test_cache();
    for backend in [StorageBackendKind::Sqlite, StorageBackendKind::Redb]
        .into_iter()
        .filter(|backend| backend.is_compiled())
    {
        let cli = |repo: &Path, args: &[&str]| {
            let output = run_libra_command_with_env(
                args,
                repo,
                &[("LIBRA_STORAGE_BACKEND", backend.as_str())],
            );
            assert_cli_success(&output, &format!("{backend} {args:?}"));
            output.stdout
        };
        let storage = FixtureStorage {
            backend,
            repo: "subrepo",
            home: "_home",
        };
        let key =
            fixture_key_with_vault("wave2-vaultless", &[], storage, false, blake3::hash(b"v"));
        let built = cache
            .materialize_with_vault("wave2-vaultless", &key, storage, false, || {
                let root = tempfile::tempdir().unwrap();
                let repo = root.path().join("subrepo");
                fs::create_dir_all(&repo).unwrap();
                cli(&repo, &["init", "--vault", "false"]);
                cli(&repo, &["config", "user.name", "Test User"]);
                cli(&repo, &["config", "user.email", "test@example.com"]);
                fs::write(repo.join("f.txt"), "base\n").unwrap();
                cli(&repo, &["add", "f.txt"]);
                cli(&repo, &["commit", "-m", "base", "--no-verify"]);
                root
            })
            .unwrap();
        let copy_a = cache
            .materialize_with_vault("wave2-vaultless", &key, storage, false, || {
                panic!("expected warm hit for wave2-vaultless")
            })
            .unwrap();
        let copy_b = cache
            .materialize_with_vault("wave2-vaultless", &key, storage, false, || {
                panic!("expected warm hit for wave2-vaultless")
            })
            .unwrap();
        validate_layout_with_vault(copy_a.path(), storage, false).unwrap();
        validate_layout_with_vault(copy_b.path(), storage, false).unwrap();
        assert_eq!(
            cli(&copy_a.path().join("subrepo"), &["rev-parse", "HEAD"]),
            cli(&built.path().join("subrepo"), &["rev-parse", "HEAD"])
        );
        fs::write(copy_a.path().join("subrepo/only_a.txt"), "a\n").unwrap();
        cli(&copy_a.path().join("subrepo"), &["add", "only_a.txt"]);
        cli(
            &copy_a.path().join("subrepo"),
            &["commit", "-m", "only a", "--no-verify"],
        );
        assert_ne!(
            cli(&copy_a.path().join("subrepo"), &["rev-parse", "HEAD"]),
            cli(&copy_b.path().join("subrepo"), &["rev-parse", "HEAD"])
        );
        assert!(!copy_b.path().join("subrepo/only_a.txt").exists());

        // Unexpected `.libra/vault.db` in a vaultless layout must fail validation.
        fs::write(copy_b.path().join("subrepo/.libra/vault.db"), "unexpected").unwrap();
        assert!(validate_layout_with_vault(copy_b.path(), storage, false).is_err());
    }
}

#[test]
fn multi_repo_fixtures_validate_every_repo_and_frame_extra_repos_into_key() {
    let binary = blake3::hash(b"multi");
    let storage = FixtureStorage {
        backend: StorageBackendKind::Sqlite,
        repo: "d",
        home: "_home",
    };
    let with_up = fixture_key_spec(
        "pull-pl-f2",
        &[],
        LayoutSpec::new(storage, &["up"], false),
        binary,
    );
    let without_extra = fixture_key_spec(
        "pull-pl-f2",
        &[],
        LayoutSpec::new(storage, &[], false),
        binary,
    );
    let with_other = fixture_key_spec(
        "pull-pl-f2",
        &[],
        LayoutSpec::new(storage, &["child"], false),
        binary,
    );
    let source_collision_probe = fixture_key_spec(
        "pull-pl-f2",
        &[b"up"],
        LayoutSpec::new(storage, &[], false),
        binary,
    );
    assert_ne!(with_up, without_extra);
    assert_ne!(with_up, with_other);
    assert_ne!(with_up, source_collision_probe);

    let (_parent, cache) = test_cache();
    for backend in [StorageBackendKind::Sqlite, StorageBackendKind::Redb]
        .into_iter()
        .filter(|backend| backend.is_compiled())
    {
        let cli = |repo: &Path, args: &[&str]| {
            let output = run_libra_command_with_env(
                args,
                repo,
                &[("LIBRA_STORAGE_BACKEND", backend.as_str())],
            );
            assert_cli_success(&output, &format!("{backend} {args:?}"));
            output.stdout
        };
        let storage = FixtureStorage {
            backend,
            repo: "d",
            home: "_home",
        };
        let spec = LayoutSpec::new(storage, &["up"], false);
        let key = fixture_key_spec("wave2-multi-repo", &[], spec, binary);
        let _built = cache
            .materialize_spec("wave2-multi-repo", &key, spec, || {
                let root = tempfile::tempdir().unwrap();
                for sub in ["up", "d"] {
                    let repo = root.path().join(sub);
                    fs::create_dir_all(&repo).unwrap();
                    cli(&repo, &["init", "--vault", "false"]);
                    cli(&repo, &["config", "user.name", "Test User"]);
                    cli(&repo, &["config", "user.email", "test@example.com"]);
                    fs::write(repo.join("f.txt"), format!("{sub}\n")).unwrap();
                    cli(&repo, &["add", "f.txt"]);
                    cli(&repo, &["commit", "-m", sub, "--no-verify"]);
                }
                root
            })
            .unwrap();

        let copy = cache
            .materialize_spec("wave2-multi-repo", &key, spec, || {
                panic!("expected warm hit for wave2-multi-repo")
            })
            .unwrap();
        validate_layout_spec(copy.path(), spec).unwrap();

        // Planting an unexpected vault.db in the secondary repo must fail validation.
        let secondary_vault = copy.path().join("up/.libra/vault.db");
        fs::write(&secondary_vault, "unexpected").unwrap();
        assert!(
            validate_layout_spec(copy.path(), spec).is_err(),
            "{backend}: unexpected vault.db in secondary repo must fail validation"
        );
        fs::remove_file(&secondary_vault).unwrap();
        validate_layout_spec(copy.path(), spec).unwrap();

        // Removing the backend database in the secondary repo must fail validation.
        match backend {
            StorageBackendKind::Sqlite => {
                fs::remove_file(copy.path().join("up/.libra/libra.db")).unwrap();
            }
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    let git = libra::storage::runtime::resolve_repo_git_redb_path(
                        &copy.path().join("up/.libra"),
                    )
                    .unwrap();
                    fs::remove_file(git).unwrap();
                }
            }
        }
        assert!(
            validate_layout_spec(copy.path(), spec).is_err(),
            "{backend}: missing backend DB in secondary repo must fail validation"
        );
    }
}
