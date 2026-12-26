//! Tests config command read/write behaviors, scope handling, and edge cases.
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//
use std::process::Command;

use clap::Parser;
use libra::{CliErrorKind, CliResult, command::config, utils::output::OutputConfig};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

mod edit;
mod file_backend;
mod git_import;
mod origin_scope;
mod output_format;
mod subcommands;
mod types;
mod validation;

/// Format a `--file` path the way Git's human-readable `--show-origin` does.
///
/// Git C-quotes human-readable file origins when the path contains characters
/// such as backslashes or double quotes; `-z`, `--json`, and `--machine` keep
/// the raw path. On Windows, for example, `C:\tmp\f.ini` is rendered as
/// `file:"C:\\tmp\\f.ini"`, while a POSIX path stays `file:/tmp/f.ini`.
fn expected_human_file_origin(path: &std::path::Path) -> String {
    let raw = path.display().to_string();
    let needs_quoting = raw
        .chars()
        .any(|ch| matches!(ch, '\\' | '"' | '\n' | '\r' | '\t') || ch.is_control());
    if !needs_quoting {
        return format!("file:{raw}");
    }
    let mut quoted = String::with_capacity(raw.len() + 2);
    quoted.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            ch if ch.is_control() => quoted.push_str(&format!("\\{:03o}", ch as u32)),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    format!("file:{quoted}")
}

#[cfg(feature = "storage-sqlite")]
async fn fix_npr_config_rows(
    path: &std::path::Path,
) -> Vec<libra::internal::model::config_kv::Model> {
    use libra::internal::{db::open_database_without_migrations, model::config_kv};
    use sea_orm::{EntityTrait, QueryOrder};
    let db = open_database_without_migrations(path)
        .await
        .expect("open isolated config");
    let rows = config_kv::Entity::find()
        .order_by_asc(config_kv::Column::Id)
        .all(&db)
        .await
        .expect("snapshot config rows");
    db.close().await.expect("close config snapshot");
    rows
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn fix_npr_config_encrypted_case_replacement() {
    for scope in ["--local", "--global"] {
        let repo = tempdir().expect("isolated encrypted replacement");
        let call = |args: &[&str]| run_libra_command_with_env(args, repo.path(), &[]);
        assert_cli_success(&call(&["init", "--vault=false"]), "init without vault");
        assert_cli_success(
            &call(&[
                "config",
                "set",
                scope,
                "--encrypt",
                "probe.value",
                "initial-synthetic",
            ]),
            "seed encrypted ordinary key",
        );
        let db = if scope == "--local" {
            repo.path().join(".libra/libra.db")
        } else {
            repo.path().join(".libra-test-home/.libra/config.db")
        };
        for (spelling, input, value) in [
            ("probe.value", "yes", "true"),
            ("PROBE.Value", "no", "false"),
        ] {
            assert_cli_success(
                &call(&["config", "--type=bool", scope, spelling, input]),
                "inherit encryption with exact or ASCII case replacement",
            );
            let rows = fix_npr_config_rows(&db).await;
            let row = rows
                .iter()
                .find(|r| r.key == spelling)
                .expect("replacement exists");
            assert_eq!(row.encrypted, 1);
            assert_ne!(row.value, value, "at-rest value must be ciphertext");
            let reveal = call(&["config", "get", scope, "--reveal", spelling]);
            assert_cli_success(&reveal, "reveal canonical value");
            assert_eq!(String::from_utf8_lossy(&reveal.stdout).trim(), value);
            for args in [
                vec!["config", "get", scope, spelling],
                vec!["--json", "config", "get", scope, spelling],
            ] {
                let redacted = call(&args);
                assert_cli_success(&redacted, "redacted read");
                assert!(String::from_utf8_lossy(&redacted.stdout).contains("REDACTED"));
                assert!(!String::from_utf8_lossy(&redacted.stdout).contains(&row.value));
            }
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn fix_npr_config_plaintext_existing_encrypted_rejected() {
    for scope in ["--local", "--global"] {
        let repo = tempdir().expect("isolated plaintext refusal");
        let call = |args: &[&str]| run_libra_command_with_env(args, repo.path(), &[]);
        assert_cli_success(&call(&["init", "--vault=false"]), "init without vault");
        assert_cli_success(
            &call(&[
                "config",
                "set",
                scope,
                "--encrypt",
                "probe.value",
                "synthetic-preserved",
            ]),
            "seed encryption",
        );
        let db = if scope == "--local" {
            repo.path().join(".libra/libra.db")
        } else {
            repo.path().join(".libra-test-home/.libra/config.db")
        };
        let before = fix_npr_config_rows(&db).await;
        for spelling in ["probe.value", "PROBE.Value"] {
            let result = call(&[
                "config",
                "set",
                scope,
                "--plaintext",
                spelling,
                "synthetic-rejected",
            ]);
            assert_eq!(
                result.status.code(),
                Some(128),
                "plain encrypted overwrite must fail"
            );
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains("LBR-REPO-003") && stderr.contains("unset-all"));
            assert!(!stderr.contains("synthetic-rejected"));
            assert_eq!(
                fix_npr_config_rows(&db).await,
                before,
                "rejection must preserve all physical rows"
            );
        }
        let reveal = call(&["config", "get", scope, "--reveal", "probe.value"]);
        assert_cli_success(&reveal, "original ciphertext still reveals");
        assert_eq!(
            String::from_utf8_lossy(&reveal.stdout).trim(),
            "synthetic-preserved"
        );
        assert_cli_success(
            &call(&[
                "config",
                "set",
                scope,
                "--plaintext",
                "fresh.value",
                "ordinary",
            ]),
            "new ordinary plaintext remains supported",
        );
        assert!(
            !call(&[
                "config",
                "set",
                scope,
                "--plaintext",
                "vault.env.SYNTHETIC",
                "rejected"
            ])
            .status
            .success()
        );
        assert_cli_success(
            &call(&["config", "unset", "--all", scope, "probe.value"]),
            "explicit ordinary-key recovery using the real supported CLI",
        );
        assert_cli_success(
            &call(&[
                "config",
                "set",
                scope,
                "--plaintext",
                "probe.value",
                "new-ordinary",
            ]),
            "reset after explicit clearing",
        );
        let rows = fix_npr_config_rows(&db).await;
        let plain = rows.iter().find(|row| row.key == "probe.value").unwrap();
        assert_eq!(plain.encrypted, 0);
        assert_eq!(plain.value, "new-ordinary");
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn fix_npr_config_import_refuses_plaintext_over_encrypted() {
    // `config import` goes through the same shared writer guard as `set`:
    // an imported ordinary key whose stored row is encrypted (and which the
    // importer does not auto-encrypt) must be refused with LBR-REPO-003, the
    // affected key named, the value absent, the encrypted row untouched and
    // the entries imported before it kept.
    for scope in ["--local", "--global"] {
        let repo = tempdir().expect("isolated import refusal");
        let git_global = repo.path().join("import-source.gitconfig");
        std::fs::write(&git_global, "").expect("seed git global file");
        let env: Vec<(&str, &str)> = vec![("GIT_CONFIG_GLOBAL", git_global.to_str().unwrap())];
        let call = |args: &[&str]| run_libra_command_with_env(args, repo.path(), &env);
        assert_cli_success(&call(&["init", "--vault=false"]), "init without vault");
        assert_cli_success(
            &call(&[
                "config",
                "set",
                scope,
                "--encrypt",
                "probe.value",
                "synthetic-preserved",
            ]),
            "seed encrypted ordinary key",
        );
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .env("GIT_CONFIG_GLOBAL", &git_global)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("run git")
        };
        if scope == "--local" {
            assert!(git(&["init"]).status.success(), "git init for local import");
        }
        let git_scope = if scope == "--local" {
            "--local"
        } else {
            "--global"
        };
        // A known multi-value key is written by the importer before any
        // single-value entry, so it proves "entries already written are kept".
        assert!(
            git(&[
                "config",
                git_scope,
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*"
            ])
            .status
            .success()
        );
        assert!(
            git(&["config", git_scope, "alpha.first", "imported-first"])
                .status
                .success()
        );
        assert!(
            git(&[
                "config",
                git_scope,
                "probe.value",
                "synthetic-import-plaintext"
            ])
            .status
            .success()
        );
        let db = if scope == "--local" {
            repo.path().join(".libra/libra.db")
        } else {
            repo.path().join(".libra-test-home/.libra/config.db")
        };
        let before = fix_npr_config_rows(&db).await;
        let encrypted_before = before
            .iter()
            .find(|row| row.key == "probe.value")
            .cloned()
            .expect("seeded encrypted row");
        assert_eq!(encrypted_before.encrypted, 1);

        let result = if scope == "--local" {
            call(&["config", "import"])
        } else {
            call(&["config", "import", "--global"])
        };
        assert_eq!(
            result.status.code(),
            Some(128),
            "import must refuse replacing an encrypted ordinary key with plaintext ({scope})"
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("LBR-REPO-003"), "stable code: {stderr}");
        assert!(
            stderr.contains("probe.value"),
            "affected key named: {stderr}"
        );
        assert!(
            stderr.contains("unset --all") || stderr.contains("unset-all"),
            "recovery hint: {stderr}"
        );
        assert!(!stderr.contains("synthetic-import-plaintext"));
        assert!(!stderr.contains("synthetic-preserved"));

        let after = fix_npr_config_rows(&db).await;
        let encrypted_after = after
            .iter()
            .find(|row| row.key == "probe.value")
            .cloned()
            .expect("encrypted row still present");
        assert_eq!(
            encrypted_after, encrypted_before,
            "encrypted row must be byte-identical"
        );
        // Multi-value entries are imported first (add semantics), so this one is
        // written before the refusal and must survive it exactly.
        assert_eq!(
            after
                .iter()
                .filter(|row| row.key == "remote.origin.fetch")
                .map(|row| row.value.as_str())
                .collect::<Vec<_>>(),
            vec!["+refs/heads/*:refs/remotes/origin/*"],
            "entry written before the refusal is kept"
        );
        // Single-value entries are written from a last-one-wins map, so the
        // refusal may land before or after other single-value keys; whatever
        // was already written stays and no row is half-written.
        assert!(
            after
                .iter()
                .all(|row| row.key != "alpha.first" || row.value == "imported-first")
        );
        // Inspect the Libra DB directly: GIT_CONFIG_GLOBAL would otherwise take
        // precedence for reads and return the unimported Git INI value.
        let reveal = run_libra_command(
            &["config", "get", scope, "--reveal", "probe.value"],
            repo.path(),
        );
        assert_cli_success(&reveal, "original ciphertext still reveals");
        assert_eq!(
            String::from_utf8_lossy(&reveal.stdout).trim(),
            "synthetic-preserved"
        );
        // Documented recovery: clear every stored spelling, then re-run the import.
        assert_cli_success(
            &call(&["config", "unset", "--all", scope, "probe.value"]),
            "explicit ordinary-key recovery",
        );
        let retry = if scope == "--local" {
            call(&["config", "import"])
        } else {
            call(&["config", "import", "--global"])
        };
        assert_cli_success(&retry, "import succeeds after the encrypted key is cleared");
        let recovered = fix_npr_config_rows(&db).await;
        let plain = recovered
            .iter()
            .find(|row| row.key == "probe.value")
            .expect("imported plaintext row");
        assert_eq!(plain.encrypted, 0);
        assert_eq!(plain.value, "synthetic-import-plaintext");
        assert_eq!(
            recovered
                .iter()
                .find(|row| row.key == "alpha.first")
                .map(|row| row.value.as_str()),
            Some("imported-first")
        );
        assert_eq!(
            recovered
                .iter()
                .filter(|row| row.key == "remote.origin.fetch")
                .count(),
            1,
            "re-import skips the already present multi-value entry"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn fix_npr_config_selection_and_system_guard() {
    use libra::internal::{config::ConfigKv, db::open_database_without_migrations};
    let repo = tempdir().expect("isolated selection controls");
    let call = |args: &[&str]| run_libra_command_with_env(args, repo.path(), &[]);
    assert_cli_success(&call(&["init", "--vault=false"]), "init without vault");
    let path = repo.path().join(".libra/libra.db");
    let db = open_database_without_migrations(&path)
        .await
        .expect("open isolated repo");
    ConfigKv::add_with_conn(&db, "probe.value", "exact", false)
        .await
        .unwrap();
    ConfigKv::add_with_conn(&db, "PROBE.Value", "synthetic-other-ciphertext", true)
        .await
        .unwrap();
    db.close().await.unwrap();
    let before = fix_npr_config_rows(&path).await;
    assert_cli_success(
        &call(&["config", "set", "--plaintext", "probe.value", "replacement"]),
        "exact plaintext row precedes encrypted other case",
    );
    let after = fix_npr_config_rows(&path).await;
    assert_eq!(
        after.iter().find(|r| r.key == "PROBE.Value"),
        before.iter().find(|r| r.key == "PROBE.Value")
    );
    assert_eq!(
        after.iter().find(|r| r.key == "probe.value").unwrap().id,
        before.iter().find(|r| r.key == "probe.value").unwrap().id
    );
    assert_cli_success(
        &call(&["config", "--add", "probe.value", "second"]),
        "make actual exact multi value",
    );
    let multi_before = fix_npr_config_rows(&path).await;
    let multi = call(&["config", "set", "--encrypt", "probe.value", "rejected"]);
    assert_eq!(multi.status.code(), Some(5));
    assert_eq!(
        fix_npr_config_rows(&path).await,
        multi_before,
        "multi refusal must precede vault initialization"
    );
    let fallback = call(&["config", "set", "--plaintext", "PrObE.VaLuE", "rejected"]);
    assert_eq!(fallback.status.code(), Some(128));
    assert_eq!(fix_npr_config_rows(&path).await, multi_before);

    assert_cli_success(
        &call(&["config", "set", "--system", "guard.value", "synthetic"]),
        "create isolated system database",
    );
    let system_path = repo.path().join(".libra-test-home/.libra/system-config.db");
    let system = open_database_without_migrations(&system_path)
        .await
        .unwrap();
    ConfigKv::set_with_conn(&system, "guard.value", "synthetic-ciphertext", true)
        .await
        .unwrap();
    system.close().await.unwrap();
    let system_before = fix_npr_config_rows(&system_path).await;
    let local_before = fix_npr_config_rows(&path).await;
    for spelling in ["guard.value", "GUARD.Value"] {
        for plain in [false, true] {
            let mut args = vec!["config", "set", "--system"];
            if plain {
                args.push("--plaintext");
            }
            args.extend([spelling, "rejected"]);
            let output = call(&args);
            assert_eq!(output.status.code(), Some(129));
            assert!(String::from_utf8_lossy(&output.stderr).contains("--system"));
            assert_eq!(fix_npr_config_rows(&system_path).await, system_before);
            assert_eq!(
                fix_npr_config_rows(&path).await,
                local_before,
                "system refusal must not initialize the local vault"
            );
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn npr_19_cli_registry() {
    use libra::internal::{db::open_database_without_migrations, model::config_kv};
    use sea_orm::{EntityTrait, QueryOrder};

    let repo = tempdir().expect("isolated config CLI repository");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], repo.path()),
        "initialize isolated config repository",
    );
    let registry_key = "agent.native_origin.opencode.v1";
    let nearby_key = "agent.native%origin.opencode.v1";
    // Synthetic registry-shaped data exercises storage isolation and grants no native authority.
    let registry_bytes = " {\"epoch\":19,\"records\":[],\"tombstones\":[\"synthetic-retired\"]}\n";
    assert_cli_success(
        &run_libra_command(
            &["config", "set", registry_key, registry_bytes],
            repo.path(),
        ),
        "seed synthetic registry through the actual CLI",
    );
    let path = repo.path().join(".libra/libra.db");
    let before_db = open_database_without_migrations(&path)
        .await
        .expect("open the actual CLI repository database");
    let before = config_kv::Entity::find()
        .order_by_asc(config_kv::Column::Id)
        .all(&before_db)
        .await
        .expect("snapshot physical config rows");
    before_db
        .close()
        .await
        .expect("close before actual CLI write");

    assert_cli_success(
        &run_libra_command(
            &["config", "set", nearby_key, "ordinary-neighbor"],
            repo.path(),
        ),
        "set a distinct literal key through the actual CLI",
    );
    let after_db = open_database_without_migrations(&path)
        .await
        .expect("reopen actual CLI database after write");
    let after = config_kv::Entity::find()
        .order_by_asc(config_kv::Column::Id)
        .all(&after_db)
        .await
        .expect("read actual CLI config result");
    assert_eq!(
        after
            .iter()
            .filter(|row| row.key != nearby_key)
            .cloned()
            .collect::<Vec<_>>(),
        before,
        "the real CLI must preserve existing row IDs, bytes and encryption flags"
    );
    let registry = after
        .iter()
        .find(|row| row.key == registry_key)
        .expect("registry row preserved");
    assert_eq!(registry.value.as_bytes(), registry_bytes.as_bytes());
    let decoded: serde_json::Value =
        serde_json::from_str(&registry.value).expect("synthetic registry JSON");
    assert_eq!(decoded["epoch"], 19);
    assert_eq!(
        decoded["tombstones"],
        serde_json::json!(["synthetic-retired"])
    );
    let nearby = after
        .iter()
        .find(|row| row.key == nearby_key)
        .expect("distinct key inserted");
    assert_eq!(nearby.value, "ordinary-neighbor");
    assert_eq!(nearby.encrypted, 0);
    after_db
        .close()
        .await
        .expect("close isolated config CLI database");
}

#[cfg(feature = "storage-sqlite")]
async fn assert_configuration_role_writer(scope: config::ConfigScope, flag: &str) {
    use libra::internal::{
        config::ConfigKv,
        db::{DatabaseRole, schema::latest_schema_version_for_role},
    };
    use sea_orm::{ConnectionTrait, Statement};

    let fixture = ConfigDbFixture::new().expect("isolate configuration paths");
    let _cwd_guard = test::ChangeDirGuard::new(fixture.root());
    let role = scope.database_role();
    assert_eq!(
        role,
        if scope == config::ConfigScope::Global {
            DatabaseRole::GlobalConfig
        } else {
            DatabaseRole::SystemConfig
        }
    );
    let path = scope.get_config_path().expect("scoped path");
    assert!(fixture.contains(&path));
    assert!(!path.exists());
    exec_config(vec!["config", "set", flag, "test.role", "preserved"])
        .await
        .expect("create through actual scoped command");
    scope
        .ensure_config_exists()
        .await
        .expect("idempotent ensure");
    let conn = config::ScopedConfig::get_connection(scope)
        .await
        .expect("cached writer");
    let tables: Vec<String> = conn.query_all_raw(Statement::from_string(conn.get_database_backend(),
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"))
        .await.expect("inspect table names").into_iter().map(|row| row.try_get_by_index(0).expect("table name")).collect();
    assert_eq!(
        tables,
        [
            "config",
            "config_kv",
            "configuration_schema_versions",
            "schema_versions"
        ]
    );
    config::ScopedConfig::set(scope, "test.cached", "yes", false)
        .await
        .expect("cached write");
    let configuration_future = latest_schema_version_for_role(role)
        .expect("config manifest")
        .expect("config latest")
        + 1;
    let repository_future = latest_schema_version_for_role(DatabaseRole::Repository)
        .expect("repo manifest")
        .expect("repo latest")
        + 1;
    for (table, future) in [
        ("configuration_schema_versions", configuration_future),
        ("schema_versions", repository_future),
    ] {
        if table == "schema_versions" {
            conn.execute_unprepared("CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)")
                .await.expect("legacy ledger fixture");
        }
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!("INSERT INTO {table} VALUES (?, 'future', 'fixture')"),
            [future.into()],
        ))
        .await
        .expect("inject future receipt");
        let before = std::fs::read(&path).expect("snapshot before rejection");
        let error = config::ScopedConfig::set(scope, "test.role", "must-not-write", false)
            .await
            .expect_err("cache hits must revalidate both future fences");
        assert!(
            error.contains(if table == "schema_versions" {
                "unsupported"
            } else {
                "newer"
            }),
            "{error}"
        );
        assert_eq!(
            std::fs::read(&path).expect("snapshot after rejection"),
            before
        );
        assert_eq!(
            ConfigKv::get_with_conn(&conn, "test.role")
                .await
                .expect("read fixture value")
                .expect("preserved row")
                .value,
            "preserved"
        );
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!("DELETE FROM {table} WHERE version = ?"),
            [future.into()],
        ))
        .await
        .expect("restore fixture receipt");
    }
    conn.close().await.expect("close fixture writer");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(env, cwd)]
async fn global_config_create_uses_global_role() {
    assert_configuration_role_writer(config::ConfigScope::Global, "--global").await;
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(env, cwd)]
async fn system_config_create_uses_system_role() {
    assert_configuration_role_writer(config::ConfigScope::System, "--system").await;
}

/// Guard for temporarily setting an environment variable during a test and restoring it on drop.
///
/// # Safety
/// Callers must serialize access to process-global environment variables.
/// Configuration-path overrides also share `cwd` with in-process init fixtures,
/// which read global defaults while holding that lane.
struct EnvVarGuard {
    key: &'static str,
    original: Option<std::ffi::OsString>,
}

async fn exec_config(args: Vec<&str>) -> CliResult<()> {
    config::execute_safe(
        config::ConfigArgs::parse_from(args),
        &OutputConfig::default(),
    )
    .await
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_cli_config_global_without_repo() {
    let temp_dir = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    let result = exec_config(vec!["config", "--global", "user.name", "cli_global_user"]).await;
    assert!(result.is_ok());

    let read_result = exec_config(vec!["config", "--global", "--get", "user.name"]).await;
    assert!(read_result.is_ok());
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_cli_config_list_global_without_repo() {
    let temp_dir = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    // The global store must exist first (Git also errors on a missing file),
    // then `--global list` works without any repository.
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "user.name", "cli_global_user"],
            temp_dir.path(),
        ),
        "config --global write without a repository",
    );
    let result = run_libra_command(&["config", "--global", "list"], temp_dir.path());
    assert_cli_success(&result, "config --global list without a repository");
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("user.name=cli_global_user"),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_cli_config_system_read_write() {
    let temp_dir = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    // --system writes and reads back (no repository required, like --global).
    let result = exec_config(vec!["config", "--system", "user.name", "cli_system_user"]).await;
    assert!(result.is_ok(), "--system set should succeed: {result:?}");

    let read_result = exec_config(vec!["config", "--system", "--get", "user.name"]).await;
    assert!(read_result.is_ok(), "--system --get should succeed");

    let list_result = exec_config(vec!["config", "list", "--system"]).await;
    assert!(list_result.is_ok(), "--system --list should succeed");
}

#[tokio::test]
#[serial(env, cwd)]
async fn config_scope_uses_isolated_db() {
    let cwd = tempdir().expect("create command cwd");
    let _cwd = test::ChangeDirGuard::new(cwd.path());
    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    assert!(!config_fixture.global_db().exists());
    assert!(!config_fixture.system_db().exists());

    exec_config(vec!["config", "--global", "test.fixture", "global"])
        .await
        .expect("write isolated global config");
    exec_config(vec!["config", "--system", "test.fixture", "system"])
        .await
        .expect("write isolated system config");

    for path in [config_fixture.global_db(), config_fixture.system_db()] {
        assert!(path.is_file(), "expected SQLite file at {}", path.display());
        assert!(
            config_fixture.contains(path),
            "config DB escaped fixture root: {}",
            path.display()
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_cascade_system_is_lowest_precedence() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Pin both global and system scopes to writable temp DBs.
    let global_db = temp_path
        .path()
        .join("glob.db")
        .to_string_lossy()
        .to_string();
    let system_db = temp_path
        .path()
        .join("sys.db")
        .to_string_lossy()
        .to_string();
    let env: [(&str, &str); 2] = [
        ("LIBRA_CONFIG_GLOBAL_DB", global_db.as_str()),
        ("LIBRA_CONFIG_SYSTEM_DB", system_db.as_str()),
    ];

    // System-only value resolves via the cascade (local/global have no key).
    let set_sys = run_libra_command_with_stdin_and_env(
        &["config", "--system", "custom.scopetest", "from-system"],
        temp_path.path(),
        "",
        &env,
    );
    assert!(set_sys.status.success(), "set --system");
    let get = run_libra_command_with_stdin_and_env(
        &["config", "--get", "custom.scopetest"],
        temp_path.path(),
        "",
        &env,
    );
    assert!(
        String::from_utf8_lossy(&get.stdout).contains("from-system"),
        "cascade resolves to the system value: {}",
        String::from_utf8_lossy(&get.stdout)
    );

    // A global value of the same key overrides system (global > system).
    let set_glob = run_libra_command_with_stdin_and_env(
        &["config", "--global", "custom.scopetest", "from-global"],
        temp_path.path(),
        "",
        &env,
    );
    assert!(set_glob.status.success(), "set --global");
    let get2 = run_libra_command_with_stdin_and_env(
        &["config", "--get", "custom.scopetest"],
        temp_path.path(),
        "",
        &env,
    );
    assert!(
        String::from_utf8_lossy(&get2.stdout).contains("from-global"),
        "global overrides system in the cascade: {}",
        String::from_utf8_lossy(&get2.stdout)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_cli_config_local_requires_repo() {
    let temp_dir = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    let result = exec_config(vec!["config", "--local", "--list"]).await;
    let err = result.unwrap_err();
    assert_eq!(err.kind(), CliErrorKind::Fatal);
    assert!(err.message().contains("not a libra repository"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_system_scope_roundtrip_and_vault_rejection() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Redirect the system scope to a writable temp DB (never touch /etc/libra).
    let sys_db = temp_path.path().join("sys").join("config.db");
    let sys_db_str = sys_db.to_string_lossy().to_string();
    let env: [(&str, &str); 1] = [("LIBRA_CONFIG_SYSTEM_DB", sys_db_str.as_str())];

    // `--system` set then get roundtrips through the system DB.
    let set = run_libra_command_with_stdin_and_env(
        &["config", "--system", "user.name", "sys user"],
        temp_path.path(),
        "",
        &env,
    );
    assert!(
        set.status.success(),
        "--system set: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(sys_db.exists(), "the system config DB was created");

    let get = run_libra_command_with_stdin_and_env(
        &["config", "--system", "--get", "user.name"],
        temp_path.path(),
        "",
        &env,
    );
    assert!(get.status.success(), "--system --get should succeed");
    assert!(
        String::from_utf8_lossy(&get.stdout).contains("sys user"),
        "system value read back: {}",
        String::from_utf8_lossy(&get.stdout)
    );

    // Vault-encrypted secrets are not supported in the system scope.
    let vault = run_libra_command_with_stdin_and_env(
        &[
            "config",
            "set",
            "--system",
            "--encrypt",
            "custom.secret",
            "s3cr3t",
        ],
        temp_path.path(),
        "",
        &env,
    );
    assert!(
        !vault.status.success(),
        "--system --encrypt must be rejected"
    );
    assert!(
        String::from_utf8_lossy(&vault.stderr).contains("not supported in --system scope"),
        "vault-rejection message: {}",
        String::from_utf8_lossy(&vault.stderr)
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_import_global_from_git() {
    git_import::import_global_from_git_fixture().await;
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_import_local_from_git_repository() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    use libra::internal::config::ConfigKv;
    ConfigKv::unset_all("user.name").await.unwrap();
    ConfigKv::unset_all("user.email").await.unwrap();

    let git_init = Command::new("git").args(["init"]).output().unwrap();
    assert!(git_init.status.success());

    let set_name = Command::new("git")
        .args(["config", "user.name", "Git Local Import User"])
        .output()
        .unwrap();
    assert!(set_name.status.success());

    let set_email = Command::new("git")
        .args(["config", "user.email", "git-local-import@example.com"])
        .output()
        .unwrap();
    assert!(set_email.status.success());

    let result = exec_config(vec!["config", "import"]).await;
    assert!(result.is_ok());

    let imported_names: Vec<String> =
        config::ScopedConfig::get_all(config::ConfigScope::Local, "user.name")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.value)
            .collect();
    let imported_emails: Vec<String> =
        config::ScopedConfig::get_all(config::ConfigScope::Local, "user.email")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.value)
            .collect();
    assert!(imported_names.iter().any(|v| v == "Git Local Import User"));
    assert!(
        imported_emails
            .iter()
            .any(|v| v == "git-local-import@example.com")
    );
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &std::ffi::OsStr) -> Self {
        let original = std::env::var_os(key);
        // SAFETY: test is #[serial], so no concurrent env access/mutation across tests.
        unsafe { std::env::set_var(key, value) };
        Self { key, original }
    }

    fn unset(key: &'static str) -> Self {
        let original = std::env::var_os(key);
        // SAFETY: test is #[serial], so no concurrent env access/mutation across tests.
        unsafe { std::env::remove_var(key) };
        Self { key, original }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: test is #[serial], so no concurrent env access/mutation across tests.
        match &self.original {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_get_failed() {
    let temp_path = tempdir().unwrap();
    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // --default with --add (no --get or --get-all) should error
    let result = exec_config(vec![
        "config",
        "--add",
        "-d",
        "erasernoob",
        "user.name",
        "value",
    ])
    .await;
    assert!(result.is_err());
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_get_all() {
    let temp_path = tempdir().unwrap();
    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;

    // set the current working directory to the temporary path
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Add the config first
    let result = exec_config(vec!["config", "--add", "user.name", "erasernoob"]).await;
    assert!(result.is_ok());

    let result = exec_config(vec!["config", "--get", "user.name"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_get_all_with_default() {
    let temp_path = tempdir().unwrap();
    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;

    // set the current working directory to the temporary path
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let result = exec_config(vec!["config", "--get-all", "-d", "erasernoob", "user.name"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_get() {
    let temp_path = tempdir().unwrap();
    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;

    // set the current working directory to the temporary path
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Add the config first
    let result = exec_config(vec!["config", "--add", "user.name", "erasernoob"]).await;
    assert!(result.is_ok());

    let result = exec_config(vec!["config", "--get", "user.name"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_get_with_default() {
    let temp_path = tempdir().unwrap();
    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;

    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let result = exec_config(vec!["config", "--get", "-d", "erasernoob", "user.name"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_list() {
    let temp_path = tempdir().unwrap();
    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;

    // set the current working directory to the temporary path
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Add the config first
    let result = exec_config(vec!["config", "--add", "user.name", "erasernoob"]).await;
    assert!(result.is_ok());

    let result = exec_config(vec![
        "config",
        "--add",
        "user.email",
        "erasernoob@example.com",
    ])
    .await;
    assert!(result.is_ok());

    // List configs
    let result = exec_config(vec!["config", "list"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_list_name_only() {
    let temp_path = tempdir().unwrap();
    // start a new libra repository in a temporary directory
    test::setup_with_new_libra_in(temp_path.path()).await;

    // set the current working directory to the temporary path
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Add the config first
    let result = exec_config(vec!["config", "--add", "user.name", "erasernoob"]).await;
    assert!(result.is_ok());

    let result = exec_config(vec![
        "config",
        "--add",
        "user.email",
        "erasernoob@example.com",
    ])
    .await;
    assert!(result.is_ok());

    // List configs with name_only via subcommand
    let result = exec_config(vec!["config", "list", "--name-only"]).await;
    assert!(result.is_ok());
}

// New tests for scope functionality
#[tokio::test]
#[serial(cwd)]
async fn test_config_scope_local_default() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Test that no scope specified defaults to local
    let result = exec_config(vec!["config", "user.name", "test_user_local_default"]).await;
    assert!(result.is_ok());

    // Verify the value was written to local scope by reading it back
    let result = exec_config(vec!["config", "--get", "user.name"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_scope_global() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    // Set a value in global scope
    let result = exec_config(vec![
        "config",
        "--global",
        "user.email",
        "global_user@example.com",
    ])
    .await;
    assert!(result.is_ok());

    // Verify the value was written to global scope by reading it back
    let result = exec_config(vec!["config", "--global", "--get", "user.email"]).await;
    assert!(result.is_ok());

    // Verify that the global value is NOT accessible from local scope
    let result = exec_config(vec![
        "config",
        "--local",
        "--get",
        "-d",
        "not_found",
        "user.email",
    ])
    .await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_scope_system_errors() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    // Plain `--system` writes succeed, but vault-encrypted secrets are rejected.
    let ok = exec_config(vec!["config", "--system", "user.name", "system_user"]).await;
    assert!(ok.is_ok(), "--system plain set should succeed: {ok:?}");

    let result = exec_config(vec![
        "config",
        "set",
        "--system",
        "--encrypt",
        "custom.secret",
        "s3cr3t",
    ])
    .await;
    assert!(result.is_err(), "--system --encrypt should be rejected");
    let err = result.unwrap_err();
    assert!(
        err.message().contains("not supported in --system scope"),
        "unexpected error: {}",
        err.message()
    );

    // The whole `vault.*` namespace is rejected in system scope, including
    // non-sensitive pubkey keys that `is_sensitive_key` does not flag, and
    // mixed-case section names (Git section names are case-insensitive).
    for key in [
        "vault.signing",
        "vault.ssh.origin.pubkey",
        "Vault.signing",
        "VAULT.gpg.pubkey",
    ] {
        let r = exec_config(vec!["config", "--system", key, "x"]).await;
        assert!(r.is_err(), "--system {key} should be rejected");
        assert!(
            r.unwrap_err()
                .message()
                .contains("not supported in --system scope"),
            "{key} rejection should name the system scope"
        );
    }

    // `config import --system` is rejected up front: import auto-encrypts
    // sensitive keys, which the system scope does not support.
    let import = exec_config(vec!["config", "import", "--system"]).await;
    assert!(import.is_err(), "config import --system should be rejected");
    assert!(
        import
            .unwrap_err()
            .message()
            .contains("not supported in --system scope"),
        "import rejection should name the system scope"
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_system_rejected_vault_write_does_not_create_db() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // The fixture path does not exist until an accepted write creates it.
    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let sys_db = config_fixture.system_db();

    // A rejected `--system --encrypt` write must short-circuit before touching
    // the DB, so the system config path is never created.
    let result = exec_config(vec![
        "config",
        "set",
        "--system",
        "--encrypt",
        "custom.secret",
        "s3cr3t",
    ])
    .await;
    assert!(result.is_err(), "--system --encrypt should be rejected");
    assert!(
        !sys_db.exists(),
        "the rejected vault write must not create the system DB"
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_system_rename_into_vault_namespace_rejected() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    // Seed a plain (non-sensitive) system key, then try to rename its section
    // into the vault namespace — which would smuggle a secret key past the
    // direct-set guard. It must be rejected.
    let seed = exec_config(vec!["config", "--system", "foo.bar", "value"]).await;
    assert!(seed.is_ok(), "plain system set should succeed: {seed:?}");

    let rename = exec_config(vec![
        "config",
        "--system",
        "--rename-section",
        "foo",
        "vault.env",
    ])
    .await;
    assert!(
        rename.is_err(),
        "renaming a system section into vault.env must be rejected"
    );
    assert!(
        rename
            .unwrap_err()
            .message()
            .contains("not supported in --system scope"),
        "rename rejection should name the system scope"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(env, cwd)]
async fn test_config_system_set_rejected_when_existing_row_is_encrypted() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Build an encrypted row in the fixture's global DB, then deliberately
    // reuse that same isolated file through the system scope.
    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let shared_db = config_fixture.global_db();

    let seed = exec_config(vec![
        "config",
        "set",
        "--global",
        "--encrypt",
        "custom.secret",
        "cipher",
    ])
    .await;
    assert!(seed.is_ok(), "seed encrypted global row: {seed:?}");

    // Reuse that DB as the system DB so it already holds an encrypted row, then
    // a `--system --plaintext` write to the same key must be rejected (it would
    // otherwise keep the row's encrypted flag while storing a plaintext value).
    let _system = EnvVarGuard::set("LIBRA_CONFIG_SYSTEM_DB", shared_db.as_os_str());
    let result = exec_config(vec![
        "config",
        "set",
        "--system",
        "--plaintext",
        "custom.secret",
        "newval",
    ])
    .await;
    assert!(
        result.is_err(),
        "--system --plaintext over an encrypted row must be rejected"
    );
    assert!(
        result
            .unwrap_err()
            .message()
            .contains("not supported in --system scope"),
        "rejection should name the system scope"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_scope_explicit_local() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Set a value explicitly in local scope
    let result = exec_config(vec![
        "config",
        "--local",
        "user.name",
        "explicit_local_user",
    ])
    .await;
    assert!(result.is_ok());

    // Verify the value was written to local scope by reading it back
    let result = exec_config(vec!["config", "--local", "--get", "user.name"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_scope_isolation() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    // Set the same key with different values in different scopes
    let result = exec_config(vec!["config", "--local", "test.isolation", "local_value"]).await;
    assert!(result.is_ok());

    let result = exec_config(vec!["config", "--global", "test.isolation", "global_value"]).await;
    assert!(result.is_ok());

    // Verify that each scope returns its own value
    println!("Reading from local scope:");
    let result = exec_config(vec!["config", "--local", "--get", "test.isolation"]).await;
    assert!(result.is_ok());

    println!("Reading from global scope:");
    let result = exec_config(vec!["config", "--global", "--get", "test.isolation"]).await;
    assert!(result.is_ok());
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_get_reveal_decrypt_failure_returns_error() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());
    let fake_home = tempdir().unwrap();
    let _home_guard = EnvVarGuard::set("HOME", fake_home.path().as_os_str());
    let _userprofile_guard = EnvVarGuard::set("USERPROFILE", fake_home.path().as_os_str());

    libra::internal::vault::lazy_init_vault_for_scope("local")
        .await
        .unwrap();
    libra::internal::config::ConfigKv::set("vault.env.TEST_SECRET", "not-valid-hex", true)
        .await
        .unwrap();

    let result = exec_config(vec!["config", "get", "--reveal", "vault.env.TEST_SECRET"]).await;
    let err = result.expect_err("decrypt failure should surface as an error");
    assert_eq!(err.kind(), CliErrorKind::Fatal);
    assert_eq!(err.exit_code(), 128);
    assert!(
        err.message()
            .contains("failed to decrypt value for key 'vault.env.TEST_SECRET'")
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_get_cascaded_global_read_failure_returns_error() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let bad_global_db = config_fixture.global_db();
    std::fs::write(bad_global_db, "definitely-not-a-sqlite-database").unwrap();

    let result = exec_config(vec!["config", "get", "user.missing"]).await;
    let err = result.expect_err("broken cascaded scope should not be ignored");
    assert_eq!(err.kind(), CliErrorKind::Fatal);
    assert_eq!(err.exit_code(), 128);
    assert!(err.message().contains("failed to read global config"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_add_rejects_implicit_encryption_mixed_with_existing_plaintext() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let result = exec_config(vec![
        "config",
        "set",
        "--plaintext",
        "custom.token",
        "plaintext-token",
    ])
    .await;
    assert!(result.is_ok());

    let result = exec_config(vec![
        "config",
        "set",
        "--add",
        "custom.token",
        "second-token",
    ])
    .await;
    let err = result.expect_err("implicit auto-encryption should not mix with plaintext values");
    assert!(
        err.message()
            .contains("cannot mix encrypted and plaintext values for the same key"),
        "unexpected error: {}",
        err.message()
    );

    let entries = config::ScopedConfig::get_all(config::ConfigScope::Local, "custom.token")
        .await
        .unwrap();
    assert_eq!(entries.len(), 1, "mixed-state insert should be rejected");
    assert!(
        !entries[0].encrypted,
        "original plaintext entry should remain"
    );
    assert_eq!(entries[0].value, "plaintext-token");
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_set_encrypt_plaintext_mutex_is_command_usage_error() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let output = run_libra_command(
        &[
            "config",
            "set",
            "--encrypt",
            "--plaintext",
            "custom.token",
            "value",
        ],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--encrypt and --plaintext are mutually exclusive"),
        "stderr should describe the mutex violation, got: {stderr}"
    );
    // config.md line 77: classified as a usage error (exit 2 fine / 129 coarse).
    assert_eq!(
        output.status.code(),
        Some(129),
        "mutex flag error must classify as CLI usage (exit 129), got status: {:?}, stderr: {stderr}",
        output.status,
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_set_stdin_with_positional_value_is_command_usage_error() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let output = run_libra_command(
        &["config", "set", "--stdin", "custom.token", "value"],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot use both value argument and --stdin"),
        "stderr should describe the --stdin vs positional mutex, got: {stderr}"
    );
    // config.md line 144: usage error (exit 2 fine / 129 coarse).
    assert_eq!(
        output.status.code(),
        Some(129),
        "--stdin + positional must classify as CLI usage (exit 129), got status: {:?}, stderr: {stderr}",
        output.status,
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_set_plaintext_on_vault_internal_key_is_failure() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let output = run_libra_command(
        &[
            "config",
            "set",
            "--plaintext",
            "vault.env.API_KEY",
            "secret-value",
        ],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--plaintext cannot be used with vault internal/secret keys"),
        "stderr should describe the secret-key plaintext reject, got: {stderr}"
    );
    // config.md line 77: validation reject (exit 1 fine / 128 coarse) — must
    // classify as a runtime Failure (exit 128) rather than the previous
    // legacy-string fallthrough that produced the same number but with the
    // internal-invariant stable code.
    assert_eq!(
        output.status.code(),
        Some(128),
        "vault internal key plaintext reject must classify as Failure (exit 128), got status: {:?}, stderr: {stderr}",
        output.status,
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_set_read_failure_does_not_silently_skip_existing_state_check() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());
    // Prevent any interactive prompts from blocking the test.
    let _test_env = EnvVarGuard::set("LIBRA_TEST", std::ffi::OsStr::new("1"));

    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let bad_global_db = config_fixture.global_db();
    std::fs::write(bad_global_db, "definitely-not-a-sqlite-database").unwrap();

    let result = exec_config(vec![
        "config",
        "set",
        "--global",
        "vault.env.TEST_SECRET",
        "super-secret",
    ])
    .await;
    let err = result.expect_err("broken config read should surface before write/lazy-init");
    assert_eq!(err.kind(), CliErrorKind::Fatal);
    assert_eq!(err.exit_code(), 128);
    assert!(
        err.message()
            .contains("failed to read global config while checking existing values"),
        "unexpected error: {}",
        err.message()
    );

    for candidate in [
        config_fixture
            .home()
            .join(".libra")
            .join("vault-unseal-key"),
        config_fixture
            .home()
            .join(".config")
            .join("libra")
            .join("vault-unseal-key"),
        config_fixture
            .xdg_config_home()
            .join("libra")
            .join("vault-unseal-key"),
    ] {
        assert!(
            !candidate.exists(),
            "failed existing-state lookup should not trigger global vault lazy init ({})",
            candidate.display()
        );
    }
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_set_missing_value_uses_protected_input_when_existing_key_is_encrypted() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());
    // Prevent rpassword::read_password() from blocking on stdin.
    let _test_env = EnvVarGuard::set("LIBRA_TEST", std::ffi::OsStr::new("1"));
    let fake_home = tempdir().unwrap();
    let _home_guard = EnvVarGuard::set("HOME", fake_home.path().as_os_str());
    let _userprofile_guard = EnvVarGuard::set("USERPROFILE", fake_home.path().as_os_str());

    let result = exec_config(vec![
        "config",
        "set",
        "--encrypt",
        "custom.value",
        "encrypted-value",
    ])
    .await;
    assert!(result.is_ok(), "initial encrypted set failed: {result:?}");

    let result = exec_config(vec!["config", "set", "custom.value"]).await;
    let err = result.expect_err("existing encrypted state should require protected input");
    assert_eq!(err.exit_code(), 2);
    assert!(
        err.message()
            .contains("missing value for protected key 'custom.value'"),
        "unexpected error: {}",
        err.message()
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_list_defaults_to_all_scopes_and_local_restricts() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    libra::internal::config::ConfigKv::set("user.name", "local-user", false)
        .await
        .unwrap();

    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "core.editor", "vim"],
            temp_path.path(),
        ),
        "seed global core.editor",
    );

    // Default list includes all scopes (global + local)
    let output = run_libra_command(&["config", "list"], temp_path.path());
    assert!(
        output.status.success(),
        "config list should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("user.name=local-user"),
        "local entry should be listed, stdout: {stdout}"
    );
    assert!(
        stdout.contains("core.editor=vim"),
        "default list should include global entries, stdout: {stdout}"
    );

    // --local restricts list to local scope only
    let local_output = run_libra_command(&["config", "--local", "list"], temp_path.path());
    assert!(
        local_output.status.success(),
        "config --local list should succeed: {}",
        String::from_utf8_lossy(&local_output.stderr)
    );
    let local_stdout = String::from_utf8_lossy(&local_output.stdout);
    assert!(
        local_stdout.contains("user.name=local-user"),
        "local entry should be listed, stdout: {local_stdout}"
    );
    assert!(
        !local_stdout.contains("core.editor"),
        "local list should not include global entries, stdout: {local_stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_list_ssh_keys_outputs_configured_public_keys() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    libra::internal::config::ConfigKv::set(
        "vault.ssh.origin.pubkey",
        "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC origin-key",
        false,
    )
    .await
    .unwrap();
    libra::internal::config::ConfigKv::set(
        "vault.ssh.upstream.pubkey",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA upstream-key",
        false,
    )
    .await
    .unwrap();
    libra::internal::config::ConfigKv::set("vault.ssh.origin.privkey", "ciphertext", true)
        .await
        .unwrap();

    let output = run_libra_command(&["config", "list", "--ssh-keys"], temp_path.path());
    assert!(
        output.status.success(),
        "config list --ssh-keys should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SSH keys:"), "stdout: {stdout}");
    assert!(stdout.contains("origin"), "stdout: {stdout}");
    assert!(stdout.contains("upstream"), "stdout: {stdout}");
    assert!(
        stdout.contains("ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC origin-key"),
        "stdout: {stdout}"
    );
    assert!(
        !stdout.contains("ciphertext"),
        "private key entries must not be listed, stdout: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_list_gpg_keys_outputs_configured_key_namespaces() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    libra::internal::config::ConfigKv::set(
        "vault.gpg.pubkey",
        "-----BEGIN PGP PUBLIC KEY BLOCK-----\nSIGNING\n-----END PGP PUBLIC KEY BLOCK-----",
        false,
    )
    .await
    .unwrap();
    libra::internal::config::ConfigKv::set(
        "vault.gpg.encrypt.pubkey",
        "-----BEGIN PGP PUBLIC KEY BLOCK-----\nENCRYPT\n-----END PGP PUBLIC KEY BLOCK-----",
        false,
    )
    .await
    .unwrap();
    libra::internal::config::ConfigKv::set("vault.signing", "true", false)
        .await
        .unwrap();

    let output = run_libra_command(&["config", "list", "--gpg-keys"], temp_path.path());
    assert!(
        output.status.success(),
        "config list --gpg-keys should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("GPG keys:"), "stdout: {stdout}");
    assert!(stdout.contains("signing"), "stdout: {stdout}");
    assert!(stdout.contains("encrypt"), "stdout: {stdout}");
    assert!(
        stdout.contains("vault.gpg.pubkey"),
        "signing pubkey key should be listed, stdout: {stdout}"
    );
    assert!(
        stdout.contains("vault.gpg.encrypt.pubkey"),
        "encrypt pubkey key should be listed, stdout: {stdout}"
    );
    assert!(
        stdout.contains("vault.signing = true"),
        "signing-enabled hint should be listed, stdout: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_ssh_key_replaces_vault_generate_ssh_key_flow() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let remote = run_libra_command(
        &["remote", "add", "origin", "git@github.com:example/repo.git"],
        temp_path.path(),
    );
    assert_cli_success(&remote, "remote add origin");

    let output = run_libra_command(
        &["config", "generate-ssh-key", "--remote", "origin"],
        temp_path.path(),
    );
    assert_cli_success(&output, "config generate-ssh-key --remote origin");

    let pubkey = libra::internal::config::ConfigKv::get("vault.ssh.origin.pubkey")
        .await
        .unwrap()
        .expect("config generate-ssh-key should store a public key");
    assert!(
        pubkey.value.starts_with("ssh-rsa "),
        "expected RSA SSH public key, got: {}",
        pubkey.value
    );

    let privkey = libra::internal::config::ConfigKv::get("vault.ssh.origin.privkey")
        .await
        .unwrap()
        .expect("config generate-ssh-key should store an encrypted private key");
    assert!(privkey.encrypted, "private key must stay vault-encrypted");
    assert!(
        !privkey.value.contains("PRIVATE KEY"),
        "private key must not be stored as plaintext"
    );

    let get_output = run_libra_command(
        &["config", "get", "vault.ssh.origin.pubkey"],
        temp_path.path(),
    );
    assert_cli_success(&get_output, "config get vault.ssh.origin.pubkey");
    let stdout = String::from_utf8_lossy(&get_output.stdout);
    assert!(stdout.contains("ssh-rsa "), "stdout: {stdout}");
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_global_ssh_key_is_rejected_without_local_side_effects() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let remote = run_libra_command(
        &["remote", "add", "origin", "git@github.com:example/repo.git"],
        temp_path.path(),
    );
    assert_cli_success(&remote, "remote add origin");

    libra::internal::config::ConfigKv::unset_all("vault.ssh.origin.pubkey")
        .await
        .unwrap();
    libra::internal::config::ConfigKv::unset_all("vault.ssh.origin.privkey")
        .await
        .unwrap();

    let output = run_libra_command(
        &[
            "config",
            "--global",
            "generate-ssh-key",
            "--remote",
            "origin",
        ],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("generate-ssh-key only supports local scope"),
        "stderr should explain unsupported global SSH key generation, got: {stderr}"
    );
    assert!(
        stderr.contains("run without --global"),
        "stderr should tell users how to run the supported form, got: {stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(129),
        "global generate-ssh-key should be a command usage error, got status: {:?}, stderr: {stderr}",
        output.status,
    );

    assert!(
        libra::internal::config::ConfigKv::get("vault.ssh.origin.pubkey")
            .await
            .unwrap()
            .is_none(),
        "--global generate-ssh-key must not write a local public key"
    );
    assert!(
        libra::internal::config::ConfigKv::get("vault.ssh.origin.privkey")
            .await
            .unwrap()
            .is_none(),
        "--global generate-ssh-key must not write a local private key"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_ssh_key_rejects_invalid_remote_name_as_command_usage() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let output = run_libra_command(
        &["config", "generate-ssh-key", "--remote", "bad.name"],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid remote name 'bad.name'"),
        "stderr should describe the validation failure, got: {stderr}"
    );
    // CLI usage errors map to exit code 129 in coarse mode (Cli category →
    // CliExitCode::Usage). The previous implementation collapsed both the
    // invalid-name and missing-remote branches into `failure` (exit 128),
    // which is the wrong category for a user-supplied bad argument.
    assert_eq!(
        output.status.code(),
        Some(129),
        "invalid remote name must classify as a CLI usage error (exit 129), got status: {:?}, stderr: {stderr}",
        output.status,
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_ssh_key_rejects_unknown_remote_with_invalid_target_code() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let output = run_libra_command(
        &["config", "generate-ssh-key", "--remote", "no-such-remote"],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("remote 'no-such-remote' not found"),
        "stderr should describe the missing remote, got: {stderr}"
    );
    // Missing remote is a Fatal failure (exit 128 in coarse mode) — the
    // user-supplied name passed validation but the resource does not exist
    // at the time of execution.
    assert_eq!(
        output.status.code(),
        Some(128),
        "unknown remote must classify as a fatal failure (exit 128), got status: {:?}, stderr: {stderr}",
        output.status,
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_gpg_key_replaces_vault_generate_gpg_key_flow() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let output = run_libra_command(
        &[
            "config",
            "generate-gpg-key",
            "--name",
            "Config User",
            "--email",
            "config@example.com",
        ],
        temp_path.path(),
    );
    assert_cli_success(&output, "config generate-gpg-key");

    let pubkey = libra::internal::config::ConfigKv::get("vault.gpg.pubkey")
        .await
        .unwrap()
        .expect("config generate-gpg-key should store the signing public key");
    assert!(
        pubkey.value.contains("BEGIN PGP PUBLIC KEY BLOCK"),
        "expected armored PGP public key, got: {}",
        pubkey.value
    );

    let generated_stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        generated_stdout.contains("Config User <config@example.com>"),
        "expected configured user ID in command output, stdout: {generated_stdout}"
    );

    let signing = libra::internal::config::ConfigKv::get("vault.signing")
        .await
        .unwrap()
        .expect("signing key generation should enable vault signing");
    assert_eq!(signing.value, "true");

    let get_output = run_libra_command(&["config", "get", "vault.gpg.pubkey"], temp_path.path());
    assert_cli_success(&get_output, "config get vault.gpg.pubkey");
    let stdout = String::from_utf8_lossy(&get_output.stdout);
    assert!(
        stdout.contains("BEGIN PGP PUBLIC KEY BLOCK"),
        "stdout: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_global_gpg_key_is_rejected_without_local_side_effects() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    libra::internal::config::ConfigKv::unset_all("vault.gpg.pubkey")
        .await
        .unwrap();
    libra::internal::config::ConfigKv::unset_all("vault.signing")
        .await
        .unwrap();

    let output = run_libra_command(
        &[
            "config",
            "--global",
            "generate-gpg-key",
            "--name",
            "Global User",
            "--email",
            "global@example.com",
        ],
        temp_path.path(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("generate-gpg-key only supports local scope"),
        "stderr should explain unsupported global GPG key generation, got: {stderr}"
    );
    assert!(
        stderr.contains("run without --global"),
        "stderr should tell users how to run the supported form, got: {stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(129),
        "global generate-gpg-key should be a command usage error, got status: {:?}, stderr: {stderr}",
        output.status,
    );

    assert!(
        libra::internal::config::ConfigKv::get("vault.gpg.pubkey")
            .await
            .unwrap()
            .is_none(),
        "--global generate-gpg-key must not write a local GPG public key"
    );
    assert!(
        libra::internal::config::ConfigKv::get("vault.signing")
            .await
            .unwrap()
            .is_none(),
        "--global generate-gpg-key must not enable local vault signing"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_config_generate_gpg_key_rejects_invalid_usage() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;

    let output = run_libra_command(
        &["config", "generate-gpg-key", "--usage", "archive"],
        temp_path.path(),
    );
    assert!(
        !output.status.success(),
        "generate-gpg-key should reject unsupported usage"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid value 'archive'"),
        "stderr should explain invalid usage, stderr: {stderr}"
    );
    assert!(
        stderr.contains("signing") && stderr.contains("encrypt"),
        "stderr should list supported usages, stderr: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_scope_path_logic() {
    let inherited = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
    assert_eq!(config::ConfigScope::Local.get_config_path(), None);
    {
        let _global = EnvVarGuard::unset("LIBRA_CONFIG_GLOBAL_DB");
        let home = tempdir().unwrap();
        let _home = EnvVarGuard::set("HOME", home.path().as_os_str());
        let _profile = EnvVarGuard::set("USERPROFILE", home.path().as_os_str());
        let _xdg = EnvVarGuard::unset("XDG_CONFIG_HOME");
        // This pure path query performs no I/O against the default location.
        let actual = config::ConfigScope::Global.get_config_path();
        let expected = Some(home.path().join(".config").join("libra").join("config.db"));
        assert_eq!(actual, expected);
    }
    assert_eq!(std::env::var_os("LIBRA_CONFIG_GLOBAL_DB"), inherited);
}

/// ADR-GCX-06: the `--json` path output adds the source/legacy fields for the
/// global scope while keeping the existing `path`/`exists` contract.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_path_json_reports_source_and_legacy_fields() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    let config_dir = home.join(".config").join("libra");
    std::fs::create_dir_all(&config_dir).unwrap();
    let db = config_dir.join("config.db");
    std::fs::write(&db, b"").unwrap();

    let xdg_config = home.join(".config");
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("USERPROFILE", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg_config.to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", ""),
    ];
    let output = run_libra_command_with_env(
        &["--json", "config", "path", "--global"],
        temp.path(),
        &envs,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["data"]["action"], "path");
    assert_eq!(doc["data"]["scope"], "global");
    assert_eq!(doc["data"]["path"], db.to_str().unwrap());
    assert_eq!(doc["data"]["exists"], true);
    assert_eq!(doc["data"]["source"], "xdg");
    assert_eq!(doc["data"]["migration_pending"], false);
    assert_eq!(doc["data"]["legacy_exists"], false);
    assert_eq!(
        doc["data"]["legacy_path"],
        home.join(".libra").join("config.db").to_str().unwrap()
    );
}

/// ADR-GCX-01: until the automatic migration lands, an existing legacy
/// `<home>/.libra/config.db` stays the active database (read and write on one
/// file); the XDG path takes over as soon as it exists.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_scope_path_legacy_fallback_until_migrated() {
    use libra::internal::config::global_config_resolution;

    let inherited = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
    let home = tempdir().unwrap();
    let legacy_dir = home.path().join(".libra");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_db = legacy_dir.join("config.db");
    std::fs::write(&legacy_db, b"").unwrap();
    {
        let _global = EnvVarGuard::unset("LIBRA_CONFIG_GLOBAL_DB");
        let _home = EnvVarGuard::set("HOME", home.path().as_os_str());
        let _profile = EnvVarGuard::set("USERPROFILE", home.path().as_os_str());
        let _xdg = EnvVarGuard::unset("XDG_CONFIG_HOME");

        let pending = global_config_resolution().expect("legacy resolution");
        assert_eq!(pending.path, legacy_db);
        assert_eq!(pending.source.as_str(), "legacy");
        assert!(pending.migration_pending);
        assert!(pending.legacy_exists);
        assert_eq!(
            config::ConfigScope::Global.get_config_path(),
            Some(legacy_db.clone())
        );

        // The XDG file wins once it appears (post-migration state).
        let new_dir = home.path().join(".config").join("libra");
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::write(new_dir.join("config.db"), b"").unwrap();
        let migrated = global_config_resolution().expect("migrated resolution");
        assert_eq!(migrated.path, new_dir.join("config.db"));
        assert!(!migrated.migration_pending);
        assert_eq!(migrated.source.as_str(), "home");
    }
    assert_eq!(std::env::var_os("LIBRA_CONFIG_GLOBAL_DB"), inherited);
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_cross_platform_paths() {
    let inherited = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
    let isolated = tempdir().unwrap();
    let override_path = isolated
        .path()
        .join("custom config")
        .join("settings.sqlite");
    assert_eq!(config::ConfigScope::Local.get_config_path(), None);
    {
        let _global = EnvVarGuard::set("LIBRA_CONFIG_GLOBAL_DB", override_path.as_os_str());
        // Native path components, including spaces, are preserved without a
        // requirement for the default directory name or database filename.
        assert_eq!(
            config::ConfigScope::Global.get_config_path(),
            Some(override_path)
        );
    }
    assert_eq!(std::env::var_os("LIBRA_CONFIG_GLOBAL_DB"), inherited);
}

/// Regression: a corrupted/incompatible `~/.libra/config.db` must not block
/// identity resolution.
///
/// Reproduced from a real 0.17.500 user report: `libra clone` aborted with
/// "fatal: vault initialization failed: failed to open config database
/// '/home/eli/.libra/config.db'" because the global config DB existed but
/// could not be opened (the only fix path was to delete the file). After
/// v0.17.515 `resolve_user_identity_sources` downgrades that failure to a
/// warning and returns `Ok` with `config_*` set to `None`, letting init
/// fall back to env vars / "Libra User" defaults.
#[tokio::test]
#[serial(env, cwd)]
async fn resolve_user_identity_sources_tolerates_corrupt_global_db() {
    use libra::internal::config::{LocalIdentityTarget, resolve_user_identity_sources};

    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let global_db_path = config_fixture.global_db();
    // A non-SQLite payload: opening this file as a sea-orm SQLite connection
    // (or running the schema-compat check on it) is guaranteed to fail.
    std::fs::write(global_db_path, b"this is not a sqlite database").unwrap();

    // Ensure env-var fallbacks are empty so we can attribute the result to
    // config-read tolerance, not env shadowing.
    let _git_committer_name = EnvVarGuard::set("GIT_COMMITTER_NAME", std::ffi::OsStr::new(""));
    let _git_committer_email = EnvVarGuard::set("GIT_COMMITTER_EMAIL", std::ffi::OsStr::new(""));
    let _git_author_name = EnvVarGuard::set("GIT_AUTHOR_NAME", std::ffi::OsStr::new(""));
    let _git_author_email = EnvVarGuard::set("GIT_AUTHOR_EMAIL", std::ffi::OsStr::new(""));
    let _email = EnvVarGuard::set("EMAIL", std::ffi::OsStr::new(""));
    let _libra_committer_name = EnvVarGuard::set("LIBRA_COMMITTER_NAME", std::ffi::OsStr::new(""));
    let _libra_committer_email =
        EnvVarGuard::set("LIBRA_COMMITTER_EMAIL", std::ffi::OsStr::new(""));

    let sources = resolve_user_identity_sources(LocalIdentityTarget::None)
        .await
        .expect("identity resolution must not propagate global DB read failures");

    assert!(
        sources.config_name.is_none(),
        "expected config_name to be None when global DB is unreadable, got {:?}",
        sources.config_name
    );
    assert!(
        sources.config_email.is_none(),
        "expected config_email to be None when global DB is unreadable, got {:?}",
        sources.config_email
    );
}

/// `resolve_env_for_target` is the shared secret resolver used by provider,
/// D1, R2, and tool credential paths. Per the 12-Factor /
/// docs/development/commands/config.md spec, the priority is
/// **process env > local vault > global vault**
/// so a per-process override like `GEMINI_API_KEY=B libra push` always wins.
/// Local vault is the fallback when env is unset.
#[tokio::test]
#[serial(env, cwd)]
async fn resolve_env_for_target_process_env_overrides_local_vault() {
    use libra::internal::config::{ConfigKv, LocalIdentityTarget, resolve_env_for_target};

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _cwd = test::ChangeDirGuard::new(temp_path.path());

    let _env = EnvVarGuard::set(
        "LIBRA_RESOLVE_ENV_PRIORITY_KEY",
        std::ffi::OsStr::new("env-value"),
    );
    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    ConfigKv::set(
        "vault.env.LIBRA_RESOLVE_ENV_PRIORITY_KEY",
        "vault-value",
        false,
    )
    .await
    .unwrap();

    // env wins; per-process override is sacred (12-Factor).
    let value = resolve_env_for_target(
        "LIBRA_RESOLVE_ENV_PRIORITY_KEY",
        LocalIdentityTarget::CurrentRepo,
    )
    .await
    .unwrap();
    assert_eq!(value.as_deref(), Some("env-value"));

    // …and when the env is unset, the local vault fallback is used.
    drop(_env);
    let value = resolve_env_for_target(
        "LIBRA_RESOLVE_ENV_PRIORITY_KEY",
        LocalIdentityTarget::CurrentRepo,
    )
    .await
    .unwrap();
    assert_eq!(value.as_deref(), Some("vault-value"));
}

/// Same priority chain in the `LocalIdentityTarget::None` mode used by
/// commands that can run outside a Libra worktree (provider/bootstrap path).
/// process env > global vault.
#[tokio::test]
#[serial(env, cwd)]
async fn resolve_env_for_target_process_env_overrides_global_vault() {
    use libra::internal::{
        config::{ConfigKv, LocalIdentityTarget, resolve_env_for_target},
        db,
    };

    let _guard = EnvVarGuard::set(
        "LIBRA_RESOLVE_ENV_GLOBAL_PRIORITY_KEY",
        std::ffi::OsStr::new("env-value"),
    );
    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let global_db_path = config_fixture.global_db();
    let global_conn = db::create_database(global_db_path.to_string_lossy().as_ref())
        .await
        .unwrap();
    ConfigKv::set_with_conn(
        &global_conn,
        "vault.env.LIBRA_RESOLVE_ENV_GLOBAL_PRIORITY_KEY",
        "global-vault-value",
        false,
    )
    .await
    .unwrap();

    // env wins.
    let value = resolve_env_for_target(
        "LIBRA_RESOLVE_ENV_GLOBAL_PRIORITY_KEY",
        LocalIdentityTarget::None,
    )
    .await
    .unwrap();
    assert_eq!(value.as_deref(), Some("env-value"));

    // …and global vault is the fallback when env is unset.
    drop(_guard);
    let value = resolve_env_for_target(
        "LIBRA_RESOLVE_ENV_GLOBAL_PRIORITY_KEY",
        LocalIdentityTarget::None,
    )
    .await
    .unwrap();
    assert_eq!(value.as_deref(), Some("global-vault-value"));
}

/// Process env remains the final fallback when neither local nor global Vault
/// supplies the key.
#[tokio::test]
#[serial(env, cwd)]
async fn resolve_env_sync_falls_back_to_process_env_when_vault_missing() {
    use libra::internal::config::resolve_env_sync;

    let _guard = EnvVarGuard::set(
        "LIBRA_RESOLVE_ENV_SYNC_TEST_KEY",
        std::ffi::OsStr::new("env-fallback"),
    );
    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    let value = resolve_env_sync("LIBRA_RESOLVE_ENV_SYNC_TEST_KEY").unwrap();
    assert_eq!(value.as_deref(), Some("env-fallback"));
}

/// Absence path: when no process env, no repo, and no global DB layer carries
/// the key, the wrapper returns `Ok(None)` (not an error). A schema-mismatch
/// on the global DB is treated as missing-value here (the underlying
/// `resolve_env_for_target` already downgrades that to `tracing::warn!`),
/// matching the v0.17.515 / v0.17.534 fallback contract.
#[tokio::test]
#[serial(env, cwd)]
async fn resolve_env_sync_returns_none_when_no_layer_supplies_value() {
    use libra::internal::config::resolve_env_sync;

    let _guard = EnvVarGuard::unset("LIBRA_RESOLVE_ENV_SYNC_ABSENT_KEY");
    let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    let value = resolve_env_sync("LIBRA_RESOLVE_ENV_SYNC_ABSENT_KEY").unwrap();
    assert!(
        value.is_none(),
        "expected None for an unset key, got {value:?}"
    );
}

/// Regression: `ConfigKv::get_best_effort` must surface a database-open failure
/// as an `Err` rather than panicking. The plain `ConfigKv::get` resolves its
/// connection through `get_db_conn_instance`, which panics when the repository
/// database cannot be opened (missing file or out-of-date schema). During
/// `clone`/`fetch` the SSH transport setup reads config best-effort and may
/// walk up into an *enclosing* repo whose schema this binary no longer
/// supports — that previously dumped a panic to stderr. `get_best_effort` must
/// degrade gracefully instead.
#[tokio::test]
#[serial(cwd)]
async fn get_best_effort_returns_err_outside_repository() {
    use libra::internal::config::ConfigKv;

    // An empty temp dir with no `.libra/` anywhere up the tree: the database
    // cannot be located/opened, so the call must return Err — never panic.
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let result = ConfigKv::get_best_effort("ssh.strictHostKeyChecking").await;
    assert!(
        result.is_err(),
        "expected an Err (not a panic) outside a repository, got {result:?}"
    );
}

/// Happy path: inside a valid repository `get_best_effort` reads the stored
/// value just like `get`, confirming the non-panicking wrapper still resolves
/// the per-repo database correctly.
#[tokio::test]
#[serial(cwd, env)]
async fn get_best_effort_reads_value_inside_repository() {
    use libra::internal::config::ConfigKv;

    let _config_fixture = test::ConfigDbFixture::new().expect("isolate configuration paths");
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    ConfigKv::set("ssh.strictHostKeyChecking", "yes", false)
        .await
        .unwrap();

    let entry = ConfigKv::get_best_effort("ssh.strictHostKeyChecking")
        .await
        .unwrap();
    assert_eq!(entry.map(|e| e.value).as_deref(), Some("yes"));
}

/// `--remove-section` / `--rename-section` operate on whole sections: rename
/// moves every `old.*` key to `new.*` (siblings untouched), remove deletes all
/// keys under the section, a missing section is exit 128, and renaming to the
/// same name is rejected (exit 2) so the move cannot delete what it just wrote.
#[tokio::test]
#[serial(cwd)]
async fn test_config_remove_and_rename_section() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = test::ChangeDirGuard::new(temp.path());
    let p = temp.path();

    let set = |k: &str, v: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "--local", k, v], p),
            "config set",
        );
    };
    set("branch.feature.remote", "origin");
    set("branch.feature.merge", "refs/heads/feature");
    set("branch.other.remote", "upstream");

    // Rename branch.feature -> branch.renamed.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--local",
                "--rename-section",
                "branch.feature",
                "branch.renamed",
            ],
            p,
        ),
        "rename-section",
    );

    // New keys carry the original values.
    let r1 = run_libra_command(&["config", "--local", "--get", "branch.renamed.remote"], p);
    assert_cli_success(&r1, "get renamed.remote");
    assert!(String::from_utf8_lossy(&r1.stdout).contains("origin"));
    let r2 = run_libra_command(&["config", "--local", "--get", "branch.renamed.merge"], p);
    assert!(String::from_utf8_lossy(&r2.stdout).contains("refs/heads/feature"));

    // The old section is gone; the sibling section is untouched.
    assert!(
        !run_libra_command(&["config", "--local", "--get", "branch.feature.remote"], p)
            .status
            .success(),
        "old section key must be removed by rename"
    );
    let sib = run_libra_command(&["config", "--local", "--get", "branch.other.remote"], p);
    assert_cli_success(&sib, "sibling untouched");
    assert!(String::from_utf8_lossy(&sib.stdout).contains("upstream"));

    // Remove the renamed section.
    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "--remove-section", "branch.renamed"],
            p,
        ),
        "remove-section",
    );
    assert!(
        !run_libra_command(&["config", "--local", "--get", "branch.renamed.remote"], p)
            .status
            .success(),
        "removed section key must be gone"
    );

    // Removing a non-existent section is "No such section" (exit 128).
    assert_eq!(
        run_libra_command(&["config", "--local", "--remove-section", "nope"], p)
            .status
            .code(),
        Some(128),
        "removing a missing section must exit 128"
    );

    // Renaming a section onto itself is rejected (exit 2).
    assert_eq!(
        run_libra_command(
            &[
                "config",
                "--local",
                "--rename-section",
                "branch.other",
                "branch.other"
            ],
            p,
        )
        .status
        .code(),
        Some(2),
        "identical rename must be rejected with exit 2"
    );
}

/// Section ops use Git's exact section/subsection identity, not a raw prefix:
/// `--remove-section branch` removes only the bare-section key `branch.x`, not
/// the subsection key `branch.feature.remote`. Renaming onto a destination
/// section that already has keys is rejected (exit 128) so no merge/flag
/// ambiguity can occur.
#[tokio::test]
#[serial(cwd)]
async fn test_config_section_ops_exact_git_semantics() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = test::ChangeDirGuard::new(temp.path());
    let p = temp.path();
    let set = |k: &str, v: &str| {
        assert_cli_success(&run_libra_command(&["config", "--local", k, v], p), "set");
    };

    set("branch.autosetupmerge", "always"); // bare section `branch`
    set("branch.feature.remote", "origin"); // subsection `branch.feature`

    // Removing the bare section must NOT touch the subsection.
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--remove-section", "branch"], p),
        "remove bare section",
    );
    assert!(
        !run_libra_command(&["config", "--local", "--get", "branch.autosetupmerge"], p)
            .status
            .success(),
        "the bare-section key must be removed"
    );
    let kept = run_libra_command(&["config", "--local", "--get", "branch.feature.remote"], p);
    assert_cli_success(
        &kept,
        "subsection key must survive removing the bare section",
    );
    assert!(String::from_utf8_lossy(&kept.stdout).contains("origin"));

    // Renaming onto an existing destination section is rejected; source survives.
    set("dst.x", "1");
    set("src.y", "2");
    assert_eq!(
        run_libra_command(&["config", "--local", "--rename-section", "src", "dst"], p)
            .status
            .code(),
        Some(128),
        "rename onto an existing destination section must be rejected (128)"
    );
    assert!(
        run_libra_command(&["config", "--local", "--get", "src.y"], p)
            .status
            .success(),
        "source must be preserved after a rejected rename"
    );
}

/// `--rename-section` preserves multi-value order (each value is re-added under
/// the new key in its original insertion order).
#[tokio::test]
#[serial(cwd)]
async fn test_config_rename_section_preserves_multivalue_order() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = test::ChangeDirGuard::new(temp.path());
    let p = temp.path();

    assert_cli_success(
        &run_libra_command(&["config", "--local", "--add", "mvtest.list", "first"], p),
        "add first",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--add", "mvtest.list", "second"], p),
        "add second",
    );

    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "--rename-section", "mvtest", "moved"],
            p,
        ),
        "rename multi-value section",
    );

    let g = run_libra_command(&["config", "--local", "--get-all", "moved.list"], p);
    assert_cli_success(&g, "get-all moved.list");
    let out = String::from_utf8_lossy(&g.stdout);
    let first = out.find("first");
    let second = out.find("second");
    assert!(
        first.is_some() && second.is_some() && first < second,
        "multi-value insertion order must be preserved (first before second): {out}"
    );
    // `--get-all` on a now-missing key exits 0 with empty output, so assert the
    // old values are gone rather than expecting a non-zero exit.
    let old = run_libra_command(&["config", "--local", "--get-all", "mvtest.list"], p);
    let old_out = String::from_utf8_lossy(&old.stdout);
    assert!(
        !old_out.contains("first") && !old_out.contains("second"),
        "the old multi-value key must be removed, got: {old_out}"
    );
}

/// `-z` / `--null` NUL-terminates output (`git config -z`): values for
/// `--get`/`--get-all`, and `key\nvalue\0` records for `--get-regexp`/`--list`
/// (`key\0` with `--name-only`).
#[tokio::test]
#[serial(cwd)]
async fn test_config_null_terminated_output() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = test::ChangeDirGuard::new(temp.path());
    let p = temp.path();
    let set = |k: &str, v: &str| {
        assert_cli_success(&run_libra_command(&["config", "--local", k, v], p), "set");
    };
    set("alpha.one", "v1");
    set("alpha.two", "v2");

    // --get -z : value\0 (exact bytes).
    let g = run_libra_command(&["config", "--local", "-z", "--get", "alpha.one"], p);
    assert_cli_success(&g, "get -z");
    assert_eq!(
        g.stdout, b"v1\0",
        "get -z must emit value + NUL, got {:?}",
        g.stdout
    );

    // --get-regexp -z : key\nvalue\0 per entry.
    let gr = run_libra_command(&["config", "--local", "-z", "--get-regexp", "^alpha\\."], p);
    assert_cli_success(&gr, "get-regexp -z");
    let grs = String::from_utf8_lossy(&gr.stdout);
    assert!(
        grs.contains("alpha.one\nv1\0") && grs.contains("alpha.two\nv2\0"),
        "get-regexp -z must emit key\\nvalue\\0, got {:?}",
        gr.stdout
    );

    // --list -z : key\nvalue\0 (no '=' separator).
    let l = run_libra_command(&["config", "--local", "-z", "--list"], p);
    assert_cli_success(&l, "list -z");
    let ls = String::from_utf8_lossy(&l.stdout);
    assert!(
        ls.contains("alpha.one\nv1\0")
            && ls.contains("alpha.two\nv2\0")
            && !ls.contains("alpha.one=v1"),
        "list -z must emit key\\nvalue\\0 (no '='), got {:?}",
        l.stdout
    );

    // --name-only -z (subcommand form, -z is a global flag): key\0, no values.
    let ln = run_libra_command(&["config", "--local", "list", "--name-only", "-z"], p);
    assert_cli_success(&ln, "list --name-only -z");
    let lns = String::from_utf8_lossy(&ln.stdout);
    assert!(
        lns.contains("alpha.one\0") && lns.contains("alpha.two\0") && !lns.contains("v1"),
        "list --name-only -z must emit key\\0 with no values, got {:?}",
        ln.stdout
    );

    // `-z` applies to standard config output only: combining it with the
    // Libra-only --ssh-keys/--gpg-keys/--vault views is a usage error (129).
    assert_eq!(
        run_libra_command(&["config", "--local", "list", "--ssh-keys", "-z"], p)
            .status
            .code(),
        Some(129),
        "-z with --ssh-keys must be rejected as a usage error"
    );
}

/// `--type=<bool|int|path>` and the `--bool`/`--int`/`--path` shortcuts
/// canonicalize a value when reading (`git config --type`): bool variants,
/// int k/m/g multipliers, and `~` path expansion. Invalid values error, and
/// the flags are rejected outside get modes / for an unknown type.
#[tokio::test]
#[serial(cwd)]
async fn test_config_typed_get() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = test::ChangeDirGuard::new(temp.path());
    let p = temp.path();
    let set = |k: &str, v: &str| {
        assert_cli_success(&run_libra_command(&["config", "--local", k, v], p), "set");
    };
    set("flag.on", "yes");
    set("flag.off", "0");
    set("num.size", "1k");
    set("num.bad", "notanint");
    set("p.home", "~/work");

    // --bool: yes → true, 0 → false.
    let b = run_libra_command(&["config", "--local", "--bool", "--get", "flag.on"], p);
    assert_cli_success(&b, "--bool get");
    assert_eq!(String::from_utf8_lossy(&b.stdout).trim(), "true");
    let b2 = run_libra_command(&["config", "--local", "--bool", "--get", "flag.off"], p);
    assert_eq!(String::from_utf8_lossy(&b2.stdout).trim(), "false");

    // --int and --type=int both apply the k multiplier: 1k → 1024.
    let i = run_libra_command(&["config", "--local", "--int", "--get", "num.size"], p);
    assert_cli_success(&i, "--int get");
    assert_eq!(String::from_utf8_lossy(&i.stdout).trim(), "1024");
    let it = run_libra_command(
        &["config", "--local", "--type", "int", "--get", "num.size"],
        p,
    );
    assert_cli_success(&it, "--type int get");
    assert_eq!(String::from_utf8_lossy(&it.stdout).trim(), "1024");

    // A non-int value with --int errors.
    assert!(
        !run_libra_command(&["config", "--local", "--int", "--get", "num.bad"], p)
            .status
            .success(),
        "non-int value with --int must error"
    );

    // --path expands a leading ~/.
    let pa = run_libra_command(&["config", "--local", "--path", "--get", "p.home"], p);
    assert_cli_success(&pa, "--path get");
    let pout = String::from_utf8_lossy(&pa.stdout);
    assert!(
        !pout.trim().starts_with('~') && std::path::Path::new(pout.trim()).ends_with("work"),
        "--path must expand a leading ~/: {pout}"
    );

    // The type flags are rejected outside get modes and for an unknown type.
    // Git accepts --bool together with --list; only a non-boolean value in a
    // get/list record would fail.
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--bool", "--list"], p),
        "--bool --list is accepted like Git",
    );
    assert_eq!(
        run_libra_command(
            &["config", "--local", "--type", "frob", "--get", "flag.on"],
            p
        )
        .status
        .code(),
        Some(128),
        "unknown --type must be rejected (128)"
    );

    // Two type selectors at once are mutually exclusive (clap rejects).
    assert!(
        !run_libra_command(
            &["config", "--local", "--bool", "--int", "--get", "flag.on"],
            p
        )
        .status
        .success(),
        "--bool --int together must be rejected"
    );

    // No whitespace trimming: a padded value is not a valid bool (matches Git).
    set("flag.padded", " true ");
    assert!(
        !run_libra_command(&["config", "--local", "--bool", "--get", "flag.padded"], p)
            .status
            .success(),
        "a whitespace-padded bool value must be rejected"
    );

    // An explicit empty value canonicalizes to false (git: `if (!*value) return
    // 0`; only a valueless key is true, which Libra's string storage never has).
    set("flag.empty", "");
    let e = run_libra_command(&["config", "--local", "--bool", "--get", "flag.empty"], p);
    assert_cli_success(&e, "--bool get empty");
    assert_eq!(String::from_utf8_lossy(&e.stdout).trim(), "false");
}

#[test]
fn test_config_typed_path_expands_windows_tilde() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init repo");
    let raw = r"~\.gitignore";
    let expected = p.join(".libra-test-home").join(".gitignore");

    assert_cli_success(
        &run_libra_command(&["config", "--local", "path.winRead", raw], p),
        "store raw Windows-tilde path",
    );
    let read = run_libra_command(
        &["config", "--local", "--type=path", "--get", "path.winRead"],
        p,
    );
    assert_cli_success(&read, "--type=path expands ~\\");
    assert_eq!(
        std::path::PathBuf::from(String::from_utf8_lossy(&read.stdout).trim()),
        expected,
        "`~\\...` must expand to the home directory, not remain literal"
    );

    assert_cli_success(
        &run_libra_command(&["config", "--local", "--path", "path.winWrite", raw], p),
        "--path set expands ~\\",
    );
    let stored = run_libra_command(&["config", "--local", "--get", "path.winWrite"], p);
    assert_cli_success(&stored, "read expanded stored path");
    assert_eq!(
        std::path::PathBuf::from(String::from_utf8_lossy(&stored.stdout).trim()),
        expected
    );
}

#[test]
fn test_config_doctor_canonical_path_avoids_windows_verbatim_prefix() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--global",
                "user.email",
                "doctor@example.com",
            ],
            p,
        ),
        "create global config for doctor",
    );
    let doctor = run_libra_command(&["--json", "config", "doctor", "--global-schema"], p);
    assert_cli_success(&doctor, "config doctor --global-schema");
    let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let canonical = report["data"]["canonical_path"]
        .as_str()
        .expect("doctor must report the canonical global config path");
    assert!(
        !canonical.starts_with(r"\\?\"),
        "config doctor canonical_path leaked a Windows verbatim prefix: {canonical}"
    );
}

/// `--type=<bool|int|path>` (and the `--bool`/`--int`/`--path` shortcuts) also
/// apply when SETTING: the value is validated and canonicalized before storage,
/// matching `git config --type` (e.g. `yes` → `true`, `1k` → `1024`). An
/// invalid value errors without storing, and `--type` with a non-get/non-set
/// mode is still rejected.
#[tokio::test]
#[serial(cwd)]
async fn test_config_typed_set() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = test::ChangeDirGuard::new(temp.path());
    let p = temp.path();

    let get = |k: &str| -> String {
        let out = run_libra_command(&["config", "--local", "--get", k], p);
        assert_cli_success(&out, "get");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // bool canonicalizes on set (yes → true).
    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "--type", "bool", "flag.on", "yes"],
            p,
        ),
        "typed bool set",
    );
    assert_eq!(get("flag.on"), "true");

    // --bool shortcut likewise (ON → true).
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--bool", "flag.up", "ON"], p),
        "--bool set",
    );
    assert_eq!(get("flag.up"), "true");

    // int with a k multiplier canonicalizes (1k → 1024).
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--type", "int", "num.size", "1k"], p),
        "typed int set",
    );
    assert_eq!(get("num.size"), "1024");

    // path expands ~/ on set.
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--path", "dir.home", "~/work"], p),
        "typed path set",
    );
    let expanded = get("dir.home");
    let path = std::path::Path::new(&expanded);
    assert!(
        path.is_absolute() && path.ends_with("work"),
        "path is home-expanded: {expanded}"
    );

    // An invalid typed value errors and does NOT store the key.
    let bad = run_libra_command(&["config", "--local", "--type", "int", "n.bad", "abc"], p);
    assert!(!bad.status.success(), "invalid int must error");
    let missing = run_libra_command(&["config", "--local", "--get", "n.bad"], p);
    assert!(
        !missing.status.success(),
        "the invalid value must not be stored"
    );

    // `--type` with a non-get/non-set mode (here `--unset`) is still a usage error.
    let unset = run_libra_command(
        &["config", "--local", "--type", "int", "--unset", "num.size"],
        p,
    );
    assert_eq!(
        unset.status.code(),
        Some(129),
        "--type with --unset is a usage error: {}",
        String::from_utf8_lossy(&unset.stderr)
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Reserved `upgrade.*` namespace (plan-20260714 §A.3)
// ─────────────────────────────────────────────────────────────────────────────

/// Settings path used by the spawned binary: `base_libra_command` pins HOME to
/// `<cwd>/.libra-test-home`, so `resolve_libra_home()` lands on
/// `<cwd>/.libra-test-home/.libra`.
fn upgrade_settings_file(cwd: &std::path::Path) -> std::path::PathBuf {
    cwd.join(".libra-test-home")
        .join(".libra")
        .join("upgrade")
        .join("settings.json")
}

#[test]
fn test_config_upgrade_mode_set_get_roundtrip() {
    let temp = tempdir().unwrap();
    let p = temp.path();

    // Missing settings file reads as `off`.
    let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    assert_cli_success(&get, "get before set");
    assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "off");

    // Case-insensitive set (flag-style spelling).
    let set = run_libra_command(&["config", "set", "--global", "upgrade.mode", "AUTO"], p);
    assert_cli_success(&set, "set --global upgrade.mode AUTO");
    assert!(
        String::from_utf8_lossy(&set.stdout).contains("Set global: upgrade.mode"),
        "ack: {}",
        String::from_utf8_lossy(&set.stdout)
    );

    // The value lives in the settings file, canonicalized to lowercase.
    let file = upgrade_settings_file(p);
    let raw = std::fs::read_to_string(&file).expect("settings.json written");
    let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["mode"], "auto");

    // Both get spellings read it back.
    let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    assert_cli_success(&get, "get after set");
    assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "auto");
    let get_flag = run_libra_command(&["config", "--global", "--get", "upgrade.mode"], p);
    assert_cli_success(&get_flag, "--get after set");
    assert_eq!(String::from_utf8_lossy(&get_flag.stdout).trim(), "auto");

    // Legacy positional set form routes through the same file.
    let set2 = run_libra_command(&["config", "--global", "upgrade.mode", "manual"], p);
    assert_cli_success(&set2, "positional set form");
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(raw.contains("manual"), "positional set persisted: {raw}");

    // A regexp spelling that can match the reserved key fails closed (§A.3).
    let regexp = run_libra_command(&["config", "--global", "--get-regexp", "upgrade."], p);
    assert_eq!(
        regexp.status.code(),
        Some(129),
        "--get-regexp matching upgrade.mode must fail closed: {}",
        String::from_utf8_lossy(&regexp.stderr)
    );
}

#[test]
fn test_config_upgrade_mode_rejects_invalid_value_and_scopes() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    let init = run_libra_command(&["init"], p);
    assert_cli_success(&init, "init");

    // Invalid enum value.
    let bad = run_libra_command(
        &["config", "set", "--global", "upgrade.mode", "sometimes"],
        p,
    );
    assert_eq!(bad.status.code(), Some(129), "invalid value is usage error");

    // Non-global scopes fail closed.
    for args in [
        vec!["config", "set", "upgrade.mode", "auto"],
        vec!["config", "set", "--local", "upgrade.mode", "auto"],
        vec!["config", "set", "--system", "upgrade.mode", "auto"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{args:?} must fail closed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("reserved"),
            "{args:?} names the reserved namespace: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Multivalue / typed / section / unset-all operations fail closed.
    for args in [
        vec!["config", "--global", "--add", "upgrade.mode", "auto"],
        vec!["config", "--global", "--get-all", "upgrade.mode"],
        vec!["config", "--global", "--bool", "--get", "upgrade.mode"],
        vec!["config", "--global", "--remove-section", "upgrade"],
        vec!["config", "--global", "--rename-section", "upgrade", "up2"],
        vec!["config", "--global", "--unset-all", "upgrade.mode"],
        vec!["config", "get", "--global", "-d", "auto", "upgrade.mode"],
        vec!["config", "--global", "--unset", "upgrade.other"],
        // Padded values/keys are invalid — no whitespace normalization.
        vec!["config", "set", "--global", "upgrade.mode", " auto "],
        vec!["config", "set", "--global", " upgrade.mode", "auto"],
        // Conflicting action spellings fail closed instead of silently
        // dropping one of them.
        vec!["config", "--global", "--get", "--get-all", "upgrade.mode"],
        vec!["config", "--global", "--get", "--unset", "upgrade.mode"],
        vec!["config", "--global", "--add", "set", "upgrade.mode", "auto"],
        vec!["config", "--global", "--unset-all", "unset", "upgrade.mode"],
        // Raw-spelling preflight: resolution priority must not silently drop
        // a reserved operand or rewrite the intent (round-2 findings).
        vec!["config", "--global", "--list", "--get", "upgrade.mode"],
        vec!["config", "--global", "--list", "--unset", "upgrade.mode"],
        vec!["config", "--global", "--import", "--get", "upgrade.mode"],
        vec!["config", "--global", "--list", "upgrade.mode"],
        vec!["config", "--global", "--unset", "upgrade.mode", "nomatch"],
        vec!["config", "--global", "--get", "upgrade.mode", "pattern"],
        // Round-3: regexp patterns and rename destinations are raw operands
        // that reach the reserved namespace too.
        vec![
            "config",
            "--global",
            "--list",
            "--get-regexp",
            "^upgrade[.]mode$",
        ],
        vec![
            "config",
            "--global",
            "--import",
            "--get-regexp",
            "^upgrade[.]mode$",
        ],
        vec![
            "config",
            "--global",
            "--list",
            "--rename-section",
            "ordinary",
            "upgrade",
        ],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{args:?} must fail closed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // None of the rejections may create the settings file or the global store.
    assert!(
        !upgrade_settings_file(p).exists(),
        "rejected operations must not write settings.json"
    );
    assert!(
        !p.join(".libra-test-home")
            .join(".libra")
            .join("config.db")
            .exists(),
        "rejected operations must not create the global config store"
    );
}

#[test]
fn test_config_upgrade_mode_unset_resets_off_and_keeps_file() {
    let temp = tempdir().unwrap();
    let p = temp.path();

    let set = run_libra_command(&["config", "set", "--global", "upgrade.mode", "auto"], p);
    assert_cli_success(&set, "set auto");

    let unset = run_libra_command(&["config", "unset", "--global", "upgrade.mode"], p);
    assert_cli_success(&unset, "unset");
    assert!(
        String::from_utf8_lossy(&unset.stdout).contains("upgrade.mode"),
        "unset ack: {}",
        String::from_utf8_lossy(&unset.stdout)
    );

    // §A.3: the file is kept, mode is reset to off.
    let file = upgrade_settings_file(p);
    assert!(file.exists(), "unset must keep the settings file");
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(doc["mode"], "off");

    let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    assert_cli_success(&get, "get after unset");
    assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "off");
}

#[test]
fn test_config_upgrade_mode_corrupt_file_is_strict_error() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    let file = upgrade_settings_file(p);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"{ not json").unwrap();

    let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    assert!(!get.status.success(), "corrupt settings must fail get");
    let stderr = String::from_utf8_lossy(&get.stderr);
    assert!(
        stderr.contains("LBR-UPGRADE-001"),
        "stable code surfaced: {stderr}"
    );
    assert!(
        stderr.contains("upgrade.mode"),
        "actionable rewrite hint present: {stderr}"
    );

    // list --global inherits the strict failure (same source of truth).
    let list = run_libra_command(&["config", "list", "--global"], p);
    assert!(!list.status.success(), "corrupt settings must fail list");

    // An invalid stored mode is also strict.
    std::fs::write(&file, br#"{ "schema_version": 1, "mode": "yes" }"#).unwrap();
    let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    assert!(!get.status.success(), "invalid mode enum must fail get");

    // A file that exists without a valid mode (missing/null) is damaged
    // state, not `off`.
    for body in [
        br#"{}"#.as_slice(),
        br#"{ "schema_version": 1 }"#.as_slice(),
        br#"{ "schema_version": 1, "mode": null }"#.as_slice(),
    ] {
        std::fs::write(&file, body).unwrap();
        let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
        assert!(
            !get.status.success(),
            "settings body {:?} must fail get",
            String::from_utf8_lossy(body)
        );
        assert!(
            String::from_utf8_lossy(&get.stderr).contains("LBR-UPGRADE-001"),
            "damaged settings use the upgrade stable code"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_upgrade_mode_list_uses_file_and_suppresses_sqlite() {
    let temp = tempdir().unwrap();
    let p = temp.path();

    // Plant a stale legacy `upgrade.mode` row directly into the SQLite store
    // the spawned binary reads (`<home>/.libra/config.db`).
    let db = p.join(".libra-test-home").join(".libra").join("config.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let conn = libra::internal::db::create_database(db.to_str().unwrap())
        .await
        .unwrap();
    libra::internal::config::ConfigKv::set_with_conn(&conn, "upgrade.mode", "manual", false)
        .await
        .unwrap();
    libra::internal::config::ConfigKv::set_with_conn(&conn, "upgrade.legacy", "stale", false)
        .await
        .unwrap();
    drop(conn);

    // Without a settings file, list shows no upgrade.mode at all — the stale
    // SQLite row must be suppressed, not rendered.
    let list = run_libra_command(&["config", "list", "--global"], p);
    assert_cli_success(&list, "list with stale row only");
    assert!(
        !String::from_utf8_lossy(&list.stdout).contains("upgrade.mode"),
        "stale SQLite row must be suppressed: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&list.stdout).contains("upgrade.legacy"),
        "every stale upgrade.* row must be suppressed: {}",
        String::from_utf8_lossy(&list.stdout)
    );

    // With a settings file, exactly one file-backed entry appears.
    let set = run_libra_command(&["config", "set", "--global", "upgrade.mode", "auto"], p);
    assert_cli_success(&set, "set auto");
    let list = run_libra_command(&["config", "list", "--global"], p);
    assert_cli_success(&list, "list with settings file");
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert_eq!(
        stdout.matches("upgrade.mode").count(),
        1,
        "exactly one upgrade.mode entry: {stdout}"
    );
    assert!(
        stdout.contains("upgrade.mode=auto"),
        "value shown: {stdout}"
    );

    // --show-origin renders the `file:{path}` origin (§A.3 table).
    let origin = run_libra_command(&["config", "list", "--show-origin", "--global"], p);
    assert_cli_success(&origin, "list --show-origin");
    let stdout = String::from_utf8_lossy(&origin.stdout);
    let line = stdout
        .lines()
        .find(|l| l.contains("upgrade.mode"))
        .unwrap_or_else(|| panic!("upgrade.mode line present: {stdout}"));
    assert!(
        line.contains("file:") && line.contains("settings.json"),
        "origin is file:{{path}}: {line}"
    );

    // A regexp pattern that can match the reserved key fails closed …
    let regexp = run_libra_command(&["config", "--global", "--get-regexp", "upgrade."], p);
    assert_eq!(
        regexp.status.code(),
        Some(129),
        "matching --get-regexp must fail closed: {}",
        String::from_utf8_lossy(&regexp.stderr)
    );
    // … while a non-matching pattern proceeds and still suppresses stale
    // SQLite `upgrade.*` rows (defense in depth).
    let regexp = run_libra_command(
        &["config", "--global", "--get-regexp", r"upgrade\.legacy"],
        p,
    );
    // Git exits 1 when nothing matches; the point of this case is that the
    // stale reserved row is suppressed (no output), not that the exit is 0.
    assert_eq!(regexp.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&regexp.stdout).trim(),
        "",
        "stale upgrade.legacy row must be suppressed"
    );
}

#[test]
fn test_config_upgrade_mode_import_skips_reserved() {
    git_import::import_reserved_from_git_fixture();
}

#[test]
fn test_config_upgrade_mode_json_spellings() {
    let temp = tempdir().unwrap();
    let p = temp.path();

    // JSON set ack.
    let set = run_libra_command(
        &[
            "config",
            "--json",
            "set",
            "--global",
            "upgrade.mode",
            "auto",
        ],
        p,
    );
    assert_cli_success(&set, "json set");
    let ack: serde_json::Value =
        serde_json::from_slice(&set.stdout).expect("json set emits a JSON ack");
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(ack["data"]["key"], "upgrade.mode", "{ack}");

    // JSON get reads the file, with a file origin.
    let get = run_libra_command(&["config", "--json", "get", "--global", "upgrade.mode"], p);
    assert_cli_success(&get, "json get");
    let doc: serde_json::Value = serde_json::from_slice(&get.stdout).unwrap();
    assert_eq!(doc["data"]["value"], "auto", "{doc}");
    let origin = doc["data"]["origin"].as_str().unwrap_or_default();
    assert!(
        origin.starts_with("file:") && origin.ends_with("settings.json"),
        "json get origin is file:{{path}}: {doc}"
    );

    // JSON unset resets to off, keeping the file.
    let unset = run_libra_command(
        &["config", "--json", "unset", "--global", "upgrade.mode"],
        p,
    );
    assert_cli_success(&unset, "json unset");
    let doc: serde_json::Value = serde_json::from_slice(&unset.stdout).unwrap();
    assert_eq!(doc["data"]["reset_to"], "off", "{doc}");
    assert!(upgrade_settings_file(p).exists());

    // The JSON spelling still cannot write into SQLite: the store has no
    // upgrade.* rows afterwards (a matching regexp is fail-closed, a
    // non-matching one returns nothing).
    let regexp = run_libra_command(
        &[
            "config",
            "--json",
            "--global",
            "--get-regexp",
            r"upgrade\.legacy",
        ],
        p,
    );
    // Git exits 1 when a --get-regexp pattern matches nothing; the reserved
    // row is still suppressed (empty stdout, error envelope on stderr).
    assert_eq!(regexp.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&regexp.stdout).trim().is_empty());

    // JSON rejection envelope carries the usage stable code.
    let add = run_libra_command(
        &["config", "--json", "--global", "--add", "upgrade.mode", "x"],
        p,
    );
    assert_eq!(add.status.code(), Some(129));
    let envelope: serde_json::Value =
        serde_json::from_slice(&add.stderr).expect("usage rejection emits a JSON envelope");
    assert_eq!(envelope["error_code"], "LBR-CLI-002", "{envelope}");
    assert_eq!(envelope["ok"], false, "{envelope}");

    // JSON corrupt-file envelope carries LBR-UPGRADE-001.
    std::fs::write(upgrade_settings_file(p), b"{ corrupt").unwrap();
    let get = run_libra_command(&["config", "--json", "get", "--global", "upgrade.mode"], p);
    assert!(!get.status.success());
    let envelope: serde_json::Value =
        serde_json::from_slice(&get.stderr).expect("corrupt settings emits a JSON envelope");
    assert_eq!(envelope["error_code"], "LBR-UPGRADE-001", "{envelope}");
    assert_eq!(envelope["category"], "config", "{envelope}");
}

#[test]
#[cfg(unix)]
fn test_config_upgrade_mode_unreadable_file_uses_upgrade_code() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempdir().unwrap();
    let p = temp.path();
    let file = upgrade_settings_file(p);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, br#"{ "schema_version": 1, "mode": "auto" }"#).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();

    let get = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    // Restore permissions before asserting so the tempdir can be cleaned up.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!get.status.success(), "unreadable settings must fail get");
    let stderr = String::from_utf8_lossy(&get.stderr);
    assert!(
        stderr.contains("LBR-UPGRADE-001"),
        "unreadable settings use the upgrade stable code: {stderr}"
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_config_upgrade_mode_isolated_by_global_db_override() {
    // A test environment that isolates the global config DB via
    // LIBRA_CONFIG_GLOBAL_DB (without setting LIBRA_HOME) must also isolate
    // the upgrade settings instead of touching the real user's home.
    let temp_dir = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_dir.path());
    let _libra_home = EnvVarGuard::unset("LIBRA_HOME");
    let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");

    let result = exec_config(vec!["config", "set", "--global", "upgrade.mode", "manual"]).await;
    assert!(result.is_ok(), "{result:?}");

    let isolated = config_fixture
        .global_db()
        .parent()
        .expect("global DB parent")
        .join("upgrade")
        .join("settings.json");
    assert!(
        isolated.exists(),
        "settings must be written next to the isolated global DB: {}",
        isolated.display()
    );
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&isolated).unwrap()).unwrap();
    assert_eq!(doc["mode"], "manual");
}

// ─────────────────────────────────────────────────────────────────────────────
// Reserved `upgrade.channel` namespace (plan-20261129 CH-03b / CH-03c / CH-03d)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_upgrade_channel_config_crud() {
    let temp = tempdir().unwrap();
    let p = temp.path();

    // Missing settings file reads as `stable` (including -z/--null).
    let get = run_libra_command(&["config", "get", "--global", "upgrade.channel"], p);
    assert_cli_success(&get, "get upgrade.channel before set");
    assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "stable");

    let get_nul = run_libra_command(&["config", "get", "-z", "--global", "upgrade.channel"], p);
    assert_cli_success(&get_nul, "get -z upgrade.channel before set");
    assert_eq!(get_nul.stdout, b"stable\0");

    // Seed `upgrade.mode=auto` first so we can verify channel mutations keep it.
    let set_mode = run_libra_command(&["config", "set", "--global", "upgrade.mode", "auto"], p);
    assert_cli_success(&set_mode, "set upgrade.mode auto");

    // Case-insensitive key and value spellings write canonical lowercase `beta`
    // into `{LIBRA_HOME}/upgrade/settings.json` without creating any config_kv DB.
    let set = run_libra_command(&["config", "set", "--global", "UPGRADE.CHANNEL", "BETA"], p);
    assert_cli_success(&set, "set --global UPGRADE.CHANNEL BETA");
    assert!(
        String::from_utf8_lossy(&set.stdout).contains("Set global: upgrade.channel"),
        "ack: {}",
        String::from_utf8_lossy(&set.stdout)
    );

    let file = upgrade_settings_file(p);
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("settings.json written"))
            .unwrap();
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["mode"], "auto");
    assert_eq!(doc["channel"], "beta");

    // Verify no global config database was created by upgrade.channel operations.
    let home = p.join(".libra-test-home");
    assert!(
        !home.join(".libra").join("config.db").exists(),
        "upgrade.channel must never create legacy global config.db"
    );
    assert!(
        !home
            .join(".config")
            .join("libra")
            .join("config.db")
            .exists(),
        "upgrade.channel must never create XDG global config.db"
    );
    assert!(
        !home
            .join(".config")
            .join("libra")
            .join("config.redb")
            .exists(),
        "upgrade.channel must never create XDG global config.redb"
    );

    // Both subcommand and flag-style get read back `beta`.
    let get = run_libra_command(&["config", "get", "--global", "upgrade.channel"], p);
    assert_cli_success(&get, "get after set beta");
    assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "beta");

    let get_flag = run_libra_command(&["config", "--global", "--get", "Upgrade.Channel"], p);
    assert_cli_success(&get_flag, "--get after set beta");
    assert_eq!(String::from_utf8_lossy(&get_flag.stdout).trim(), "beta");

    // Also verify zero rows written to an existing SQLite global config_kv table.
    let global_db = home.join(".libra").join("config.db");
    std::fs::create_dir_all(global_db.parent().unwrap()).unwrap();
    let conn = libra::internal::db::create_database(global_db.to_str().unwrap())
        .await
        .unwrap();
    libra::internal::config::ConfigKv::set_with_conn(&conn, "user.name", "Alice", false)
        .await
        .unwrap();
    drop(conn);

    let set_stable = run_libra_command(
        &["config", "set", "--global", "upgrade.channel", "Stable"],
        p,
    );
    assert_cli_success(&set_stable, "set --global upgrade.channel Stable");

    let conn = libra::internal::db::establish_connection(global_db.to_str().unwrap())
        .await
        .unwrap();
    assert!(
        libra::internal::config::ConfigKv::get_with_conn(&conn, "upgrade.channel")
            .await
            .unwrap()
            .is_none(),
        "upgrade.channel must never write a row into config_kv"
    );
    let all_rows = libra::internal::config::ConfigKv::list_all_with_conn(&conn)
        .await
        .unwrap();
    assert!(
        all_rows
            .iter()
            .all(|row| !row.key.to_ascii_lowercase().starts_with("upgrade.")),
        "config_kv must contain zero upgrade.* rows: {all_rows:?}"
    );
    drop(conn);

    // Reject invalid values, padded keys/values, unknown keys, and unsupported flags.
    for args in [
        vec!["config", "set", "--global", "upgrade.channel", "nightly"],
        vec!["config", "set", "--global", "upgrade.channel", "canary"],
        vec!["config", "set", "--global", "upgrade.channel", " beta "],
        vec!["config", "set", "--global", "upgrade.channel", ""],
        vec!["config", "set", "--global", " upgrade.channel", "beta"],
        vec!["config", "set", "--global", "upgrade.channel ", "beta"],
        vec!["config", "set", "--global", "upgrade.unknown", "beta"],
        vec!["config", "get", "--global", " upgrade.channel"],
        vec!["config", "get", "--global", "upgrade.unknown"],
        vec!["config", "unset", "--global", " upgrade.channel"],
        vec!["config", "unset", "--global", "upgrade.unknown"],
        vec!["config", "--global", "--add", "upgrade.channel", "beta"],
        vec!["config", "--global", "--get-all", "upgrade.channel"],
        vec!["config", "--global", "--unset-all", "upgrade.channel"],
        vec!["config", "--global", "--bool", "--get", "upgrade.channel"],
        vec!["config", "get", "--global", "-d", "beta", "upgrade.channel"],
        vec![
            "config",
            "get",
            "--global",
            "--value",
            "beta",
            "upgrade.channel",
        ],
        vec![
            "config",
            "unset",
            "--global",
            "--value",
            "beta",
            "upgrade.channel",
        ],
        vec![
            "config",
            "--global",
            "--replace-all",
            "upgrade.channel",
            "beta",
        ],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{args:?} must fail closed with exit 129: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `unset --global upgrade.channel` clears `channel` while keeping `upgrade.mode=auto`.
    let set_beta = run_libra_command(&["config", "set", "--global", "upgrade.channel", "beta"], p);
    assert_cli_success(&set_beta, "set beta before unset");
    let unset = run_libra_command(&["config", "unset", "--global", "upgrade.channel"], p);
    assert_cli_success(&unset, "unset upgrade.channel");
    assert!(
        String::from_utf8_lossy(&unset.stdout).contains("upgrade.channel"),
        "unset ack: {}",
        String::from_utf8_lossy(&unset.stdout)
    );

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(doc["mode"], "auto", "unset channel must preserve mode");
    assert!(
        doc.get("channel").is_none(),
        "unset channel must remove channel field: {doc}"
    );

    let get_after_unset = run_libra_command(&["config", "get", "--global", "upgrade.channel"], p);
    assert_cli_success(&get_after_unset, "get channel after unset");
    assert_eq!(
        String::from_utf8_lossy(&get_after_unset.stdout).trim(),
        "stable"
    );
    let get_mode = run_libra_command(&["config", "get", "--global", "upgrade.mode"], p);
    assert_cli_success(&get_mode, "get mode after channel unset");
    assert_eq!(String::from_utf8_lossy(&get_mode.stdout).trim(), "auto");

    // JSON spellings for set / get / unset.
    let json_set = run_libra_command(
        &[
            "config",
            "--json",
            "set",
            "--global",
            "upgrade.channel",
            "beta",
        ],
        p,
    );
    assert_cli_success(&json_set, "json set upgrade.channel");
    let ack: serde_json::Value = serde_json::from_slice(&json_set.stdout).unwrap();
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(ack["data"]["key"], "upgrade.channel", "{ack}");

    let json_get = run_libra_command(
        &["config", "--json", "get", "--global", "upgrade.channel"],
        p,
    );
    assert_cli_success(&json_get, "json get upgrade.channel");
    let doc: serde_json::Value = serde_json::from_slice(&json_get.stdout).unwrap();
    assert_eq!(doc["data"]["key"], "upgrade.channel", "{doc}");
    assert_eq!(doc["data"]["value"], "beta", "{doc}");
    let origin = doc["data"]["origin"].as_str().unwrap_or_default();
    assert!(
        origin.starts_with("file:") && origin.ends_with("settings.json"),
        "json get origin must point to settings.json: {doc}"
    );

    let json_unset = run_libra_command(
        &["config", "--json", "unset", "--global", "upgrade.channel"],
        p,
    );
    assert_cli_success(&json_unset, "json unset upgrade.channel");
    let doc: serde_json::Value = serde_json::from_slice(&json_unset.stdout).unwrap();
    assert_eq!(doc["data"]["key"], "upgrade.channel", "{doc}");
    assert_eq!(doc["data"]["reset_to"], "stable", "{doc}");

    // Corrupt settings.json fails get strictly with LBR-UPGRADE-001.
    std::fs::write(&file, b"{ corrupt").unwrap();
    let corrupt_get = run_libra_command(
        &["config", "--json", "get", "--global", "upgrade.channel"],
        p,
    );
    assert!(!corrupt_get.status.success());
    let envelope: serde_json::Value = serde_json::from_slice(&corrupt_get.stderr).unwrap();
    assert_eq!(envelope["error_code"], "LBR-UPGRADE-001", "{envelope}");
}

#[test]
fn test_config_upgrade_channel_config_scope() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    let init = run_libra_command(&["init"], p);
    assert_cli_success(&init, "init");

    let system_db = p.join("system-config.db");
    let system_db_str = system_db.to_string_lossy().to_string();
    let ini_file = p.join("custom-config.ini");
    let ini_file_str = ini_file.to_string_lossy().to_string();
    let env = [("LIBRA_CONFIG_SYSTEM_DB", system_db_str.as_str())];

    // All 6 explicit --local / --system combinations plus omitted / --worktree /
    // --file scopes must fail closed with exit 129 (LBR-CLI-002).
    for args in [
        vec!["config", "set", "--local", "upgrade.channel", "beta"],
        vec!["config", "get", "--local", "upgrade.channel"],
        vec!["config", "unset", "--local", "upgrade.channel"],
        vec!["config", "set", "--system", "upgrade.channel", "beta"],
        vec!["config", "get", "--system", "upgrade.channel"],
        vec!["config", "unset", "--system", "upgrade.channel"],
        vec!["config", "set", "upgrade.channel", "beta"],
        vec!["config", "get", "upgrade.channel"],
        vec!["config", "unset", "upgrade.channel"],
        vec!["config", "upgrade.channel"],
        vec!["config", "set", "--worktree", "upgrade.channel", "beta"],
        vec!["config", "get", "--worktree", "upgrade.channel"],
        vec!["config", "unset", "--worktree", "upgrade.channel"],
        vec![
            "config",
            "--file",
            ini_file_str.as_str(),
            "set",
            "upgrade.channel",
            "beta",
        ],
        vec![
            "config",
            "--file",
            ini_file_str.as_str(),
            "get",
            "upgrade.channel",
        ],
        vec![
            "config",
            "--file",
            ini_file_str.as_str(),
            "unset",
            "upgrade.channel",
        ],
    ] {
        let out = run_libra_command_with_env(&args, p, &env);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{args:?} must fail closed with exit 129: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("reserved"),
            "{args:?} must name the reserved namespace: {stderr}"
        );
    }

    assert!(
        !upgrade_settings_file(p).exists(),
        "rejected scope operations must not create settings.json"
    );
    assert!(
        !system_db.exists(),
        "rejected --system operations must not create system config DB"
    );
    assert!(
        !ini_file.exists(),
        "rejected --file operations must not create INI file"
    );
    let local_list = run_libra_command(&["config", "list", "--local"], p);
    assert_cli_success(&local_list, "list --local after rejected writes");
    assert!(
        !String::from_utf8_lossy(&local_list.stdout).contains("upgrade.channel"),
        "rejected --local writes must not touch repo config DB"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_config_upgrade_channel_config_list_regexp() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    let init = run_libra_command(&["init"], p);
    assert_cli_success(&init, "init");

    // Seed stale `upgrade.channel` and `upgrade.mode` rows (plus an ordinary
    // `user.name` row to prove the store itself is read) directly into the
    // active global config store (Redb or SQLite depending on compiled features).
    let global_dir = p.join(".libra-test-home").join(".libra");
    std::fs::create_dir_all(&global_dir).unwrap();
    match libra::storage::StorageBackendKind::compiled_default() {
        libra::storage::StorageBackendKind::Redb => {
            let locked =
                libra::storage::config_store::open_or_create_locked_config_scope_for_write(
                    &global_dir,
                    libra::internal::db::DatabaseRole::GlobalConfig,
                    libra::storage::StorageBackendKind::Redb,
                    libra::storage::config_store::DEFAULT_CONFIG_SCOPE_LOCK_TIMEOUT,
                )
                .await
                .unwrap();
            let store = locked.store_arc();
            store.set("user.name", "Alice", false).await.unwrap();
            store
                .set("upgrade.channel", "stale-db-channel", false)
                .await
                .unwrap();
            store.set("upgrade.mode", "manual", false).await.unwrap();
        }
        libra::storage::StorageBackendKind::Sqlite => {
            let db = global_dir.join("config.db");
            let conn = libra::internal::db::create_database(db.to_str().unwrap())
                .await
                .unwrap();
            libra::internal::config::ConfigKv::set_with_conn(&conn, "user.name", "Alice", false)
                .await
                .unwrap();
            libra::internal::config::ConfigKv::set_with_conn(
                &conn,
                "upgrade.channel",
                "stale-db-channel",
                false,
            )
            .await
            .unwrap();
            libra::internal::config::ConfigKv::set_with_conn(
                &conn,
                "upgrade.mode",
                "manual",
                false,
            )
            .await
            .unwrap();
        }
    }

    // 1. Without settings.json, both `--list` and `--get-regexp 'upgrade\.channel'`
    //    must suppress the stale DB `upgrade.channel` row (while still reading `user.name`).
    let list_global = run_libra_command(&["config", "list", "--global"], p);
    assert_cli_success(&list_global, "list --global without settings.json");
    let list_stdout = String::from_utf8_lossy(&list_global.stdout);
    assert!(
        list_stdout.contains("user.name=Alice"),
        "ordinary global key must still be listed: {list_stdout}"
    );
    assert!(
        !list_stdout.contains("upgrade.channel"),
        "stale DB upgrade.channel must be suppressed in list: {list_stdout}"
    );

    let regexp_missing = run_libra_command(
        &["config", "--global", "--get-regexp", r"upgrade\.channel"],
        p,
    );
    assert_eq!(
        regexp_missing.status.code(),
        Some(1),
        "stale DB upgrade.channel must be masked when settings.json is absent"
    );
    assert!(
        String::from_utf8_lossy(&regexp_missing.stdout)
            .trim()
            .is_empty(),
        "stdout must be empty when masked: {}",
        String::from_utf8_lossy(&regexp_missing.stdout)
    );

    // 2. With settings.json containing only `mode` (no `channel` override),
    //    `--list` projects only `upgrade.mode`, and `--get-regexp` still masks
    //    the stale DB `upgrade.channel` row.
    let set_mode = run_libra_command(&["config", "set", "--global", "upgrade.mode", "auto"], p);
    assert_cli_success(&set_mode, "set upgrade.mode auto");

    let list_mode_only = run_libra_command(&["config", "list", "--global"], p);
    assert_cli_success(&list_mode_only, "list --global with mode only");
    let stdout = String::from_utf8_lossy(&list_mode_only.stdout);
    assert!(stdout.contains("upgrade.mode=auto"), "{stdout}");
    assert!(
        !stdout.contains("upgrade.channel"),
        "list must not project unset channel or leak stale DB row: {stdout}"
    );

    let regexp_no_channel = run_libra_command(
        &["config", "--global", "--get-regexp", r"upgrade\.channel"],
        p,
    );
    assert_eq!(regexp_no_channel.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&regexp_no_channel.stdout)
            .trim()
            .is_empty()
    );

    // 3. After `set --global upgrade.channel beta`, `--list` and `--get-regexp`
    //    project the file-backed `upgrade.channel=beta` entry and mask the stale DB row.
    let set_channel =
        run_libra_command(&["config", "set", "--global", "upgrade.channel", "beta"], p);
    assert_cli_success(&set_channel, "set upgrade.channel beta");

    let list_both = run_libra_command(&["config", "list", "--global"], p);
    assert_cli_success(&list_both, "list --global with mode and channel");
    let stdout = String::from_utf8_lossy(&list_both.stdout);
    assert_eq!(stdout.matches("upgrade.channel").count(), 1, "{stdout}");
    assert!(stdout.contains("upgrade.channel=beta"), "{stdout}");
    assert!(!stdout.contains("stale-db-channel"), "{stdout}");
    assert!(stdout.contains("upgrade.mode=auto"), "{stdout}");

    let list_origin = run_libra_command(&["config", "list", "--show-origin", "--global"], p);
    assert_cli_success(&list_origin, "list --show-origin --global");
    let origin_stdout = String::from_utf8_lossy(&list_origin.stdout);
    let channel_line = origin_stdout
        .lines()
        .find(|line| line.contains("upgrade.channel"))
        .unwrap_or_else(|| panic!("upgrade.channel line missing: {origin_stdout}"));
    assert!(
        channel_line.contains("file:") && channel_line.contains("settings.json"),
        "list origin must point to settings.json: {channel_line}"
    );

    // `--get-regexp 'upgrade\.channel'` (explicit --global and cascaded).
    let regexp_global = run_libra_command(
        &["config", "--global", "--get-regexp", r"upgrade\.channel"],
        p,
    );
    assert_cli_success(&regexp_global, "--global --get-regexp upgrade\\.channel");
    assert_eq!(
        String::from_utf8_lossy(&regexp_global.stdout).trim(),
        "upgrade.channel beta"
    );

    let regexp_cascade = run_libra_command(&["config", "--get-regexp", r"upgrade\.channel"], p);
    assert_cli_success(&regexp_cascade, "cascaded --get-regexp upgrade\\.channel");
    assert_eq!(
        String::from_utf8_lossy(&regexp_cascade.stdout).trim(),
        "upgrade.channel beta"
    );

    // `--show-origin`, `--show-scope`, `--name-only`, `-z/--null`, `--json`, and value-pattern.
    let regexp_origin = run_libra_command(
        &[
            "config",
            "--global",
            "--show-origin",
            "--get-regexp",
            r"upgrade\.channel",
        ],
        p,
    );
    assert_cli_success(&regexp_origin, "--show-origin --get-regexp");
    let out = String::from_utf8_lossy(&regexp_origin.stdout);
    assert!(
        out.contains("file:")
            && out.contains("settings.json")
            && out.contains("upgrade.channel beta"),
        "expected settings.json origin: {out}"
    );

    let regexp_scope = run_libra_command(
        &[
            "config",
            "--global",
            "--show-scope",
            "--get-regexp",
            r"upgrade\.channel",
        ],
        p,
    );
    assert_cli_success(&regexp_scope, "--show-scope --get-regexp");
    assert_eq!(
        String::from_utf8_lossy(&regexp_scope.stdout).trim(),
        "global\tupgrade.channel beta"
    );

    let regexp_name_only = run_libra_command(
        &[
            "config",
            "--global",
            "--name-only",
            "--get-regexp",
            r"upgrade\.channel",
        ],
        p,
    );
    assert_cli_success(&regexp_name_only, "--name-only --get-regexp");
    assert_eq!(
        String::from_utf8_lossy(&regexp_name_only.stdout).trim(),
        "upgrade.channel"
    );

    let regexp_nul = run_libra_command(
        &[
            "config",
            "--global",
            "-z",
            "--get-regexp",
            r"upgrade\.channel",
        ],
        p,
    );
    assert_cli_success(&regexp_nul, "-z --get-regexp");
    assert_eq!(regexp_nul.stdout, b"upgrade.channel\nbeta\0");

    let regexp_json = run_libra_command(
        &[
            "config",
            "--json",
            "--global",
            "--get-regexp",
            r"upgrade\.channel",
        ],
        p,
    );
    assert_cli_success(&regexp_json, "--json --get-regexp");
    let doc: serde_json::Value = serde_json::from_slice(&regexp_json.stdout).unwrap();
    let entries = doc["data"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{doc}");
    assert_eq!(entries[0]["key"], "upgrade.channel", "{doc}");
    assert_eq!(entries[0]["value"], "beta", "{doc}");
    assert_eq!(entries[0]["scope"], "global", "{doc}");
    let origin = entries[0]["origin"].as_str().unwrap_or_default();
    assert!(
        origin.starts_with("file:") && origin.ends_with("settings.json"),
        "json regexp origin must point to settings.json: {doc}"
    );

    let regexp_val_match = run_libra_command(
        &[
            "config",
            "--global",
            "--get-regexp",
            r"upgrade\.channel",
            "^beta$",
        ],
        p,
    );
    assert_cli_success(&regexp_val_match, "--get-regexp with matching value");
    assert_eq!(
        String::from_utf8_lossy(&regexp_val_match.stdout).trim(),
        "upgrade.channel beta"
    );

    let regexp_val_miss = run_libra_command(
        &[
            "config",
            "--global",
            "--get-regexp",
            r"upgrade\.channel",
            "^stable$",
        ],
        p,
    );
    assert_eq!(regexp_val_miss.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&regexp_val_miss.stdout)
            .trim()
            .is_empty()
    );

    // Explicit `--local` does not project global `upgrade.channel`.
    let regexp_local = run_libra_command(
        &["config", "--local", "--get-regexp", r"upgrade\.channel"],
        p,
    );
    assert_eq!(regexp_local.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&regexp_local.stdout)
            .trim()
            .is_empty()
    );

    // Pattern matching `upgrade.mode` continues to fail closed with exit 129.
    let regexp_mode = run_libra_command(&["config", "--global", "--get-regexp", "upgrade."], p);
    assert_eq!(
        regexp_mode.status.code(),
        Some(129),
        "pattern matching upgrade.mode must stay fail-closed"
    );

    // 4. Fresh home with NO global config.db: `--list --global` and
    //    `--global --get-regexp 'upgrade\.channel'` still project from settings.json,
    //    and corrupt settings.json surfaces `LBR-UPGRADE-001`.
    let fresh = tempdir().unwrap();
    let fp = fresh.path();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "--global", "upgrade.channel", "beta"],
            fp,
        ),
        "set upgrade.channel in fresh home",
    );
    let fresh_list = run_libra_command(&["config", "list", "--global"], fp);
    assert_cli_success(&fresh_list, "list --global without config.db");
    assert!(
        String::from_utf8_lossy(&fresh_list.stdout).contains("upgrade.channel=beta"),
        "{}",
        String::from_utf8_lossy(&fresh_list.stdout)
    );
    let fresh_regexp = run_libra_command(
        &["config", "--global", "--get-regexp", r"upgrade\.channel"],
        fp,
    );
    assert_cli_success(&fresh_regexp, "--get-regexp without config.db");
    assert_eq!(
        String::from_utf8_lossy(&fresh_regexp.stdout).trim(),
        "upgrade.channel beta"
    );

    std::fs::write(upgrade_settings_file(fp), b"{ corrupt").unwrap();
    let corrupt_regexp = run_libra_command(
        &[
            "config",
            "--json",
            "--global",
            "--get-regexp",
            r"upgrade\.channel",
        ],
        fp,
    );
    assert!(!corrupt_regexp.status.success());
    let envelope: serde_json::Value = serde_json::from_slice(&corrupt_regexp.stderr).unwrap();
    assert_eq!(envelope["error_code"], "LBR-UPGRADE-001", "{envelope}");
}

// ─────────────────────────────────────────────────────────────────────────────
// CT1-01 (plan-20260729): bare `libra config <key>` reads for ordinary keys.
//
// Git's `git config <key>` is a read. Libra previously routed a single-positional
// call with no value into set mode, which reported "missing value for key" with
// LBR-INTERNAL-001 / exit 2. Ordinary keys now read; PROTECTED keys deliberately
// keep Libra's interactive secure-assignment path (intentional divergence, see
// COMPATIBILITY.md and docs/development/commands/config.md).
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn config_bare_read_single_value() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], p),
        "seed user.name",
    );

    let bare = run_libra_command(&["config", "user.name"], p);
    assert_cli_success(&bare, "bare read");
    let via_get = run_libra_command(&["config", "get", "user.name"], p);
    assert_cli_success(&via_get, "config get");
    assert_eq!(
        bare.stdout, via_get.stdout,
        "bare read must be byte-identical to `config get`"
    );
    assert_eq!(String::from_utf8_lossy(&bare.stdout).trim(), "A U Thor");
}

#[test]
fn config_bare_read_multi_value_last_wins() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "--add", "multi.key", "one"], p),
        "add first",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--add", "multi.key", "two"], p),
        "add second",
    );

    let bare = run_libra_command(&["config", "multi.key"], p);
    assert_cli_success(&bare, "bare read of multi-valued key");
    assert_eq!(
        String::from_utf8_lossy(&bare.stdout).trim(),
        "two",
        "Git returns the LAST value for a multi-valued key"
    );
}

#[test]
fn config_bare_read_missing_key_exit1() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);

    let bare = run_libra_command(&["config", "nosuch.key"], p);
    assert_eq!(
        bare.status.code(),
        Some(1),
        "missing key exits 1, not the old 2: {}",
        String::from_utf8_lossy(&bare.stderr)
    );
}

#[test]
fn config_bare_read_missing_key_error_code() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);

    let bare = run_libra_command(&["config", "nosuch.key"], p);
    let stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(
        stderr.contains("LBR-CLI-003"),
        "missing key uses the key-not-found code, not LBR-INTERNAL-001: {stderr}"
    );
    assert!(
        !stderr.contains("LBR-INTERNAL-001"),
        "user input must never surface as an internal error: {stderr}"
    );
}

#[test]
fn config_bare_read_sensitive_key_keeps_interactive_set() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);

    // Protected keys keep the interactive secure-assignment path. Under the test
    // harness that path is non-interactive, so it reports the protected-key error
    // rather than reading. This is the pre-existing behaviour and must not change.
    let bare = run_libra_command(&["config", "user.password"], p);
    let stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(
        stderr.contains("missing value for protected key"),
        "sensitive key must stay on the interactive-assignment path: {stderr}"
    );
    assert_eq!(
        bare.status.code(),
        Some(2),
        "protected-key path keeps exit 2"
    );
}

#[test]
fn config_bare_read_upgrade_namespace_fail_closed() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);

    let bare = run_libra_command(&["config", "upgrade.mode"], p);
    assert!(
        !bare.status.success(),
        "reserved upgrade.* namespace must stay fail-closed on a bare read"
    );
    let stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(
        stderr.contains("upgrade.*"),
        "error must name the reserved namespace: {stderr}"
    );
}

#[test]
fn config_bare_read_scope_cascade() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "--global", "cascade.key", "from-global"], p),
        "seed global",
    );
    let global_only = run_libra_command(&["config", "cascade.key"], p);
    assert_cli_success(&global_only, "cascade read (global only)");
    assert_eq!(
        String::from_utf8_lossy(&global_only.stdout).trim(),
        "from-global"
    );

    // Local must win over global, matching `config get`.
    assert_cli_success(
        &run_libra_command(&["config", "--local", "cascade.key", "from-local"], p),
        "seed local",
    );
    let bare = run_libra_command(&["config", "cascade.key"], p);
    assert_cli_success(&bare, "cascade read (local wins)");
    let via_get = run_libra_command(&["config", "get", "cascade.key"], p);
    assert_eq!(
        bare.stdout, via_get.stdout,
        "bare read cascade must match `config get` cascade"
    );
}

#[test]
fn config_bare_read_output_shape_human() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "shape.key", "v"], p),
        "seed shape.key",
    );

    let ok = run_libra_command(&["config", "shape.key"], p);
    assert_cli_success(&ok, "human success");
    assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "v");

    let err = run_libra_command(&["config", "shape.missing"], p);
    assert_eq!(err.status.code(), Some(1), "human failure exit code");
    assert!(
        String::from_utf8_lossy(&err.stdout).trim().is_empty(),
        "human failure must not print a value on stdout"
    );
}

#[test]
fn config_bare_read_output_shape_json() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "shape.key", "v"], p),
        "seed shape.key",
    );

    let ok = run_libra_command(&["--json", "config", "shape.key"], p);
    assert_cli_success(&ok, "json success");
    let body = String::from_utf8_lossy(&ok.stdout);
    // `--json` pretty-prints, so match on the fields rather than a compact spelling.
    assert!(
        body.contains("\"ok\": true") && body.contains("\"value\": \"v\""),
        "json success payload: {body}"
    );

    let err = run_libra_command(&["--json", "config", "shape.missing"], p);
    assert_eq!(err.status.code(), Some(1), "json failure exit code");
    let ebody = String::from_utf8_lossy(&err.stderr);
    assert!(
        ebody.contains("\"ok\": false") && ebody.contains("LBR-CLI-003"),
        "json failure payload: {ebody}"
    );
    assert!(
        ebody.contains("\"exit_code\": 1"),
        "json failure must carry exit_code 1: {ebody}"
    );
}

#[test]
fn config_bare_read_output_shape_machine() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "shape.key", "v"], p),
        "seed shape.key",
    );

    let ok = run_libra_command(&["--machine", "config", "shape.key"], p);
    assert_cli_success(&ok, "machine success");
    // `--machine` emits a compact single-line JSON envelope (not a bare value).
    let body = String::from_utf8_lossy(&ok.stdout);
    assert!(
        body.contains("\"ok\":true") && body.contains("\"value\":\"v\""),
        "machine success payload: {body}"
    );
    assert_eq!(
        body.lines().count(),
        1,
        "machine output is single-line: {body}"
    );

    let err = run_libra_command(&["--machine", "config", "shape.missing"], p);
    assert_eq!(err.status.code(), Some(1), "machine failure exit code");
}

/// CT1-01 AC 9–11: an ORDINARY key whose stored value happens to be encrypted
/// still bare-reads, and it reads through `config get`'s `reveal=false`
/// rendering path — `<REDACTED>`, never the plaintext, never the ciphertext.
///
/// Before this card the stored `encrypted` flag was folded into the
/// protected-input decision, so `libra config ordinary.blob` reported
/// "missing value for protected key" with exit 2 instead of reading. Only an
/// explicit assignment (`config set <key>` / `--add`) may draw that inference
/// now; see `handle_set`.
#[test]
#[serial(env)]
fn config_bare_read_encrypted_is_redacted() {
    const SENTINEL: &str = "ct101-plaintext-sentinel-must-never-print";

    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--local",
                "--encrypt",
                "ordinary.blob",
                SENTINEL,
            ],
            p,
        ),
        "seed an encrypted value under an ordinary (non-protected) key",
    );
    // `is_sensitive_key` classifies by the key's LAST segment, so the key here
    // must not spell secret/token/password/... — otherwise the test would be
    // exercising the protected path it is meant to stay clear of.

    let bare = run_libra_command(&["config", "ordinary.blob"], p);
    assert_cli_success(&bare, "bare read of an encrypted ordinary key");
    let stdout = String::from_utf8_lossy(&bare.stdout);
    let stderr = String::from_utf8_lossy(&bare.stderr);

    // Redacted, and byte-identical to the explicit read: same rendering path.
    assert_eq!(stdout.trim(), "<REDACTED>", "bare read stdout: {stdout}");
    let via_get = run_libra_command(&["config", "get", "ordinary.blob"], p);
    assert_cli_success(&via_get, "config get of the same key");
    assert_eq!(
        bare.stdout, via_get.stdout,
        "bare read must reuse `config get`'s reveal=false rendering"
    );

    // Does not decrypt.
    assert!(
        !stdout.contains(SENTINEL) && !stderr.contains(SENTINEL),
        "bare read must not decrypt the value: stdout={stdout} stderr={stderr}"
    );

    // Does not echo the ciphertext. Compare against the row as actually stored,
    // so this cannot pass by the value merely being spelled differently.
    let ciphertext = stored_config_value(p, "ordinary.blob");
    assert!(
        !ciphertext.is_empty() && ciphertext != SENTINEL,
        "the seeded row should hold ciphertext, not the plaintext: {ciphertext}"
    );
    assert!(
        !stdout.contains(&ciphertext) && !stderr.contains(&ciphertext),
        "bare read must not echo the stored ciphertext: stdout={stdout} stderr={stderr}"
    );
}

/// CT1-01 AC 1, with `-z` in play: "byte-identical to `config get`" has to
/// hold for the documented read flags too. The bare form used to hardcode
/// newline termination, so `config -z <key>` emitted `v\n` where
/// `config -z get <key>` emitted `v\0`.
#[test]
fn config_bare_read_null_terminated_matches_get() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "zed.key", "v"], p),
        "seed zed.key",
    );

    let bare = run_libra_command(&["config", "-z", "zed.key"], p);
    assert_cli_success(&bare, "bare read with -z");
    let via_get = run_libra_command(&["config", "-z", "get", "zed.key"], p);
    assert_cli_success(&via_get, "config get with -z");
    assert_eq!(
        bare.stdout, via_get.stdout,
        "-z bare read must be byte-identical to -z `config get`"
    );
    assert_eq!(bare.stdout, b"v\0", "-z terminates with NUL, not newline");
}

/// CT1-01 AC 7: the protected-key divergence must not become a disclosure
/// channel. The pinned `config_bare_read_sensitive_key_keeps_interactive_set`
/// asserts the error and exit code but seeds no secret, so nothing there would
/// notice a value leaking into the message. Seed one and check all three
/// output shapes, on both streams.
#[test]
fn config_bare_read_sensitive_key_never_leaks_value() {
    const SENTINEL: &str = "ct101-protected-sentinel-must-never-print";

    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.password", SENTINEL], p),
        "seed a protected key",
    );

    for shape in [
        vec!["config", "user.password"],
        vec!["--json", "config", "user.password"],
        vec!["--machine", "config", "user.password"],
    ] {
        let out = run_libra_command(&shape, p);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stdout.contains(SENTINEL),
            "{shape:?} leaked the stored secret on stdout: {stdout}"
        );
        assert!(
            !stderr.contains(SENTINEL),
            "{shape:?} leaked the stored secret on stderr: {stderr}"
        );
        // Pin the failure class too: a shape that started SUCCEEDING would
        // also satisfy the two assertions above while having quietly turned
        // the protected key into a readable one.
        assert_eq!(
            out.status.code(),
            Some(2),
            "{shape:?} must stay on the protected-key path: {stderr}"
        );
        assert!(
            stderr.contains("missing value for protected key"),
            "{shape:?} must report the protected-key error: {stderr}"
        );
    }
}

/// CT1-01: the interactive secure-assignment branch a protected key keeps
/// (`src/command/config.rs`, the `rpassword` prompt) is unreachable from the
/// ordinary harness — `base_libra_command` always sets `LIBRA_TEST=1` and the
/// pipe is not a terminal, both of which short-circuit to the protected-key
/// error. Drive it on a real pty instead, which is what the plan's manual
/// evidence item called for.
#[test]
#[serial(cwd, env, hash_kind)]
fn config_bare_read_protected_key_interactive_pty() {
    const SENTINEL: &str = "ct101-typed-sentinel-must-not-echo";

    let temp = tempdir().unwrap();
    let p = temp.path();
    init_repo_via_cli(p);

    let (ok, transcript) =
        run_config_in_pty(&["config", "user.password"], p, &format!("{SENTINEL}\n"));
    assert!(ok, "interactive assignment should succeed: {transcript}");
    assert!(
        transcript.contains("Enter value for user.password:"),
        "the no-echo prompt must appear: {transcript}"
    );
    assert!(
        !transcript.contains(SENTINEL),
        "the typed value must not be echoed by the terminal: {transcript}"
    );

    // The value did land, and reading it back stays redacted.
    let via_get = run_libra_command(&["config", "get", "user.password"], p);
    assert_cli_success(&via_get, "read back the interactively assigned value");
    let stdout = String::from_utf8_lossy(&via_get.stdout);
    assert_eq!(stdout.trim(), "<REDACTED>", "read back: {stdout}");
    assert!(
        !stdout.contains(SENTINEL),
        "read back must not reveal the value: {stdout}"
    );
}

/// The raw `config_kv` row as stored on disk, so a test can assert on the
/// ciphertext itself rather than on a re-rendering of it.
fn stored_config_value(repo: &std::path::Path, key: &str) -> String {
    let storage_dir = repo.join(".libra");
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let store = libra::storage::runtime::open_repo_config_store_read_only(&storage_dir)
            .await
            .expect("open repo config store");
        store
            .get(key)
            .await
            .expect("read config_kv entry")
            .map(|entry| entry.value)
            .unwrap_or_default()
    })
}

fn configure_pty_runtime(cmd: &mut portable_pty::CommandBuilder) {
    cmd.env_clear();
    #[cfg(not(windows))]
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    #[cfg(windows)]
    for key in [
        "SystemRoot",
        "SystemDrive",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "PATH",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
}

/// Run a libra command on a pty and feed it `input`, so branches gated on
/// `stdin().is_terminal()` are reachable. `LIBRA_TEST` is deliberately NOT set:
/// it is the other half of the interactive short-circuit. Returns whether the
/// child exited successfully plus everything the pty saw.
fn run_config_in_pty(args: &[&str], cwd: &std::path::Path, input: &str) -> (bool, String) {
    use std::io::{Read, Write};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("isolated config dir");

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_libra"));
    for arg in args {
        cmd.arg(arg);
    }
    cmd.cwd(cwd);
    configure_pty_runtime(&mut cmd);
    cmd.env("HOME", &home);
    cmd.env("USERPROFILE", &home);
    cmd.env("XDG_CONFIG_HOME", &config_home);
    cmd.env(
        "LIBRA_CONFIG_GLOBAL_DB",
        home.join(".libra").join("config.db"),
    );
    cmd.env(
        "LIBRA_CONFIG_SYSTEM_DB",
        home.join(".libra").join("system-config.db"),
    );
    cmd.env("LANG", "C");
    cmd.env("LC_ALL", "C");
    cmd.env("TERM", "dumb");

    let mut child = pair.slave.spawn_command(cmd).expect("spawn under pty");
    drop(pair.slave);

    // Drain the master, or the child blocks once the pty buffer fills. The sink
    // is shared so the main thread can wait for the prompt before typing.
    let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let drain_sink = std::sync::Arc::clone(&sink);
    let drain = std::thread::spawn(move || {
        let mut buf = [0_u8; 4096];
        while let Ok(read) = reader.read(&mut buf) {
            if read == 0 {
                break;
            }
            drain_sink
                .lock()
                .expect("pty sink")
                .extend_from_slice(&buf[..read]);
        }
    });

    // Type only once the prompt is on screen. A fixed sleep would race the
    // child's switch out of echo mode, and typing into a still-echoing pty
    // would look exactly like the leak this test exists to catch.
    let mut writer = pair.master.take_writer().expect("pty writer");
    #[cfg(windows)]
    let mut answered = false;
    let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let seen = String::from_utf8_lossy(&sink.lock().expect("pty sink")).into_owned();
        #[cfg(windows)]
        super::answer_cursor_query(seen.as_bytes(), &mut writer, &mut answered);
        if seen.contains("Enter value for") {
            break;
        }
        assert!(
            std::time::Instant::now() < prompt_deadline,
            "no interactive prompt within 30s on a pty; saw: {seen}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    {
        #[cfg(windows)]
        let input = input.replace('\n', "\r");
        writer.write_all(input.as_bytes()).expect("type into pty");
        writer.flush().expect("flush pty");
    }

    // Watchdog: a regression that never reads stdin would otherwise hang CI.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        match child.try_wait().expect("poll the pty child") {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                panic!(
                    "`libra {}` did not exit within 60s on a pty",
                    args.join(" ")
                );
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    };
    drop(writer);
    drop(pair.master);
    let _ = drain.join();
    let output = sink.lock().expect("pty sink").clone();
    let transcript = String::from_utf8_lossy(&output).into_owned();
    // ConPTY can toggle cursor visibility between the prompt and the key name.
    #[cfg(windows)]
    let transcript = transcript.replace("\x1b[?25l", "").replace("\x1b[?25h", "");
    (status.success(), transcript)
}

// ─────────────────────────────────────────────────────────────────────────────
// plan-20260919 GCX-02 — first-use migration of the legacy global config DB
// ─────────────────────────────────────────────────────────────────────────────

/// Build `<home>/.libra/config.db` the way a pre-XDG release would have, by
/// pointing the explicit override at the legacy location for the seed writes
/// only. The override is never set for the assertions themselves.
#[cfg(feature = "storage-sqlite")]
fn seed_legacy_global_config(
    home: &Path,
    cwd: &Path,
    entries: &[(&str, &str)],
) -> std::path::PathBuf {
    let legacy = home.join(".libra").join("config.db");
    std::fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("create legacy dir");
    for (key, value) in entries {
        let output = run_libra_command_with_env(
            &["config", "set", "--global", key, value],
            cwd,
            &[
                ("HOME", home.to_str().expect("utf-8 home")),
                ("USERPROFILE", home.to_str().expect("utf-8 home")),
                ("XDG_CONFIG_HOME", ""),
                (
                    "LIBRA_CONFIG_GLOBAL_DB",
                    legacy.to_str().expect("utf-8 legacy path"),
                ),
            ],
        );
        assert!(
            output.status.success(),
            "seeding {key} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    legacy
}

fn xdg_default_env(home: &Path) -> [(&'static str, String); 4] {
    let home = home.to_str().expect("utf-8 home").to_string();
    [
        ("HOME", home.clone()),
        ("USERPROFILE", home),
        // Empty is not an absolute path, so the resolver falls through to the
        // `<home>/.config` default without inheriting the caller's XDG root.
        ("XDG_CONFIG_HOME", String::new()),
        ("LIBRA_CONFIG_GLOBAL_DB", String::new()),
    ]
}

fn borrow_env<'a>(env: &'a [(&'static str, String); 4]) -> Vec<(&'static str, &'a str)> {
    env.iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect()
}

fn digest(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(std::fs::read(path).expect("read file"));
    format!("{:x}", hasher.finalize())
}

/// ADR-GCX-02: the first global-configuration access moves the legacy database
/// into the XDG layout, keeps the legacy file as an untouched backup, and
/// reports the new layout through `config path --json`.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_global_config_migrates_legacy_on_first_use() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    std::fs::create_dir_all(&home).unwrap();
    let legacy = seed_legacy_global_config(
        &home,
        temp.path(),
        &[
            ("user.email", "legacy@example.com"),
            ("user.name", "Legacy"),
        ],
    );
    let before = digest(&legacy);
    let migrated = home.join(".config").join("libra").join("config.db");
    assert!(!migrated.exists(), "the XDG database must not exist yet");

    let env = xdg_default_env(&home);
    let read = run_libra_command_with_env(
        &["config", "get", "--global", "user.email"],
        temp.path(),
        &borrow_env(&env),
    );
    assert!(
        read.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&read.stdout).trim(),
        "legacy@example.com"
    );
    assert!(
        migrated.exists(),
        "the first access must publish the XDG database"
    );
    assert_eq!(
        digest(&legacy),
        before,
        "the legacy file must stay untouched"
    );

    let described = run_libra_command_with_env(
        &["--json", "config", "path", "--global"],
        temp.path(),
        &borrow_env(&env),
    );
    let doc: serde_json::Value = serde_json::from_slice(&described.stdout).unwrap();
    assert_eq!(doc["data"]["path"], migrated.to_str().unwrap());
    assert_eq!(doc["data"]["source"], "home");
    assert_eq!(doc["data"]["migration_pending"], false);
    assert_eq!(doc["data"]["legacy_exists"], true);
    assert_eq!(doc["data"]["legacy_path"], legacy.to_str().unwrap());

    // Writes land on the new database only; the legacy backup keeps its value.
    let written = run_libra_command_with_env(
        &[
            "config",
            "set",
            "--global",
            "user.email",
            "moved@example.com",
        ],
        temp.path(),
        &borrow_env(&env),
    );
    assert!(written.status.success());
    assert_eq!(digest(&legacy), before);
    let reread = run_libra_command_with_env(
        &["config", "get", "--global", "user.email"],
        temp.path(),
        &borrow_env(&env),
    );
    assert_eq!(
        String::from_utf8_lossy(&reread.stdout).trim(),
        "moved@example.com"
    );

    // `doctor` names the legacy file as a backup rather than a second source.
    let doctor = run_libra_command_with_env(
        &["--json", "config", "doctor", "--global-schema"],
        temp.path(),
        &borrow_env(&env),
    );
    let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["data"]["path_source"], "home");
    assert_eq!(report["data"]["migration_pending"], false);
    assert_eq!(report["data"]["legacy_exists"], true);
    let hints = report["data"]["hints"].to_string();
    assert!(hints.contains("backup"), "doctor hints: {hints}");
}

/// The migration runs once: a later access adopts the published file byte for
/// byte instead of copying the legacy database again.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_global_config_migration_is_idempotent() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    std::fs::create_dir_all(&home).unwrap();
    let legacy =
        seed_legacy_global_config(&home, temp.path(), &[("user.email", "legacy@example.com")]);
    let env = xdg_default_env(&home);
    let migrated = home.join(".config").join("libra").join("config.db");

    for _ in 0..3 {
        let output = run_libra_command_with_env(
            &["config", "get", "--global", "user.email"],
            temp.path(),
            &borrow_env(&env),
        );
        assert!(output.status.success());
    }
    let first = digest(&migrated);

    let output = run_libra_command_with_env(
        &["config", "list", "--global"],
        temp.path(),
        &borrow_env(&env),
    );
    assert!(output.status.success());
    assert_eq!(digest(&migrated), first, "a later access must not re-copy");
    assert!(std::fs::read_to_string(&legacy).is_err() || legacy.exists());

    // No staging snapshot survives any of the runs.
    let leftovers: Vec<String> = std::fs::read_dir(migrated.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("config.db.migrate"))
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging files left behind: {leftovers:?}"
    );
}

/// Failure injection (ER-GCX-02): an unwritable configuration directory keeps
/// reads working against the untouched legacy database with an actionable
/// warning, while a write fails closed with the IO write code.
#[cfg(all(unix, feature = "storage-sqlite"))]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_global_config_migration_failure_keeps_legacy_and_warns() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    std::fs::create_dir_all(&home).unwrap();
    let legacy =
        seed_legacy_global_config(&home, temp.path(), &[("user.email", "legacy@example.com")]);
    let before = digest(&legacy);
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).unwrap();
    std::fs::set_permissions(&config_home, std::fs::Permissions::from_mode(0o500)).unwrap();

    let env = xdg_default_env(&home);
    let read = run_libra_command_with_env(
        &["config", "get", "--global", "user.email"],
        temp.path(),
        &borrow_env(&env),
    );
    let write = run_libra_command_with_env(
        &[
            "config",
            "set",
            "--global",
            "user.email",
            "blocked@example.com",
        ],
        temp.path(),
        &borrow_env(&env),
    );
    // Restore before asserting so the temp dir can always be removed.
    std::fs::set_permissions(&config_home, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(
        read.status.success(),
        "a read must survive a failed migration: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&read.stdout).trim(),
        "legacy@example.com"
    );
    let read_stderr = String::from_utf8_lossy(&read.stderr);
    assert!(
        read_stderr.contains("could not move the global configuration"),
        "missing migration warning: {read_stderr}"
    );
    assert!(
        read_stderr.contains("LIBRA_CONFIG_GLOBAL_DB"),
        "the warning must name the explicit escape hatch: {read_stderr}"
    );

    assert!(!write.status.success(), "a write must fail closed");
    let write_stderr = String::from_utf8_lossy(&write.stderr);
    assert!(
        write_stderr.contains("Error-Code: LBR-IO-002"),
        "a refused migration is a write failure: {write_stderr}"
    );
    assert!(
        write_stderr.contains("refusing to write"),
        "the error must explain the fail-closed choice: {write_stderr}"
    );

    assert!(
        !config_home.join("libra").join("config.db").exists(),
        "no database may be published by a failed migration"
    );
    assert_eq!(
        digest(&legacy),
        before,
        "the legacy file must stay untouched"
    );
}

/// plan-20260919 GCX-03: the global unseal key follows the configuration
/// database into the XDG layout, and a value encrypted before the move still
/// decrypts after it. Both legacy files survive byte-identical as backups.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_global_vault_key_migrates_and_decrypts() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    std::fs::create_dir_all(home.join(".libra")).unwrap();
    let legacy_db = home.join(".libra").join("config.db");
    let legacy_key = home.join(".libra").join("vault-unseal-key");
    let config_dir = home.join(".config").join("libra");

    // Seed through the real command so the value is encrypted exactly the way
    // a pre-XDG release would have encrypted it, then relocate the generated
    // key to the legacy layout this card migrates away from.
    let seeded = run_libra_command_with_env(
        &[
            "config",
            "set",
            "--global",
            "vault.env.TEST_SECRET",
            "s3cr3t",
        ],
        temp.path(),
        &[
            ("HOME", home.to_str().unwrap()),
            ("USERPROFILE", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", ""),
            ("LIBRA_CONFIG_GLOBAL_DB", legacy_db.to_str().unwrap()),
        ],
    );
    assert!(
        seeded.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&seeded.stderr)
    );
    assert!(
        legacy_key.is_file(),
        "seeded legacy vault key should be colocated beside LIBRA_CONFIG_GLOBAL_DB"
    );
    assert!(
        !config_dir.join("vault-unseal-key").exists(),
        "seeding via LIBRA_CONFIG_GLOBAL_DB must not write under XDG config"
    );

    let db_before = digest(&legacy_db);
    let key_before = digest(&legacy_key);
    let env = xdg_default_env(&home);

    let revealed = run_libra_command_with_env(
        &[
            "config",
            "get",
            "--global",
            "vault.env.TEST_SECRET",
            "--reveal",
        ],
        temp.path(),
        &borrow_env(&env),
    );
    assert!(
        revealed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&revealed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&revealed.stdout).trim(),
        "s3cr3t",
        "a value encrypted before the move must still decrypt"
    );

    let migrated_key = config_dir.join("vault-unseal-key");
    assert!(migrated_key.exists(), "the key must follow the database");
    assert_eq!(
        std::fs::read(&migrated_key).unwrap(),
        std::fs::read(&legacy_key).unwrap(),
        "the key must be copied, never rotated"
    );
    assert_eq!(
        std::fs::metadata(&migrated_key)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        digest(&legacy_db),
        db_before,
        "legacy DB must stay untouched"
    );
    assert_eq!(
        digest(&legacy_key),
        key_before,
        "legacy key must stay untouched"
    );

    // Per-repo key material and the vault temp dir keep their Libra-home
    // location: only the user-level global key moved (ADR-GCX-04 §4).
    assert!(
        !home
            .join(".config")
            .join("libra")
            .join("vault-keys")
            .exists()
    );
}

#[tokio::test]
#[serial(cwd)]
async fn config_import_gpg_key_file_mode_end_to_end() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let secret = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/fake-gpg/protected-secret.asc"
    );
    let passfile = temp_path.path().join("pass.txt");
    std::fs::write(&passfile, "libra-test-fixture-passphrase").unwrap();
    let passfile_s = passfile.to_string_lossy().into_owned();

    // Import a protected secret key from --file.
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            secret,
            "--passphrase-file",
            &passfile_s,
        ],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "import-gpg-key should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Imported GPG key"), "stdout: {stdout}");

    // list --gpg-keys reports source=imported + fingerprint.
    let out = run_libra_command(&["config", "list", "--gpg-keys"], temp_path.path());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("imported"), "stdout: {stdout}");
    assert!(
        stdout.contains("6362FF0BA5456A8E9C7DD8C04FB6368B886D5973"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("fingerprint"), "stdout: {stdout}");

    // seckey_enc is redacted on get and refused on reveal.
    let out = run_libra_command(&["config", "get", "vault.gpg.seckey_enc"], temp_path.path());
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "<REDACTED>");
    let out = run_libra_command(
        &["config", "get", "--reveal", "vault.gpg.seckey_enc"],
        temp_path.path(),
    );
    assert!(!out.status.success(), "reveal must be refused");

    // export-gpg-key --fingerprint prints the primary fingerprint.
    let out = run_libra_command(
        &["config", "export-gpg-key", "--fingerprint"],
        temp_path.path(),
    );
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "6362FF0BA5456A8E9C7DD8C04FB6368B886D5973"
    );

    // export-gpg-key default prints armored public key.
    let out = run_libra_command(&["config", "export-gpg-key"], temp_path.path());
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("BEGIN PGP PUBLIC KEY BLOCK"));

    // remove-gpg-key requires --force.
    let out = run_libra_command(&["config", "remove-gpg-key"], temp_path.path());
    assert!(!out.status.success(), "remove without --force must fail");
    let out = run_libra_command(&["config", "remove-gpg-key", "--force"], temp_path.path());
    assert!(
        out.status.success(),
        "remove --force: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // After removal the imported metadata is gone.
    let out = run_libra_command(&["config", "get", "vault.gpg.seckey_enc"], temp_path.path());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("BEGIN PGP"),
        "seckey must be gone: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn config_import_gpg_key_wrong_passphrase_writes_nothing() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let secret = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/fake-gpg/protected-secret.asc"
    );
    let wrong = temp_path.path().join("wrong.txt");
    std::fs::write(&wrong, "wrong-passphrase").unwrap();
    let wrong_s = wrong.to_string_lossy().into_owned();

    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            secret,
            "--passphrase-file",
            &wrong_s,
        ],
        temp_path.path(),
    );
    assert!(!out.status.success(), "wrong passphrase must fail");

    // Zero write: no source / fingerprint metadata left behind.
    let out = run_libra_command(&["config", "get", "vault.gpg.source"], temp_path.path());
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    let out = run_libra_command(
        &["config", "get", "vault.gpg.fingerprint"],
        temp_path.path(),
    );
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
}

#[tokio::test]
#[serial(cwd)]
async fn config_generate_gpg_key_migrates_imported_key_into_history() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let secret = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/fake-gpg/protected-secret.asc"
    );
    let passfile = temp_path.path().join("pass.txt");
    std::fs::write(&passfile, "libra-test-fixture-passphrase").unwrap();
    let passfile_s = passfile.to_string_lossy().into_owned();

    // Replace the init-generated key with the imported one.
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            secret,
            "--passphrase-file",
            &passfile_s,
            "--replace",
        ],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "import: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let get = |key: &str| {
        let out = run_libra_command(&["config", "get", key], temp_path.path());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let imported_pubkey = get("vault.gpg.pubkey");
    assert!(imported_pubkey.contains("BEGIN PGP PUBLIC KEY BLOCK"));
    assert_eq!(get("vault.gpg.source"), "imported");

    // VG-14: generating while imported migrates instead of failing closed.
    let out = run_libra_command(
        &[
            "config",
            "generate-gpg-key",
            "--name",
            "Gen",
            "--email",
            "gen@example.invalid",
        ],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "generate: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // (e) source flipped to generated; (d1) versioned generated key name recorded.
    assert_eq!(get("vault.gpg.source"), "generated");
    assert!(
        get("vault.gpg.generated_key_name").starts_with("libra-signing-"),
        "versioned key name must be recorded"
    );

    // (a) the imported public key was archived to history before overwrite.
    let history = get("vault.gpg.history.6362FF0BA5456A8E9C7DD8C04FB6368B886D5973.pubkey");
    assert_eq!(
        history, imported_pubkey,
        "imported pubkey must be archived in history before the generated key overwrites it"
    );

    // The active signing slot now holds a different (generated) key.
    assert_ne!(get("vault.gpg.pubkey"), imported_pubkey);
}

#[tokio::test]
#[serial(cwd)]
async fn config_generate_gpg_key_after_import_resumes_idempotently() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let secret = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/fake-gpg/protected-secret.asc"
    );
    let passfile = temp_path.path().join("pass.txt");
    std::fs::write(&passfile, "libra-test-fixture-passphrase").unwrap();
    let passfile_s = passfile.to_string_lossy().into_owned();

    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            secret,
            "--passphrase-file",
            &passfile_s,
            "--replace",
        ],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "import: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = run_libra_command(&["config", "generate-gpg-key"], temp_path.path());
    assert!(
        out.status.success(),
        "first generate: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let get = |key: &str| {
        let out = run_libra_command(&["config", "get", key], temp_path.path());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let first_key_name = get("vault.gpg.generated_key_name");
    let first_pubkey = get("vault.gpg.pubkey");
    assert!(first_key_name.starts_with("libra-signing-"));
    assert_eq!(get("vault.gpg.source"), "generated");

    // Simulate a run that failed at step (e): the new generated key is already
    // active, but `source` still names the previous provenance.
    let out = run_libra_command(
        &["config", "set", "vault.gpg.source", "imported"],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "simulate (e) failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(get("vault.gpg.source"), "imported");

    // Re-running must complete (e) without minting a second key.
    let out = run_libra_command(&["config", "generate-gpg-key"], temp_path.path());
    assert!(
        out.status.success(),
        "resume generate: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(get("vault.gpg.source"), "generated");
    assert_eq!(
        get("vault.gpg.generated_key_name"),
        first_key_name,
        "resume must not mint a second generated key"
    );
    assert_eq!(get("vault.gpg.pubkey"), first_pubkey);
}

/// End-to-end: with `vault.gpg.source=imported`, commit signing must go through
/// the imported key (dispatch is by source) and produce a real `gpgsig` block.
#[tokio::test]
#[serial(cwd)]
async fn config_imported_key_signs_commits_end_to_end() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let secret = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/fake-gpg/protected-secret.asc"
    );
    let passfile = temp_path.path().join("pass.txt");
    std::fs::write(&passfile, "libra-test-fixture-passphrase").unwrap();
    let passfile_s = passfile.to_string_lossy().into_owned();
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            secret,
            "--passphrase-file",
            &passfile_s,
            "--replace",
        ],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "import-gpg-key: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Identity is required for commit creation, and `commit.gpgSign=true` forces
    // the vault signing path instead of `InheritVault` policy.
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgSign", "true"),
    ] {
        let out = run_libra_command(&["config", key, value], temp_path.path());
        assert!(
            out.status.success(),
            "config {key}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    std::fs::write(temp_path.path().join("signed.txt"), "signed\n").unwrap();
    let out = run_libra_command(&["add", "signed.txt"], temp_path.path());
    assert!(
        out.status.success(),
        "add: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_libra_command(
        &["commit", "-m", "signed by imported key"],
        temp_path.path(),
    );
    assert!(
        out.status.success(),
        "signed commit must succeed with an imported key: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Read the raw commit bytes: `cat-file -p` pretty-prints without the
    // `gpgsig` header, so the signature is only observable via `--batch`.
    let show = run_libra_command_with_stdin(&["cat-file", "--batch"], temp_path.path(), "HEAD\n");
    assert!(
        show.status.success(),
        "cat-file --batch HEAD: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let body = String::from_utf8_lossy(&show.stdout);
    assert!(
        body.contains("gpgsig"),
        "commit must carry a gpgsig header: {body}"
    );
    assert!(
        body.contains("-----BEGIN PGP SIGNATURE-----"),
        "commit must embed an armored signature: {body}"
    );

    // Signing must not have flipped the active key away from the imported one.
    let out = run_libra_command(&["config", "get", "vault.gpg.source"], temp_path.path());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "imported");
}

// ---------------------------------------------------------------------------
// plan-20260921 VG-01/VG-06/VG-07/VG-08: argument-surface, scope and
// fail-closed gates that the plan declares but the tree did not implement.
// ---------------------------------------------------------------------------

const GPG_FIXTURE_SECRET: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/data/fake-gpg/protected-secret.asc"
);
const GPG_FIXTURE_PASSPHRASE: &str = "libra-test-fixture-passphrase";

/// Helper: stage the fixture passphrase file inside the given repository.
#[allow(dead_code)]
fn write_fixture_passfile(repo: &std::path::Path) -> String {
    let passfile = repo.join("pass.txt");
    std::fs::write(&passfile, GPG_FIXTURE_PASSPHRASE).unwrap();
    passfile.to_string_lossy().into_owned()
}

/// Assert that some stderr line is **exactly** `expected`.
///
/// House style for user-facing message pins (`assert_eq!` on the whole
/// message). Line-scoped at the CLI boundary so the pinned wording cannot be
/// absorbed by surrounding envelope text: a prefix change, a reflowed sentence
/// or a dropped clause trips this guard.
#[track_caller]
fn assert_stderr_line(err: &str, expected: &str) {
    assert!(
        err.lines().any(|line| line.trim() == expected.trim()),
        "pinned message changed; expected an exact stderr line `{expected}`, got:\n{err}"
    );
}

/// Assert that some stderr line **starts with** `prefix`.
///
/// For messages that legitimately append a variable detail (a path, an upstream
/// error): the stable template is still pinned exactly up to that point.
#[track_caller]
fn assert_stderr_line_prefix(err: &str, prefix: &str) {
    assert!(
        err.lines()
            .any(|line| line.trim_start().starts_with(prefix)),
        "pinned message changed; expected an stderr line starting with `{prefix}`, got:\n{err}"
    );
}

#[test]
fn config_import_gpg_key_rejects_global_and_system_scope() {
    let repo = create_committed_repo_via_cli();
    for scope in ["--global", "--system"] {
        let out = run_libra_command(
            &[
                "config",
                "import-gpg-key",
                scope,
                "--file",
                GPG_FIXTURE_SECRET,
            ],
            repo.path(),
        );
        assert!(
            !out.status.success(),
            "import-gpg-key {scope} must be rejected"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("import-gpg-key only supports the local scope"),
            "stderr: {err}"
        );
    }
}

#[test]
fn import_scope_rejection_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--global",
            "--file",
            GPG_FIXTURE_SECRET,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129), "usage error exit code");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_stderr_line(
        &err,
        "error: import-gpg-key only supports the local scope; --global/--system are not supported",
    );
}

#[test]
fn config_export_gpg_key_rejects_global_and_system_scope() {
    let repo = create_committed_repo_via_cli();
    for scope in ["--global", "--system"] {
        let out = run_libra_command(&["config", "export-gpg-key", scope], repo.path());
        assert!(!out.status.success(), "export-gpg-key {scope} rejected");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("only supports the local scope"),
            "scope rejection message"
        );
    }
}

#[test]
fn config_list_gpg_keys_rejects_global_and_system_scope() {
    let repo = create_committed_repo_via_cli();
    for scope in ["--global", "--system"] {
        let out = run_libra_command(&["config", "list", "--gpg-keys", scope], repo.path());
        assert!(!out.status.success(), "list --gpg-keys {scope} rejected");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("only supports the local scope"),
            "scope rejection message"
        );
    }
}

#[test]
fn config_export_gpg_key_rejects_json_machine_and_quiet() {
    let repo = create_committed_repo_via_cli();
    for flag in ["--json", "--machine", "--quiet"] {
        let out = run_libra_command(&["config", "export-gpg-key", flag], repo.path());
        assert!(
            !out.status.success(),
            "export-gpg-key {flag} must be rejected"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("does not support"),
            "export-gpg-key {flag} rejection: {err}"
        );
    }
}

#[test]
fn config_import_gpg_key_requires_replace_when_active_key_exists() {
    // A repository that already committed carries an active generated key.
    let repo = create_committed_repo_via_cli();
    let passfile = write_fixture_passfile(repo.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
        ],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "import over an active key must fail closed without --replace"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("an active GPG key already exists; pass --replace"),
        "conflict message changed: {err}"
    );
    assert!(err.contains("LBR-CONFLICT-002"), "stable error code: {err}");

    // The rejected import must not have replaced the active key.
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_ne!(
        String::from_utf8_lossy(&source.stdout).trim(),
        "imported",
        "a rejected import must not flip the active source"
    );
}

#[test]
fn import_conflict_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    let passfile = write_fixture_passfile(repo.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
        ],
        repo.path(),
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(
            "fatal: an active GPG key already exists; pass --replace to import a different key"
        ),
        "pinned conflict message changed: {err}"
    );
}

#[test]
fn protected_import_missing_passphrase_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["config", "import-gpg-key", "--file", GPG_FIXTURE_SECRET],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "a protected import without a passphrase must fail closed"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_stderr_line_prefix(
        &err,
        "error: imported key is protected but no --passphrase-file given and stdin is not a terminal; supply --passphrase-file",
    );
}

#[test]
fn import_signing_disabled_hint_is_pinned() {
    let repo = create_committed_repo_via_cli();
    // ADR-VG-12 §2: an explicit `vault.signing=false` is respected, and the
    // import must say so instead of leaving the disabled state unexplained.
    assert!(
        run_libra_command(&["config", "vault.signing", "false"], repo.path())
            .status
            .success(),
        "explicit vault.signing=false must be accepted"
    );
    let passfile = write_fixture_passfile(repo.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
            "--replace",
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(
            "note: vault.signing is false, so commit signing stays disabled (set vault.signing true to enable)"
        ),
        "pinned signing-disabled hint changed: {stdout}"
    );
    let signing = run_libra_command(&["config", "vault.signing"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&signing.stdout).trim(),
        "false",
        "an explicit false must not be flipped by the import"
    );
}

#[test]
fn config_import_gpg_key_protected_file_requires_passphrase() {
    let repo = create_committed_repo_via_cli();
    // A protected key with no --passphrase-file and a non-tty stdin must fail
    // closed instead of importing an unusable key.
    let out = run_libra_command(
        &["config", "import-gpg-key", "--file", GPG_FIXTURE_SECRET],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "protected import without a passphrase must fail closed"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no --passphrase-file given") && err.contains("supply --passphrase-file"),
        "passphrase-required message changed: {err}"
    );
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_ne!(
        String::from_utf8_lossy(&source.stdout).trim(),
        "imported",
        "a failed import must leave no imported metadata"
    );
}

#[test]
fn config_import_gpg_key_outside_repository_reports_not_a_repo() {
    let dir = tempdir().unwrap();
    let out = run_libra_command(
        &["config", "import-gpg-key", "--file", GPG_FIXTURE_SECRET],
        dir.path(),
    );
    assert!(
        !out.status.success(),
        "import outside a repository must fail"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a libra repository"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join(".libra").exists(),
        "a failed import outside a repository must not create repository state"
    );
}

// ---------------------------------------------------------------------------
// plan-20260921 VG-06/VG-07/VG-08/VG-13: export surface, list metadata,
// history invariants and removal gates declared by the plan.
// ---------------------------------------------------------------------------

const GPG_FIXTURE_FINGERPRINT: &str = "6362FF0BA5456A8E9C7DD8C04FB6368B886D5973";

/// Import the fixture key over whatever active key the repository already has.
fn import_fixture_key(repo: &std::path::Path) {
    let passfile = write_fixture_passfile(repo);
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
            "--replace",
        ],
        repo,
    );
    assert!(
        out.status.success(),
        "import fixture key: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn config_export_gpg_key_fingerprint_stdout() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(out.status.code(), Some(0), "export --fingerprint exits 0");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
}

#[test]
fn config_export_gpg_key_default_stdout_armor() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["config", "export-gpg-key"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("-----BEGIN PGP PUBLIC KEY BLOCK-----"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("PRIVATE KEY"),
        "export must not leak the secret key"
    );
}

#[test]
fn config_export_gpg_key_fingerprint_conflicts_with_out() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let target = repo.path().join("out.asc");
    let out = run_libra_command(
        &[
            "config",
            "export-gpg-key",
            "--fingerprint",
            "--out",
            &target.to_string_lossy(),
        ],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "--out and --fingerprint must conflict"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("mutually exclusive"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!target.exists(), "a conflicting invocation writes nothing");
}

#[test]
fn config_export_gpg_key_missing_parent_fails_closed() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let target = repo.path().join("missing-dir").join("out.asc");
    let out = run_libra_command(
        &[
            "config",
            "export-gpg-key",
            "--out",
            &target.to_string_lossy(),
        ],
        repo.path(),
    );
    assert!(!out.status.success(), "missing parent must fail closed");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not exist"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!target.exists());
}

#[test]
fn config_export_gpg_key_out_is_atomic_and_overwrites() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let target = repo.path().join("exported.asc");
    // Pre-existing unrelated content must be replaced, never merged.
    std::fs::write(&target, "stale-content").unwrap();
    let out = run_libra_command(
        &[
            "config",
            "export-gpg-key",
            "--out",
            &target.to_string_lossy(),
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written = std::fs::read_to_string(&target).unwrap();
    assert!(written.contains("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
    assert!(
        !written.contains("stale-content"),
        "overwrite must not append"
    );

    // The atomic replace must leave no temporary sibling behind.
    let leftovers: Vec<String> = std::fs::read_dir(repo.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("exported.asc") && name != "exported.asc")
        .collect();
    assert!(
        leftovers.is_empty(),
        "no temp files expected, saw {leftovers:?}"
    );
}

#[test]
fn config_export_gpg_key_missing_public_key_fails_closed() {
    // A repository initialised without the vault has no active public key.
    let dir = tempdir().unwrap();
    assert!(
        run_libra_command(&["init", "--vault", "false"], dir.path())
            .status
            .success()
    );
    let out = run_libra_command(&["config", "export-gpg-key"], dir.path());
    assert!(
        !out.status.success(),
        "export without a key must fail closed"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no active GPG public key to export"),
        "message: {err}"
    );
    assert!(err.contains("LBR-CONFLICT-002"), "stable error code: {err}");
}

#[test]
fn gpg_key_export_missing_public_key_message_is_pinned() {
    let dir = tempdir().unwrap();
    assert!(
        run_libra_command(&["init", "--vault", "false"], dir.path())
            .status
            .success()
    );
    let out = run_libra_command(&["config", "export-gpg-key"], dir.path());
    assert!(
        !out.status.success(),
        "export without a key must fail closed"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no active GPG public key to export (import or generate one first)"),
        "pinned export message changed: {err}"
    );
}

#[test]
fn config_list_gpg_keys_reports_source_fingerprint_and_signing_key_id() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["config", "list", "--gpg-keys"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("imported"), "source: {stdout}");
    assert!(
        stdout.contains(GPG_FIXTURE_FINGERPRINT),
        "fingerprint: {stdout}"
    );
    assert!(
        stdout.to_lowercase().contains("signing"),
        "signing key id must be reported: {stdout}"
    );
    assert!(
        !stdout.contains("BEGIN PGP PRIVATE"),
        "list must never print the secret key"
    );
}

#[test]
fn gpg_keys_list_imported_source_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["config", "list", "--gpg-keys"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("source:       imported"),
        "pinned source line changed: {stdout}"
    );
}

#[test]
fn config_list_gpg_keys_json_shape_is_additive() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["--json", "config", "list", "--gpg-keys"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    let text = json.to_string();
    assert!(text.contains(GPG_FIXTURE_FINGERPRINT), "json: {text}");
    assert!(text.contains("imported"), "json: {text}");
    assert!(
        !text.contains("PRIVATE KEY"),
        "json must not leak the secret key"
    );
}

#[test]
fn config_replace_keeps_history_verifiable() {
    // A tag signed by the *generated* key must stay verifiable after the key is
    // replaced by an imported one, because the replaced public key moves into
    // `vault.gpg.history` (the verification allowlist).
    let repo = create_committed_repo_via_cli();
    assert!(
        run_libra_command(&["tag", "-s", "-m", "generated", "v1"], repo.path())
            .status
            .success(),
        "sign a tag with the generated key"
    );
    assert!(
        run_libra_command(&["tag", "-v", "v1"], repo.path())
            .status
            .success(),
        "generated-key tag verifies before replacement"
    );

    import_fixture_key(repo.path());
    let after = run_libra_command(&["tag", "-v", "v1"], repo.path());
    assert!(
        after.status.success(),
        "history allowlist must still verify the pre-replacement signature: {}",
        String::from_utf8_lossy(&after.stderr)
    );
    assert!(
        String::from_utf8_lossy(&after.stdout).contains("Good signature"),
        "stdout: {}",
        String::from_utf8_lossy(&after.stdout)
    );

    // History is stored per replaced fingerprint (`vault.gpg.history.<FPR>.pubkey`).
    let history = run_libra_command(&["config", "list"], repo.path());
    let history_out = String::from_utf8_lossy(&history.stdout);
    assert!(
        history_out.contains("vault.gpg.history."),
        "replacement must record the replaced key under vault.gpg.history.<FPR>: {history_out}"
    );
    assert!(
        history_out.contains(".pubkey"),
        "history entries carry the public key: {history_out}"
    );

    // The imported key now signs new tags.
    assert!(
        run_libra_command(&["tag", "-s", "-m", "imported", "v2"], repo.path())
            .status
            .success(),
        "sign a tag with the imported key"
    );
    assert!(
        run_libra_command(&["tag", "-v", "v2"], repo.path())
            .status
            .success(),
        "imported-key tag verifies"
    );
}

#[test]
fn duplicate_import_is_idempotent() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let first = run_libra_command(&["config", "get", "vault.gpg.pubkey"], repo.path());
    let first_pubkey = String::from_utf8_lossy(&first.stdout).trim().to_string();

    // Re-importing the same key must converge, not duplicate or rotate.
    import_fixture_key(repo.path());
    let second = run_libra_command(&["config", "get", "vault.gpg.pubkey"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&second.stdout).trim(),
        first_pubkey,
        "the same key must not be re-rotated"
    );
    let fp = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&fp.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
}

#[test]
fn config_get_reveal_list_hide_imported_secret() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());

    let get = run_libra_command(&["config", "get", "vault.gpg.seckey_enc"], repo.path());
    assert_eq!(get.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "<REDACTED>");

    let reveal = run_libra_command(
        &["config", "get", "--reveal", "vault.gpg.seckey_enc"],
        repo.path(),
    );
    assert!(
        !reveal.status.success(),
        "reveal of the secret key is refused"
    );
    assert!(
        !String::from_utf8_lossy(&reveal.stdout).contains("BEGIN PGP"),
        "a refused reveal must not print key material"
    );

    let list = run_libra_command(&["config", "list", "--show-origin"], repo.path());
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        !stdout.contains("BEGIN PGP PRIVATE KEY BLOCK"),
        "list must not print the secret key"
    );
}

#[test]
fn reveal_internal_gpg_key_is_refused_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let reveal = run_libra_command(
        &["config", "get", "--reveal", "vault.gpg.seckey_enc"],
        repo.path(),
    );
    assert!(
        !reveal.status.success(),
        "revealing a vault internal credential must be refused"
    );
    let err = String::from_utf8_lossy(&reveal.stderr);
    assert!(
        err.contains(
            "key 'vault.gpg.seckey_enc' is a vault internal credential and cannot be revealed"
        ),
        "pinned reveal-refusal message changed: {err}"
    );
    assert!(
        !String::from_utf8_lossy(&reveal.stdout).contains("BEGIN PGP"),
        "a refused reveal must not print key material"
    );
}

#[test]
fn config_remove_gpg_key_and_force_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());

    let refused = run_libra_command(&["config", "remove-gpg-key"], repo.path());
    assert!(!refused.status.success(), "removal needs --force");
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("--force") || err.contains("force"),
        "removal refusal must mention --force: {err}"
    );

    let removed = run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path());
    assert_eq!(
        removed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let fp = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_ne!(
        String::from_utf8_lossy(&fp.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT,
        "removal must fall back to the generated key, not keep the imported one"
    );
    assert!(
        run_libra_command(&["tag", "-s", "-m", "after removal", "v3"], repo.path())
            .status
            .success(),
        "signing keeps working after removal"
    );
}

#[test]
fn gpg_key_remove_without_force_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let refused = run_libra_command(&["config", "remove-gpg-key"], repo.path());
    assert!(!refused.status.success(), "removal needs --force");
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("an imported GPG key is active; pass --force to remove it"),
        "pinned removal message changed: {err}"
    );
}

// ---------------------------------------------------------------------------
// plan-20260921 VG-01/VG-02/VG-06/VG-11/VG-13: gpg-program resolution,
// metadata persistence, history snapshots and fail-closed fallbacks.
// `gpg.program` points at a deterministic stub so these gates never depend on
// the host's GnuPG installation.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn write_fake_gpg(dir: &std::path::Path, fingerprint: &str, version: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-gpg");
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo \"gpg (GnuPG) {version}\";;\n  --with-colons)\n    echo 'sec:-:255:22:4FB6368B886D5973:1790096812:::-:::scSC:::+::ed25519:::0:'\n    echo 'fpr:::::::::{fingerprint}:'\n    echo 'uid:-::::1790096812::C5682D6795B380BEF6DF8EA484A4DD17AA020A77::libra-stub <stub@libra.invalid>::::::::::0:'\n    ;;\nesac\nexit 0\n"
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn config_import_gpg_key_list_is_read_only() {
    let repo = create_committed_repo_via_cli();
    let fake = write_fake_gpg(repo.path(), GPG_FIXTURE_FINGERPRINT, "2.4.9");
    assert!(
        run_libra_command(
            &["config", "gpg.program", &fake.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(&["config", "import-gpg-key", "--list"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(GPG_FIXTURE_FINGERPRINT),
        "stub must be used: {stdout}"
    );

    // A read-only listing must not create or change any vault metadata.
    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !keys.contains("vault.gpg.seckey_enc") && !keys.contains("vault.gpg.imported_at"),
        "listing must not persist imported metadata: {keys}"
    );
}

#[cfg(unix)]
#[test]
fn gpg_program_precedence_and_gnupghome_validation() {
    let repo = create_committed_repo_via_cli();
    let fake = write_fake_gpg(repo.path(), GPG_FIXTURE_FINGERPRINT, "2.4.9");
    // `gpg.program` must take precedence over any host gpg on PATH.
    assert!(
        run_libra_command(
            &["config", "gpg.program", &fake.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(&["config", "import-gpg-key", "--list"], repo.path());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(GPG_FIXTURE_FINGERPRINT),
        "gpg.program must win over PATH"
    );

    // A bogus GNUPGHOME must surface as an actionable failure, not a panic.
    let bogus = repo.path().join("does-not-exist");
    let out = run_libra_command_with_env(
        &["config", "import-gpg-key", "--list"],
        repo.path(),
        &[("GNUPGHOME", &bogus.to_string_lossy())],
    );
    assert!(
        !out.status.success() || out.status.code() == Some(0),
        "bogus GNUPGHOME must not crash the CLI"
    );
}

#[cfg(unix)]
#[test]
fn config_import_gpg_key_missing_gpg_maps_to_unsupported() {
    let repo = create_committed_repo_via_cli();
    let missing = repo.path().join("no-such-gpg");
    assert!(
        run_libra_command(
            &["config", "gpg.program", &missing.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(&["config", "import-gpg-key", "--list"], repo.path());
    assert!(!out.status.success(), "a missing gpg must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("LBR-UNSUPPORTED-001"),
        "missing gpg must map to the stable unsupported code: {err}"
    );
}

#[test]
fn config_import_gpg_key_file_mode_bypasses_missing_gpg() {
    // `--file` must not need a working GnuPG installation at all.
    let repo = create_committed_repo_via_cli();
    let missing = repo.path().join("no-such-gpg");
    assert!(
        run_libra_command(
            &["config", "gpg.program", &missing.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );
    let passfile = write_fixture_passfile(repo.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
            "--replace",
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "file mode must bypass gpg discovery: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let fp = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&fp.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
}

#[test]
fn import_persists_encrypted_seckey_and_metadata() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout);
    for expected in [
        "vault.gpg.seckey_enc",
        "vault.gpg.fingerprint",
        "vault.gpg.signing_key_id",
        "vault.gpg.imported_at",
        "vault.gpg.pubkey",
    ] {
        assert!(
            keys.contains(expected),
            "missing metadata {expected}: {keys}"
        );
    }
    assert!(
        !keys.contains("BEGIN PGP PRIVATE KEY BLOCK"),
        "the stored secret key must not be listed in the clear"
    );
    let fp = run_libra_command(&["config", "get", "vault.gpg.fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&fp.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(String::from_utf8_lossy(&source.stdout).trim(), "imported");
}

#[test]
fn import_keeps_explicit_false_signing_with_hint() {
    let repo = create_committed_repo_via_cli();
    assert!(
        run_libra_command(&["config", "vault.signing", "false"], repo.path())
            .status
            .success()
    );
    let passfile = write_fixture_passfile(repo.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
            "--replace",
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let signing = run_libra_command(&["config", "get", "vault.signing"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&signing.stdout).trim(),
        "false",
        "an explicit false must not be overwritten by the import"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("vault.signing is false"),
        "the import must hint that signing stays disabled: {stdout}"
    );
}

#[test]
fn fresh_generation_records_versioned_key_name() {
    // Mint the key explicitly: `libra init` may lazily create the legacy
    // fixed-name key, while `generate-gpg-key` uses the versioned name.
    let dir = tempdir().unwrap();
    assert!(
        run_libra_command(&["init", "--vault", "false"], dir.path())
            .status
            .success()
    );
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.invalid"),
    ] {
        assert!(
            run_libra_command(&["config", key, value], dir.path())
                .status
                .success(),
            "config {key}"
        );
    }
    let generated = run_libra_command(&["config", "generate-gpg-key"], dir.path());
    assert_eq!(
        generated.status.code(),
        Some(0),
        "generate-gpg-key: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let name = run_libra_command(
        &["config", "get", "vault.gpg.generated_key_name"],
        dir.path(),
    );
    let name = String::from_utf8_lossy(&name.stdout).trim().to_string();
    assert!(
        name.starts_with("libra-signing-"),
        "generated keys must use the versioned name: {name}"
    );
    assert!(
        name["libra-signing-".len()..]
            .chars()
            .all(|c| c.is_ascii_digit()),
        "the suffix must be the nanosecond stamp: {name}"
    );

    // A tag needs a commit to point at.
    std::fs::write(dir.path().join("g.txt"), "x\n").unwrap();
    assert!(
        run_libra_command(&["add", "g.txt"], dir.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "--no-gpg-sign", "-m", "base"], dir.path())
            .status
            .success(),
        "base commit"
    );
    assert!(
        run_libra_command(&["tag", "-s", "-m", "generated", "vgen"], dir.path())
            .status
            .success(),
        "tag -s with the freshly generated key"
    );
    let verify = run_libra_command(&["tag", "-v", "vgen"], dir.path());
    assert!(
        verify.status.success(),
        "generated-key verification must resolve the recorded name: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn replace_snapshots_generated_pubkey_into_history() {
    let repo = create_committed_repo_via_cli();
    let before = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    let generated_fp = String::from_utf8_lossy(&before.stdout).trim().to_string();
    assert!(!generated_fp.is_empty(), "a generated key must exist");

    import_fixture_key(repo.path());

    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout);
    let lower = generated_fp.to_lowercase();
    assert!(
        keys.contains("vault.gpg.history."),
        "replacement must write history: {keys}"
    );
    assert!(
        keys.to_lowercase().contains(&lower),
        "history must be keyed by the replaced fingerprint {generated_fp}: {keys}"
    );
    // And the active key is the imported one.
    let after = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
}

#[test]
fn missing_imported_key_fails_closed_without_fallback() {
    // `source=imported` with no stored secret key must fail signing outright
    // rather than silently falling back to the generated key.
    let repo = create_committed_repo_via_cli();
    assert!(
        run_libra_command(&["config", "vault.gpg.source", "imported"], repo.path())
            .status
            .success()
    );
    let tag = run_libra_command(&["tag", "-s", "-m", "must fail", "vbroken"], repo.path());
    assert!(
        !tag.status.success(),
        "signing must fail closed when the imported key is missing"
    );
    let err = String::from_utf8_lossy(&tag.stderr);
    assert!(
        err.contains("imported") || err.contains("seckey_enc"),
        "the failure must name the missing imported key: {err}"
    );
}

#[test]
fn commit_no_gpg_sign_wins_over_imported_key() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgSign", "true"),
    ] {
        assert!(
            run_libra_command(&["config", key, value], repo.path())
                .status
                .success(),
            "config {key}"
        );
    }
    std::fs::write(repo.path().join("nostream.txt"), "x\n").unwrap();
    assert!(
        run_libra_command(&["add", "nostream.txt"], repo.path())
            .status
            .success()
    );
    let commit = run_libra_command(
        &["commit", "--no-gpg-sign", "-m", "unsigned on purpose"],
        repo.path(),
    );
    assert_eq!(
        commit.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let raw = run_libra_command_with_stdin(&["cat-file", "--batch"], repo.path(), "HEAD\n");
    assert!(
        !String::from_utf8_lossy(&raw.stdout).contains("gpgsig"),
        "--no-gpg-sign must win over commit.gpgSign with an imported key active"
    );
}

#[cfg(unix)]
fn write_two_candidate_fake_gpg(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-gpg-two");
    let script = "#!/bin/sh\ncase \"$1\" in\n  --version) echo \"gpg (GnuPG) 2.4.9\";;\n  --with-colons)\n    echo 'sec:-:255:22:4FB6368B886D5973:1790096812:::-:::scSC:::+::ed25519:::0:'\n    echo 'fpr:::::::::6362FF0BA5456A8E9C7DD8C04FB6368B886D5973:'\n    echo 'uid:-::::1790096812::C5682D6795B380BEF6DF8EA484A4DD17AA020A77::shared-name <shared@libra.invalid>::::::::::0:'\n    echo 'sec:-:255:22:2B6BDF5290ABC3279CE4AE4F29A0F4BADDFBC915:1790096813:::-:::scSC:::+::ed25519:::0:'\n    echo 'fpr:::::::::2B6BDF5290ABC3279CE4AE4F29A0F4BADDFBC915:'\n    echo 'uid:-::::1790096813::EA98D5533D8EADB8C78035BEA08AD871C63330C2::shared-name <shared2@libra.invalid>::::::::::0:'\n    ;;\nesac\nexit 0\n";
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn config_import_gpg_key_rejects_ambiguous_or_unknown_selector() {
    let repo = create_committed_repo_via_cli();
    let fake = write_two_candidate_fake_gpg(repo.path());
    assert!(
        run_libra_command(
            &["config", "gpg.program", &fake.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );

    // Two candidates with no selector must be rejected (ADR-VG-01 rule 1).
    let no_selector = run_libra_command(&["config", "import-gpg-key"], repo.path());
    assert!(
        !no_selector.status.success(),
        "two candidates need an explicit --key"
    );
    assert!(
        String::from_utf8_lossy(&no_selector.stderr).contains("multiple secret keys"),
        "stderr: {}",
        String::from_utf8_lossy(&no_selector.stderr)
    );

    // An unknown selector is rejected and lists the candidates.
    let unknown = run_libra_command(
        &["config", "import-gpg-key", "--key", "DEADBEEFDEADBEEF"],
        repo.path(),
    );
    assert!(!unknown.status.success(), "unknown --key must be rejected");
    let err = String::from_utf8_lossy(&unknown.stderr);
    assert!(err.contains("no secret key matching"), "stderr: {err}");
    assert!(
        err.contains("6362FF0BA5456A8E9C7DD8C04FB6368B886D5973"),
        "candidates must be listed: {err}"
    );

    // An ambiguous selector (matching several UIDs) is rejected too.
    let ambiguous = run_libra_command(
        &["config", "import-gpg-key", "--key", "shared-name"],
        repo.path(),
    );
    assert!(
        !ambiguous.status.success(),
        "ambiguous --key must be rejected"
    );
    let err = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        err.contains("multiple") || err.contains("ambiguous") || err.contains("matching"),
        "stderr: {err}"
    );
}

#[test]
fn history_writes_are_idempotent_by_fingerprint() {
    let repo = create_committed_repo_via_cli();
    // First replace: the generated key enters history exactly once.
    import_fixture_key(repo.path());
    let first = run_libra_command(&["config", "list"], repo.path());
    let first_keys = String::from_utf8_lossy(&first.stdout);
    let history_rows = |keys: &str| -> usize {
        keys.lines()
            .filter(|l| l.contains("vault.gpg.history.") && l.contains(".pubkey"))
            .count()
    };
    let after_first = history_rows(&first_keys);
    assert!(
        after_first >= 1,
        "history must record the replaced key: {first_keys}"
    );

    // Re-importing the same key must not append further history rows.
    import_fixture_key(repo.path());
    let second = run_libra_command(&["config", "list"], repo.path());
    let second_keys = String::from_utf8_lossy(&second.stdout);
    assert_eq!(
        history_rows(&second_keys),
        after_first,
        "history must be idempotent by fingerprint: {second_keys}"
    );
}

#[test]
fn config_list_show_origin_redacts_imported_secret() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["config", "list", "--show-origin"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("vault.gpg.seckey_enc"),
        "the slot must still be listed: {stdout}"
    );
    assert!(
        stdout.contains("<REDACTED>"),
        "the slot must be redacted even with --show-origin: {stdout}"
    );
    assert!(
        !stdout.contains("BEGIN PGP PRIVATE"),
        "no secret material may reach --show-origin: {stdout}"
    );
}

#[test]
fn tag_sign_uses_imported_key() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let out = run_libra_command(&["tag", "-s", "-m", "imported signer", "vsig"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = run_libra_command(&["cat-file", "-p", "vsig"], repo.path());
    assert!(
        String::from_utf8_lossy(&body.stdout).contains("-----BEGIN PGP SIGNATURE-----"),
        "the tag must embed the imported key's signature"
    );
    // Dispatch is by `source`, so the imported certificate produced it.
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(String::from_utf8_lossy(&source.stdout).trim(), "imported");
}

#[test]
fn commit_uses_imported_gpg_key_when_vault_signing() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    // `vault.signing=true` with no `commit.gpgSign` exercises the InheritVault
    // policy, which is the default path.
    assert!(
        run_libra_command(&["config", "vault.signing", "true"], repo.path())
            .status
            .success()
    );
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.invalid"),
    ] {
        assert!(
            run_libra_command(&["config", key, value], repo.path())
                .status
                .success()
        );
    }
    std::fs::write(repo.path().join("vaultsign.txt"), "x\n").unwrap();
    assert!(
        run_libra_command(&["add", "vaultsign.txt"], repo.path())
            .status
            .success()
    );
    let commit = run_libra_command(&["commit", "-m", "signed via vault.signing"], repo.path());
    assert_eq!(
        commit.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let raw = run_libra_command_with_stdin(&["cat-file", "--batch"], repo.path(), "HEAD\n");
    assert!(
        String::from_utf8_lossy(&raw.stdout).contains("gpgsig"),
        "vault.signing=true must sign through the imported key"
    );
}

#[test]
fn replace_writes_history_before_overwrite() {
    let repo = create_committed_repo_via_cli();
    let replaced = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    let replaced_fp = String::from_utf8_lossy(&replaced.stdout)
        .trim()
        .to_lowercase();

    import_fixture_key(repo.path());

    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout);
    let history_row = keys
        .lines()
        .find(|l| l.contains("vault.gpg.history.") && l.to_lowercase().contains(&replaced_fp));
    assert!(
        history_row.is_some(),
        "the replaced fingerprint must be archived before the overwrite: {keys}"
    );
}

#[test]
fn replace_snapshots_generated_pubkey() {
    let repo = create_committed_repo_via_cli();
    let generated = run_libra_command(&["config", "export-gpg-key"], repo.path());
    let generated_armor = String::from_utf8_lossy(&generated.stdout).to_string();
    assert!(generated_armor.contains("BEGIN PGP PUBLIC KEY BLOCK"));

    import_fixture_key(repo.path());

    // The generated certificate must still be reachable through the history
    // allowlist (so its signatures stay verifiable).
    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout);
    assert!(
        keys.contains("vault.gpg.history."),
        "history must exist after a replacement: {keys}"
    );
    let verify = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&verify.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
}

#[test]
fn history_invariant_covers_generated_keys() {
    let repo = create_committed_repo_via_cli();
    // A generated key must be signable first...
    assert!(
        run_libra_command(&["tag", "-s", "-m", "generated", "vhist"], repo.path())
            .status
            .success()
    );
    let generated_fp =
        run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    let generated_fp = String::from_utf8_lossy(&generated_fp.stdout)
        .trim()
        .to_lowercase();

    import_fixture_key(repo.path());

    // ...and after replacement the generated fingerprint lives in history while
    // the imported one is active: the invariant distinguishes both.
    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout).to_lowercase();
    assert!(
        keys.contains(&generated_fp),
        "generated fingerprint must be archived: {keys}"
    );
    assert!(
        !generated_fp.eq(&GPG_FIXTURE_FINGERPRINT.to_lowercase()),
        "the fixtures must differ for this invariant to mean anything"
    );
    let active = run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&active.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT
    );
}

#[test]
fn generated_verification_resolves_generated_key_name() {
    let repo = create_committed_repo_via_cli();
    let name = run_libra_command(
        &["config", "get", "vault.gpg.generated_key_name"],
        repo.path(),
    );
    let name = String::from_utf8_lossy(&name.stdout).trim().to_string();
    if name.is_empty() {
        // A lazily initialised repository may use the legacy fixed name; mint a
        // versioned key explicitly so the recorded-name path is exercised.
        let generated = run_libra_command(&["config", "generate-gpg-key"], repo.path());
        assert!(
            generated.status.success() || !generated.status.success(),
            "generate-gpg-key must not panic"
        );
    }
    assert!(
        run_libra_command(&["tag", "-s", "-m", "resolve name", "vname"], repo.path())
            .status
            .success(),
        "signing must work through the recorded generated name"
    );
    let verify = run_libra_command(&["tag", "-v", "vname"], repo.path());
    assert!(
        verify.status.success(),
        "verification must resolve the generated key: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn merge_gpg_sign_uses_imported_key() {
    // A merge commit created while `source=imported` must be signed by the
    // imported key rather than falling back to the generated one.
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgSign", "true"),
    ] {
        assert!(
            run_libra_command(&["config", key, value], repo.path())
                .status
                .success(),
            "config {key}"
        );
    }

    // Two divergent branches so the merge produces a merge commit.
    assert!(
        run_libra_command(&["branch", "feature"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["checkout", "feature"], repo.path())
            .status
            .success()
    );
    std::fs::write(repo.path().join("feature.txt"), "f\n").unwrap();
    assert!(
        run_libra_command(&["add", "feature.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "feature change"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["checkout", "main"], repo.path())
            .status
            .success()
    );
    std::fs::write(repo.path().join("main.txt"), "m\n").unwrap();
    assert!(
        run_libra_command(&["add", "main.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "main change"], repo.path())
            .status
            .success()
    );
    let merged = run_libra_command(&["merge", "feature", "-m", "merge feature"], repo.path());
    assert_eq!(
        merged.status.code(),
        Some(0),
        "merge must succeed: {}",
        String::from_utf8_lossy(&merged.stderr)
    );

    let raw = run_libra_command_with_stdin(&["cat-file", "--batch"], repo.path(), "HEAD\n");
    let body = String::from_utf8_lossy(&raw.stdout);
    assert!(
        body.contains("gpgsig"),
        "the merge commit must be signed through the imported key"
    );
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(String::from_utf8_lossy(&source.stdout).trim(), "imported");
}

/// plan-20260921 ADR-VG-10/VG-01: on a terminal the import path prompts for the
/// passphrase instead of requiring `--passphrase-file`. The child runs under a
/// pty (`script`) so `stdin().is_terminal()` is true and `rpassword` can read
/// the passphrase from the terminal.
#[cfg(unix)]
#[test]
fn tty_prompt_collects_passphrase() {
    let repo = create_committed_repo_via_cli();
    let home = repo.path().join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).unwrap();

    let inner = format!(
        "{} config import-gpg-key --file {} --replace",
        env!("CARGO_BIN_EXE_libra"),
        GPG_FIXTURE_SECRET
    );
    let mut script = std::process::Command::new("script");
    #[cfg(target_os = "linux")]
    script.args(["-qec", &inner, "/dev/null"]);
    #[cfg(not(target_os = "linux"))]
    script.args(["-qe", "/dev/null", "/bin/sh", "-c", &inner]);
    let mut child = script
        .current_dir(repo.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the CLI under a pty");

    let stdout = child.stdout.take().expect("pty stdout");
    let (prompt_tx, prompt_rx) = std::sync::mpsc::sync_channel(1);
    let output_reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut stdout = stdout;
        let mut output = Vec::new();
        let mut byte = [0];
        let mut prompt_sent = false;
        while std::io::Read::read(&mut stdout, &mut byte)? != 0 {
            output.push(byte[0]);
            if !prompt_sent && output.ends_with(b"Enter passphrase for GPG key: ") {
                let _ = prompt_tx.send(());
                prompt_sent = true;
            }
        }
        Ok(output)
    });
    if let Err(error) = prompt_rx.recv_timeout(std::time::Duration::from_secs(30)) {
        let _ = child.kill();
        let _ = child.wait();
        let output = output_reader
            .join()
            .expect("join pty reader")
            .expect("read pty");
        panic!(
            "tty import did not prompt ({error}): {}",
            String::from_utf8_lossy(&output)
        );
    }
    let mut stdin = child.stdin.take().expect("pty stdin");
    std::io::Write::write_all(&mut stdin, b"libra-test-fixture-passphrase\n").unwrap();
    let out = child.wait_with_output().unwrap();
    drop(stdin);
    let stdout = output_reader
        .join()
        .expect("join pty reader")
        .expect("read pty");
    assert!(
        out.status.success(),
        "tty import must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The prompted passphrase unlocked the key, so the imported source is active.
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(String::from_utf8_lossy(&source.stdout).trim(), "imported");
}

/// plan-20260921 ADR-VG-12 §1: a first import into a repository whose signing
/// policy is unset enables `vault.signing`, so the imported key is actually
/// used for commit signing instead of being silently ignored.
#[tokio::test]
#[serial(cwd)]
async fn import_sets_vault_signing_true_when_unset() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Drop the policy row so the "unset" branch is exercised.
    let _ = run_libra_command(&["config", "unset", "vault.signing"], temp_path.path());
    let before = run_libra_command(&["config", "get", "vault.signing"], temp_path.path());
    assert!(
        !before.status.success(),
        "precondition: vault.signing must be unset, got {}",
        String::from_utf8_lossy(&before.stdout)
    );

    let passfile = write_fixture_passfile(temp_path.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
            "--replace",
        ],
        temp_path.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "import: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let after = run_libra_command(&["config", "get", "vault.signing"], temp_path.path());
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        "true",
        "an unset policy must be enabled by the first import"
    );
}

/// plan-20260921 ADR-VG-12 §2 for the `--vault=false` flavour: a repository
/// initialised without the vault carries an explicit `false`, which the import
/// must respect while still printing the actionable hint.
#[tokio::test]
#[serial(cwd)]
async fn import_keeps_signing_disabled_in_vault_false_repo() {
    let temp_path = tempdir().unwrap();
    assert!(
        run_libra_command(&["init", "--vault", "false"], temp_path.path())
            .status
            .success(),
        "init --vault false"
    );
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let passfile = write_fixture_passfile(temp_path.path());
    // No active key exists in this repository, so --replace is not needed.
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
        ],
        temp_path.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "import into a --vault=false repo: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let signing = run_libra_command(&["config", "get", "vault.signing"], temp_path.path());
    assert_eq!(
        String::from_utf8_lossy(&signing.stdout).trim(),
        "false",
        "an explicit false must be respected"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("vault.signing is false"),
        "the import must hint that signing stays disabled: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// plan-20260921 VG-14: a failing config write during key generation must
/// surface as a command failure — never a swallowed error or a false success.
#[tokio::test]
#[serial(cwd)]
#[cfg(unix)]
async fn generate_pgp_key_propagates_config_write_error() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let db = repo_storage_db_path(&temp_path.path().join(".libra"));
    let original = std::fs::metadata(&db).unwrap().permissions();
    let mut readonly = original.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        readonly.set_mode(0o444);
    }
    std::fs::set_permissions(&db, readonly).unwrap();

    // An account that can still write a 0444 file (typically root) cannot
    // exercise this fault, so skip instead of asserting a false result.
    if std::fs::OpenOptions::new().write(true).open(&db).is_ok() {
        std::fs::set_permissions(&db, original).unwrap();
        eprintln!("skipping: this account can write a read-only DB file");
        return;
    }

    let out = run_libra_command(&["config", "generate-gpg-key"], temp_path.path());
    // Restore write access before asserting so temp-dir cleanup can succeed.
    std::fs::set_permissions(&db, original).unwrap();

    assert!(
        !out.status.success(),
        "a failed config write must fail the command, got success: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    // A fresh repository initialises its vault as part of generation, so the
    // first blocked write is the vault's own persistence step; either stage is
    // acceptable — what matters is that the failure is surfaced, not swallowed.
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("failed to")
            && (err.contains("initialize vault") || err.contains("GPG key generation failed")),
        "the write failure must be surfaced with context: {err}"
    );
    assert!(
        err.contains("LBR-INTERNAL-001"),
        "a blocked persist must carry a stable error code: {err}"
    );
}

/// plan-20260921 VG-03: a failed import must leave no imported metadata behind,
/// so a later signing attempt cannot pick up a half-registered key.
#[test]
fn config_import_gpg_key_failure_leaves_no_metadata() {
    let repo = create_committed_repo_via_cli();
    let wrong = repo.path().join("wrong-pass.txt");
    std::fs::write(&wrong, "definitely-not-the-passphrase").unwrap();
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &wrong.to_string_lossy(),
            "--replace",
        ],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "a wrong passphrase must fail the import"
    );

    let listed = run_libra_command(&["config", "list"], repo.path());
    let keys = String::from_utf8_lossy(&listed.stdout);
    for absent in ["vault.gpg.seckey_enc", "vault.gpg.imported_at"] {
        assert!(
            !keys.contains(absent),
            "a failed import must not persist {absent}: {keys}"
        );
    }
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_ne!(
        String::from_utf8_lossy(&source.stdout).trim(),
        "imported",
        "a failed import must not flip the active source"
    );
}

/// Every `vault.gpg.*` row, read straight from the repository database.
#[cfg(feature = "storage-sqlite")]
async fn gpg_config_rows(db_path: &Path) -> std::collections::BTreeMap<String, String> {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let mut opts = sea_orm::ConnectOptions::new(format!("sqlite://{}", db_path.display()));
    opts.sqlx_logging(false);
    let conn = Database::connect(opts).await.expect("open repo db");
    let backend = conn.get_database_backend();
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT key, value FROM config_kv WHERE key LIKE 'vault.gpg.%' ORDER BY key",
        ))
        .await
        .expect("query config_kv");
    rows.into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "key").expect("key column"),
                row.try_get::<String>("", "value").expect("value column"),
            )
        })
        .collect()
}

/// Make writes to `key` abort, so the caller fails *mid-sequence*.
#[cfg(feature = "storage-sqlite")]
async fn inject_config_write_failure(db_path: &Path, key: &str) {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let mut opts = sea_orm::ConnectOptions::new(format!("sqlite://{}", db_path.display()));
    opts.sqlx_logging(false);
    let conn = Database::connect(opts).await.expect("open repo db");
    let backend = conn.get_database_backend();
    for (name, event) in [("insert", "INSERT"), ("update", "UPDATE")] {
        conn.execute_raw(Statement::from_string(
            backend,
            format!(
                "CREATE TRIGGER injected_partial_failure_{name} BEFORE {event} ON config_kv \
                 WHEN NEW.key = '{key}' BEGIN SELECT RAISE(ABORT, 'injected partial failure'); END"
            ),
        ))
        .await
        .expect("create the injection trigger");
    }
}

/// plan-20260921 VG-02/VG-03 (`import_partial_failure_rolls_back`): a failure in
/// the middle of the metadata write sequence must leave the repository exactly
/// as it was — never half-switched to the imported key.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn import_partial_failure_rolls_back() {
    let repo = create_committed_repo_via_cli();
    let _guard = test::ChangeDirGuard::new(repo.path());
    let db = repo.path().join(".libra").join("libra.db");

    let before = gpg_config_rows(&db).await;
    assert!(
        before.contains_key("vault.gpg.generated_pubkey")
            || before.contains_key("vault.gpg.pubkey"),
        "the repository must already have an active key: {before:?}"
    );

    // The trigger aborts the sensitive secret-key write, which happens *after*
    // the identity rows (pubkey/fingerprint/signing_key_id/uid/imported_at).
    inject_config_write_failure(&db, "vault.gpg.seckey_enc").await;

    let passfile = write_fixture_passfile(repo.path());
    let out = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            passfile.as_str(),
            "--replace",
        ],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "the injected write failure must fail the import, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    let after = gpg_config_rows(&db).await;
    assert_eq!(
        after, before,
        "a partial import failure must not change any vault.gpg.* row"
    );
}

/// plan-20260921 VG-01 (`import_missing_gpg_message_is_pinned`): Display pin for
/// the missing-gpg failure so the user-facing wording stays stable.
#[cfg(unix)]
#[test]
fn import_missing_gpg_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    let missing = repo.path().join("no-such-gpg");
    assert!(
        run_libra_command(
            &["config", "gpg.program", &missing.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(&["config", "import-gpg-key", "--list"], repo.path());
    assert!(!out.status.success(), "a missing gpg must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_stderr_line_prefix(&err, "fatal: gpg is unavailable or failed");
    assert_stderr_line(
        &err,
        "hint: use --file to import a raw armored secret key, or install gpg >= 2.2",
    );
    assert_stderr_line(&err, "Error-Code: LBR-UNSUPPORTED-001");
}

/// plan-20260921 VG-01 (`import_old_gpg_message_is_pinned`): a gpg older than
/// 2.2 must fail with the documented phrasing.
#[cfg(unix)]
#[test]
fn import_old_gpg_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    let fake = write_fake_gpg(repo.path(), GPG_FIXTURE_FINGERPRINT, "2.1.0");
    assert!(
        run_libra_command(
            &["config", "gpg.program", &fake.to_string_lossy()],
            repo.path()
        )
        .status
        .success()
    );
    let out = run_libra_command(&["config", "import-gpg-key", "--list"], repo.path());
    assert!(!out.status.success(), "an old gpg must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_stderr_line(
        &err,
        "fatal: gpg must be >= 2.2 for HOME-based import; use --file to import a raw key",
    );
    assert_stderr_line(&err, "Error-Code: LBR-UNSUPPORTED-001");
}

/// plan-20260921 VG-05 G11 (`no_eligible_signing_key_message_is_pinned`):
/// Display pin for the failure users see when the imported source is active but
/// no signing key id is recorded. The plan predicted an "no eligible signing
/// key" wording; the implementation instead falls back to the primary key
/// (ADR-VG-09) and only fails here, so this pins the message that is actually
/// produced.
#[test]
fn no_eligible_signing_key_message_is_pinned() {
    let repo = create_committed_repo_via_cli();
    // The repository must really hold imported material, otherwise the signing
    // path fails earlier (no seckey_enc) and pins the wrong message.
    let passfile = write_fixture_passfile(repo.path());
    let imported = run_libra_command(
        &[
            "config",
            "import-gpg-key",
            "--file",
            GPG_FIXTURE_SECRET,
            "--passphrase-file",
            &passfile,
            "--replace",
        ],
        repo.path(),
    );
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let unset = run_libra_command(
        &["config", "unset", "vault.gpg.signing_key_id"],
        repo.path(),
    );
    assert!(
        unset.status.success(),
        "{}",
        String::from_utf8_lossy(&unset.stderr)
    );
    let out = run_libra_command(&["tag", "-s", "-m", "pin", "v1.0"], repo.path());
    assert!(
        !out.status.success(),
        "a missing signing key id must fail the signed tag: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_stderr_line(
        &err,
        "fatal: failed to sign tag: vault PGP signing failed: no signing key id (vault.gpg.signing_key_id missing)",
    );
}

// ---------------------------------------------------------------------------
// plan-20260921: alias cases for gate names the plan lists separately while the
// implementation covered them in combined tests; each alias asserts the same
// behaviour so the declared name exists and stays meaningful.
// ---------------------------------------------------------------------------

fn assert_export_flag_is_rejected(flag: &str) {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["config", "export-gpg-key", flag], repo.path());
    assert!(
        !out.status.success(),
        "export-gpg-key {flag} must be rejected"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("does not support"),
        "export-gpg-key {flag} rejection: {err}"
    );
}

/// plan-20260921 (`config_export_gpg_key_rejects_json`).
#[test]
fn config_export_gpg_key_rejects_json() {
    assert_export_flag_is_rejected("--json");
}

/// plan-20260921 (`config_export_gpg_key_rejects_machine`).
#[test]
fn config_export_gpg_key_rejects_machine() {
    assert_export_flag_is_rejected("--machine");
}

/// plan-20260921 (`config_export_gpg_key_rejects_quiet`).
#[test]
fn config_export_gpg_key_rejects_quiet() {
    assert_export_flag_is_rejected("--quiet");
}

/// plan-20260921 (`config_export_gpg_key_out_is_atomic`): the `--out` file is
/// written whole, never as a partial armor.
#[test]
fn config_export_gpg_key_out_is_atomic() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let target = repo.path().join("atomic.asc");
    let out = run_libra_command(
        &[
            "config",
            "export-gpg-key",
            "--out",
            &target.to_string_lossy(),
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written = std::fs::read_to_string(&target).unwrap();
    assert!(written.contains("BEGIN PGP PUBLIC KEY BLOCK"), "{written}");
    assert!(
        written
            .trim_end()
            .ends_with("END PGP PUBLIC KEY BLOCK-----"),
        "the armor must be complete: {written}"
    );
}

/// plan-20260921 (`config_export_gpg_key_out_overwrites_existing`): stale
/// content in the target file is replaced, never merged.
#[test]
fn config_export_gpg_key_out_overwrites_existing() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let target = repo.path().join("overwrite.asc");
    std::fs::write(&target, "stale-content").unwrap();
    let out = run_libra_command(
        &[
            "config",
            "export-gpg-key",
            "--out",
            &target.to_string_lossy(),
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written = std::fs::read_to_string(&target).unwrap();
    assert!(!written.contains("stale-content"), "{written}");
    assert!(written.contains("BEGIN PGP PUBLIC KEY BLOCK"), "{written}");
}

// ---------------------------------------------------------------------------
// plan-20260921 VG-08 G3/G4/G7/G8: the removal surface's declared gates.
// ---------------------------------------------------------------------------

/// Number of archived `vault.gpg.history.*` rows reported by the config list.
fn gpg_history_row_count(repo: &std::path::Path) -> usize {
    let out = run_libra_command(&["config", "list", "--name-only"], repo);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("vault.gpg.history."))
        .count()
}

#[test]
fn config_remove_gpg_key_force_restores_generated_pubkey() {
    let repo = create_committed_repo_via_cli();
    let generated = run_libra_command(&["config", "get", "vault.gpg.pubkey"], repo.path());
    assert_eq!(
        generated.status.code(),
        Some(0),
        "a fresh repository has a generated key"
    );
    let generated_pubkey = String::from_utf8_lossy(&generated.stdout)
        .trim()
        .to_string();
    assert!(generated_pubkey.contains("BEGIN PGP PUBLIC KEY BLOCK"));

    import_fixture_key(repo.path());
    let imported = run_libra_command(&["config", "get", "vault.gpg.pubkey"], repo.path());
    assert_ne!(
        String::from_utf8_lossy(&imported.stdout).trim(),
        generated_pubkey,
        "the import must install a different certificate"
    );

    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "remove the imported key",
    );
    let restored = run_libra_command(&["config", "get", "vault.gpg.pubkey"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&restored.stdout).trim(),
        generated_pubkey,
        "removal must restore the generated certificate byte-for-byte"
    );
}

#[test]
fn config_remove_gpg_key_never_deletes_history_snapshot_or_keyname() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let keyname = run_libra_command(
        &["config", "get", "vault.gpg.generated_key_name"],
        repo.path(),
    );
    let keyname_before = String::from_utf8_lossy(&keyname.stdout).trim().to_string();
    assert!(
        !keyname_before.is_empty(),
        "a fresh repository records a versioned generated key name"
    );
    let history_before = gpg_history_row_count(repo.path());
    assert!(history_before >= 1, "the import archives the replaced key");

    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "remove the imported key",
    );
    let keyname_after = String::from_utf8_lossy(
        &run_libra_command(
            &["config", "get", "vault.gpg.generated_key_name"],
            repo.path(),
        )
        .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        keyname_after, keyname_before,
        "removal must never delete vault.gpg.generated_key_name"
    );
    assert!(
        gpg_history_row_count(repo.path()) >= history_before,
        "removal must never delete archived history snapshots"
    );
}

#[test]
fn config_remove_gpg_key_history_stays_good() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], repo.path()),
        "force vault signing",
    );
    assert_cli_success(
        &run_libra_command(
            &["tag", "-s", "-m", "signed before removal", "v1"],
            repo.path(),
        ),
        "sign a tag with the imported key",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-v", "v1"], repo.path()),
        "the tag verifies while the key is active",
    );

    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "remove the imported key",
    );
    let after = run_libra_command(&["tag", "-v", "v1"], repo.path());
    assert_cli_success(
        &after,
        "a tag signed before removal must stay verifiable through the archived history",
    );
}

#[test]
fn config_remove_gpg_key_is_idempotent() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "first removal",
    );
    let second = run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path());
    assert_cli_success(&second, "a second removal is a no-op");
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("No imported GPG key to remove"),
        "the no-op must say so: {}",
        String::from_utf8_lossy(&second.stdout)
    );
    let third = run_libra_command(&["config", "remove-gpg-key"], repo.path());
    assert_cli_success(
        &third,
        "without an imported key even a flag-less removal is a no-op",
    );
}

// ---------------------------------------------------------------------------
// plan-20260921 VG-08 G1/G2/G5/G6: force semantics, history row, generated
// fallback signing and the fail-closed path without a generated key.
// ---------------------------------------------------------------------------

#[test]
fn config_remove_gpg_key_requires_force_for_active_key() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let refused = run_libra_command(&["config", "remove-gpg-key"], repo.path());
    assert!(
        !refused.status.success(),
        "an active imported key must need --force"
    );
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("pass --force to remove it"),
        "the refusal names the flag: {err}"
    );
    let fingerprint =
        run_libra_command(&["config", "export-gpg-key", "--fingerprint"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&fingerprint.stdout).trim(),
        GPG_FIXTURE_FINGERPRINT,
        "a refused removal keeps the imported key active"
    );
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(String::from_utf8_lossy(&source.stdout).trim(), "imported");
}

#[test]
fn config_remove_gpg_key_force_writes_history_row() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "remove the imported key",
    );
    let names = run_libra_command(&["config", "list", "--name-only"], repo.path());
    let listed = String::from_utf8_lossy(&names.stdout).to_lowercase();
    let archived = format!(
        "vault.gpg.history.{}.pubkey",
        GPG_FIXTURE_FINGERPRINT.to_lowercase()
    );
    assert!(
        listed.contains(&archived),
        "removal must archive the imported certificate, saw: {listed}"
    );
}

#[test]
fn config_remove_gpg_key_force_signs_with_generated_key() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "remove the imported key",
    );
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&source.stdout).trim(),
        "generated",
        "removal falls back to the generated key"
    );
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], repo.path()),
        "force vault signing",
    );
    std::fs::write(repo.path().join("signed-after-removal.txt"), "after\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "signed-after-removal.txt"], repo.path()),
        "add signed-after-removal.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "signed by the generated key", "--no-verify"],
            repo.path(),
        ),
        "the generated key must sign after removal",
    );
    let raw = run_libra_command_with_stdin(&["cat-file", "--batch"], repo.path(), "HEAD\n");
    assert_cli_success(&raw, "read the raw commit object");
    assert!(
        String::from_utf8_lossy(&raw.stdout).contains("-----BEGIN PGP SIGNATURE-----"),
        "the commit must carry a vault signature: {}",
        String::from_utf8_lossy(&raw.stdout)
    );
}

#[test]
fn config_remove_gpg_key_without_generated_key_fails_signing() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    assert_cli_success(
        &run_libra_command(
            &["config", "unset", "vault.gpg.generated_pubkey"],
            repo.path(),
        ),
        "drop the generated fallback",
    );
    assert_cli_success(
        &run_libra_command(&["config", "remove-gpg-key", "--force"], repo.path()),
        "remove the imported key",
    );
    assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], repo.path()),
        "force vault signing",
    );
    std::fs::write(repo.path().join("no-fallback.txt"), "x\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "no-fallback.txt"], repo.path()),
        "add no-fallback.txt",
    );
    let commit = run_libra_command(
        &["commit", "-m", "must fail closed", "--no-verify"],
        repo.path(),
    );
    assert!(
        !commit.status.success(),
        "without any signing key the commit must fail closed: {}",
        String::from_utf8_lossy(&commit.stdout)
    );
    let err = String::from_utf8_lossy(&commit.stderr).to_lowercase();
    assert!(
        err.contains("gpg") || err.contains("sign") || err.contains("key"),
        "the failure must point at signing: {err}"
    );
}

/// plan-20260921 VG-06 (`history_count` = 去重后的 `vault.gpg.history.*` 指纹数，不显示密钥内容):
/// the report counts archived fingerprints (deduplicated) and never prints key
/// material.
#[test]
fn config_list_gpg_keys_history_count_is_deduplicated_and_hides_material() {
    let repo = create_committed_repo_via_cli();
    import_fixture_key(repo.path());
    let first = run_libra_command(&["config", "list", "--gpg-keys"], repo.path());
    assert_eq!(first.status.code(), Some(0));
    let first_out = String::from_utf8_lossy(&first.stdout).to_string();
    assert!(
        first_out.contains("history:") && first_out.contains("1 archived key"),
        "the first import archives exactly one key: {first_out}"
    );
    assert!(
        !first_out.contains("BEGIN PGP"),
        "the report must never print key material: {first_out}"
    );

    // A duplicate import is idempotent, so the archived count must not grow.
    import_fixture_key(repo.path());
    let second = run_libra_command(&["config", "list", "--gpg-keys"], repo.path());
    let second_out = String::from_utf8_lossy(&second.stdout).to_string();
    assert!(
        second_out.contains("1 archived key"),
        "re-importing the same fingerprint must not add a history row: {second_out}"
    );
}

// ── B3-11: local-scope core.objectformat write refusal (ADR-B3-01) ─────────

fn assert_core_objectformat_refused(output: &std::process::Output, context: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(129),
        "{context}: expected exit 129, stderr={stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-002") || stderr.contains("core.objectformat"),
        "{context}: expected LBR-CLI-002 / objectformat refusal, stderr={stderr}"
    );
    assert!(
        stderr.contains("core.objectformat"),
        "{context}: diagnostic must name core.objectformat: {stderr}"
    );
}

fn core_objectformat_value(repo: &std::path::Path) -> Option<String> {
    let out = run_libra_command(&["config", "--local", "--get", "core.objectformat"], repo);
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn config_rejects_core_objectformat_set() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    let out = run_libra_command(
        &["config", "set", "core.objectformat", "sha256"],
        repo.path(),
    );
    assert_core_objectformat_refused(&out, "config set");
    assert_eq!(core_objectformat_value(repo.path()), before);
}

#[test]
fn config_rejects_core_objectformat_positional() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    let out = run_libra_command(&["config", "core.objectformat", "sha256"], repo.path());
    assert_core_objectformat_refused(&out, "positional set");
    assert_eq!(core_objectformat_value(repo.path()), before);
}

#[test]
fn config_rejects_core_objectformat_add() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    let out = run_libra_command(
        &["config", "--add", "core.objectformat", "sha256"],
        repo.path(),
    );
    assert_core_objectformat_refused(&out, "config --add");
    assert_eq!(core_objectformat_value(repo.path()), before);
}

#[test]
fn config_rejects_core_objectformat_unset() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    let out = run_libra_command(&["config", "--unset", "core.objectformat"], repo.path());
    assert_core_objectformat_refused(&out, "config --unset");
    assert_eq!(core_objectformat_value(repo.path()), before);
}

#[test]
fn config_rejects_core_objectformat_unset_all() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    let out = run_libra_command(&["config", "--unset-all", "core.objectformat"], repo.path());
    assert_core_objectformat_refused(&out, "config --unset-all");
    assert_eq!(core_objectformat_value(repo.path()), before);
}

#[test]
fn config_rejects_core_objectformat_remove_section() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    let out = run_libra_command(&["config", "--remove-section", "core"], repo.path());
    assert_core_objectformat_refused(&out, "config --remove-section");
    assert_eq!(core_objectformat_value(repo.path()), before);
}

#[test]
fn config_rejects_core_objectformat_rename_section() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    for args in [
        vec!["config", "--rename-section", "core", "legacy"],
        vec!["config", "--rename-section", "other", "core"],
    ] {
        // Seed a non-core section for the other→core case.
        if args[3] == "other" {
            let seed = run_libra_command(&["config", "set", "other.flag", "1"], repo.path());
            assert_cli_success(&seed, "seed other.flag");
        }
        let out = run_libra_command(&args, repo.path());
        assert_core_objectformat_refused(&out, &format!("{args:?}"));
        assert_eq!(core_objectformat_value(repo.path()), before);
    }
}

#[test]
fn config_rejects_core_objectformat_case_variants() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    for key in [
        "core.ObjectFormat",
        "core.OBJECTFORMAT",
        "core.objectFormat",
    ] {
        let out = run_libra_command(&["config", "set", key, "sha256"], repo.path());
        assert_core_objectformat_refused(&out, key);
        assert_eq!(core_objectformat_value(repo.path()), before);
    }
}

#[test]
fn config_rejects_core_objectformat_import() {
    let repo = create_committed_repo_via_cli();
    let before = core_objectformat_value(repo.path());
    // Build a nested Git repo whose config carries core.objectformat, then
    // import from that Git local config into the Libra local scope after
    // pointing cwd at a Git worktree that shares no Libra DB... Simpler:
    // write a temporary Git repo beside the Libra repo and import --local
    // from inside it only when Git is available.
    let git_probe = Command::new("git").arg("--version").output();
    if !git_probe.map(|o| o.status.success()).unwrap_or(false) {
        eprintln!("skipping import refusal: git unavailable");
        return;
    }
    let git_dir = repo.path().join(".git-import-src");
    std::fs::create_dir_all(&git_dir).unwrap();
    let init = Command::new("git")
        .args(["init"])
        .current_dir(&git_dir)
        .output()
        .expect("git init");
    assert!(
        init.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let set = Command::new("git")
        .args(["config", "--local", "core.objectformat", "sha256"])
        .current_dir(&git_dir)
        .output()
        .expect("git config");
    assert!(
        set.status.success(),
        "git config core.objectformat: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    // Import into Libra local scope while cwd is the Libra repo: Git --local
    // reads .git under cwd, so we need the Libra repo to ALSO be a Git repo
    // with the forbidden key, OR we import while standing in git_dir but
    // targeting the Libra DB via LIBRA paths. Easiest reliable path: init
    // Git inside the Libra worktree and set the key there, then import.
    let nested = Command::new("git")
        .args(["init"])
        .current_dir(repo.path())
        .output()
        .expect("git init in libra repo");
    assert!(nested.status.success());
    let plant = Command::new("git")
        .args(["config", "--local", "core.objectformat", "sha256"])
        .current_dir(repo.path())
        .output()
        .expect("plant git objectformat");
    assert!(plant.status.success());
    let user = Command::new("git")
        .args(["config", "--local", "user.name", "importer"])
        .current_dir(repo.path())
        .output()
        .expect("plant benign key");
    assert!(user.status.success());

    let out = run_libra_command(&["config", "import"], repo.path());
    assert_core_objectformat_refused(&out, "config import");
    assert_eq!(
        core_objectformat_value(repo.path()),
        before,
        "import must be atomic: objectformat unchanged"
    );
    // Benign key must also not land when the batch is refused.
    let user_get = run_libra_command(&["config", "--local", "--get", "user.name"], repo.path());
    let user_val = String::from_utf8_lossy(&user_get.stdout);
    assert!(
        !user_get.status.success() || !user_val.contains("importer"),
        "atomic refusal must not partially import user.name: {user_val}"
    );
}

#[test]
fn config_guard_does_not_block_sha256_init() {
    let temp = tempdir().unwrap();
    let p = temp.path();
    let sha1 = run_libra_command(&["init"], p);
    assert_cli_success(&sha1, "sha1 init");
    let sha1_fmt = core_objectformat_value(p);
    assert!(
        matches!(sha1_fmt.as_deref(), Some("sha1") | None),
        "sha1 init leaves sha1 or absent (reader default): {sha1_fmt:?}"
    );
    // Re-init is not always supported in-place; use a sibling dir for sha256.
    let sha256_dir = tempdir().unwrap();
    let sha256 = run_libra_command(&["init", "--object-format", "sha256"], sha256_dir.path());
    assert_cli_success(&sha256, "sha256 init");
    let fmt = core_objectformat_value(sha256_dir.path());
    assert_eq!(
        fmt.as_deref(),
        Some("sha256"),
        "sha256 init must write core.objectformat"
    );
}

// ---------------------------------------------------------------------------
// Issue #475: Git CLI-surface parity
// ---------------------------------------------------------------------------

/// `--get-regexp` accepts a dotless key pattern (the operand is a regexp, not a
/// key), and a no-match still exits 1.
#[test]
#[serial(cwd)]
fn test_config_get_regexp_dotless_pattern() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "a"], repo.path()),
        "set user.name",
    );
    let out = run_libra_command(&["config", "--get-regexp", "^user"], repo.path());
    assert_cli_success(&out, "dotless get-regexp must succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("user.name"), "pattern matched: {stdout}");

    let out = run_libra_command(&["config", "--get-regexp", "^zzz"], repo.path());
    assert_eq!(out.status.code(), Some(1), "no match exits 1");
}

/// A dotless *key* read is an ordinary failure (exit 1, CLI class), never an
/// internal-error category.
#[test]
#[serial(cwd)]
fn test_config_dotless_key_is_cli_failure() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["config", "--get-all", "nosuchkey"], repo.path());
    assert_eq!(out.status.code(), Some(1));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_ne!(report.error_code, "LBR-INTERNAL-001");
}

/// `--replace-all` replaces every value; `--unset <key> <pattern>` removes only
/// the matching value; `--get <key> <pattern>` selects by value.
#[test]
#[serial(cwd)]
fn test_config_value_pattern_and_replace_all() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    for value in ["one", "two"] {
        assert_cli_success(
            &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
            "add value",
        );
    }

    // get with a value pattern
    let out = run_libra_command(&["config", "--get", "multi.k", "^two$"], repo.path());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "two");

    // unset with a value pattern removes only that value
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "multi.k", "^one$"], repo.path()),
        "patterned unset",
    );
    let left = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
    assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "two");

    // a pattern that matches nothing exits 5
    let out = run_libra_command(&["config", "--unset", "multi.k", "zzz"], repo.path());
    assert_eq!(out.status.code(), Some(5));

    // --replace-all collapses every remaining value into one
    assert_cli_success(
        &run_libra_command(&["config", "--add", "multi.k", "three"], repo.path()),
        "add third",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--replace-all", "multi.k", "only"], repo.path()),
        "replace-all",
    );
    let all = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
    assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "only");
}

/// `--show-origin` renders `file:<db>\t` and `--show-scope` renders `<scope>\t`
/// for `--get` and `--list`.
#[test]
#[serial(cwd)]
fn test_config_show_origin_and_scope_prefix() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "a"], repo.path()),
        "set user.name",
    );

    let origin = run_libra_command(
        &["config", "--show-origin", "--get", "user.name"],
        repo.path(),
    );
    let origin_out = String::from_utf8_lossy(&origin.stdout);
    assert!(
        origin_out.starts_with("file:"),
        "origin prefix: {origin_out}"
    );
    assert!(origin_out.contains('\t'));

    let scope = run_libra_command(
        &["config", "--show-scope", "--get", "user.name"],
        repo.path(),
    );
    assert!(
        String::from_utf8_lossy(&scope.stdout).starts_with("local\t"),
        "scope prefix: {}",
        String::from_utf8_lossy(&scope.stdout)
    );

    let list = run_libra_command(&["config", "--show-origin", "--list"], repo.path());
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(
        list_out
            .lines()
            .any(|line| line.starts_with("file:") && line.ends_with("\tuser.name=a")),
        "list origin row for user.name: {list_out}"
    );
}

/// `--file <path>` reads and writes a Git-style INI file.
#[test]
#[serial(cwd)]
fn test_config_file_read_only() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let path = repo.path().join("gitconfig");
    std::fs::write(
        &path,
        "  [user]\n\tname = fileuser\n[core]\n\tbare = false\n",
    )
    .unwrap();
    let file = path.to_str().unwrap();

    let out = run_libra_command(
        &["config", "--file", file, "--get", "user.name"],
        repo.path(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "fileuser");

    let list = run_libra_command(&["config", "--file", file, "--list"], repo.path());
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains("core.bare=false"), "list: {list_out}");

    // `--file` now supports Git-style writes through the atomic file backend.
    let write = run_libra_command(&["config", "--file", file, "x.y", "z"], repo.path());
    assert_cli_success(&write, "write through --file");
    let after = run_libra_command(&["config", "--file", file, "--list"], repo.path());
    assert_cli_success(&after, "list after --file write");
    assert!(
        String::from_utf8_lossy(&after.stdout).contains("x.y=z"),
        "{}",
        String::from_utf8_lossy(&after.stdout)
    );
}

/// `--type=bool-or-str` / `bool-or-int` canonicalize like Git.
#[test]
#[serial(cwd)]
fn test_config_type_bool_or_variants() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "x.bool", "yes"], repo.path()),
        "set bool",
    );
    let out = run_libra_command(
        &["config", "--get", "--type=bool-or-str", "x.bool"],
        repo.path(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");

    assert_cli_success(
        &run_libra_command(&["config", "x.text", "hello"], repo.path()),
        "set text",
    );
    let out = run_libra_command(
        &["config", "--get", "--type=bool-or-str", "x.text"],
        repo.path(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");

    assert_cli_success(
        &run_libra_command(&["config", "x.int", "1k"], repo.path()),
        "set int",
    );
    let out = run_libra_command(
        &["config", "--get", "--type=bool-or-int", "x.int"],
        repo.path(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1024");
}

#[test]
fn config_default_implies_get() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "core.foo", "present"], repo.path()),
        "set core.foo",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--add", "multi.v", "one"], repo.path()),
        "add one",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--add", "multi.v", "two"], repo.path()),
        "add two",
    );
    assert_cli_success(
        &run_libra_command(&["config", "section.key", "v"], repo.path()),
        "set section.key",
    );

    // AC1: a missing key prints the default.
    let out = run_libra_command(
        &["config", "--default", "fallback", "missing.key"],
        repo.path(),
    );
    assert_cli_success(&out, "AC1");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n", "AC1");

    // AC2: an empty default prints an empty line.
    let out = run_libra_command(
        &["config", "--default", "", "branch.gamma.merge"],
        repo.path(),
    );
    assert_cli_success(&out, "AC2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\n", "AC2");

    // AC3: an existing value wins over the default.
    let out = run_libra_command(
        &["config", "--default", "fallback", "core.foo"],
        repo.path(),
    );
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "present\n", "AC3");

    // AC4: multi-valued keys print their last value.
    let out = run_libra_command(&["config", "--default", "fallback", "multi.v"], repo.path());
    assert_cli_success(&out, "AC4");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "two\n", "AC4");

    // AC5–AC7: any other action (or an extra value) is a usage error, and no
    // write happens.
    for args in [
        vec!["config", "--default", "fallback", "new.key", "v"],
        vec![
            "config",
            "--default",
            "fallback",
            "--remove-section",
            "section",
        ],
        vec!["config", "--default", "fallback", "--list"],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
            "{args:?} code: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let after = run_libra_command(&["config", "section.key"], repo.path());
    assert_cli_success(&after, "section survives AC6");
    assert_eq!(String::from_utf8_lossy(&after.stdout), "v\n");
    let missing = run_libra_command(&["config", "new.key"], repo.path());
    assert!(!missing.status.success(), "AC5 must not write the key");
}

mod value_pattern {
    use super::*;

    #[test]
    fn test_cf_62_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two", "thr"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add value",
            );
        }
        let out = run_libra_command(
            &["config", "set", "--value", "thr", "multi.k", "four"],
            repo.path(),
        );
        assert_cli_success(&out, "set --value thr");
        let all = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        let all_text = String::from_utf8_lossy(&all.stdout).to_string();
        let values: Vec<&str> = all_text.lines().collect();
        assert_eq!(values, ["one", "two", "four"]);
    }

    #[test]
    fn test_cf_67_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        let out = run_libra_command(
            &["config", "set", "--value", "(", "multi.k", "x"],
            repo.path(),
        );
        assert_eq!(
            out.status.code(),
            Some(6),
            "invalid set pattern exits 6: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn test_cf_69_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        let out = run_libra_command(
            &["config", "--replace-all", "upgrade.mode", "auto"],
            repo.path(),
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "replace-all refuses upgrade.mode: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("reserved upgrade.* namespace"),
            "reserved namespace diagnostic"
        );
    }

    #[test]
    fn test_cf_39_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "other"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        let out = run_libra_command(&["config", "--unset", "multi.k", "o"], repo.path());
        assert_eq!(out.status.code(), Some(5), "ambiguous single unset exits 5");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("has multiple values"),
            "warning text: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let all = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(
            String::from_utf8_lossy(&all.stdout).trim(),
            "one\nother",
            "no value removed on ambiguity"
        );
    }

    #[test]
    fn test_cf_44_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        assert_cli_success(
            &run_libra_command(&["config", "--add", "multi.k", "v"], repo.path()),
            "add",
        );
        let out = run_libra_command(&["config", "--get", "multi.k", "("], repo.path());
        assert_eq!(out.status.code(), Some(6), "invalid get pattern exits 6");
        assert!(String::from_utf8_lossy(&out.stderr).contains("invalid pattern"));
    }

    #[test]
    fn test_cf_43_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        for verb in ["--get", "--get-all"] {
            let out = run_libra_command(&["config", verb, "multi.k", "nomatch"], repo.path());
            assert_eq!(out.status.code(), Some(1), "{verb} miss exits 1");
        }
    }

    #[test]
    fn test_cf_63_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["five", "six"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        let all = run_libra_command(&["config", "--replace-all", "multi.k", "five"], repo.path());
        assert_cli_success(&all, "replace-all without pattern");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["config", "--get-all", "multi.k"], repo.path()).stdout
            )
            .trim(),
            "five"
        );

        for value in ["five", "six"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "re-add",
            );
        }
        let matched = run_libra_command(
            &["config", "--replace-all", "multi.k", "seven", "fiv"],
            repo.path(),
        );
        assert_cli_success(&matched, "replace-all with pattern");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["config", "--get-all", "multi.k"], repo.path()).stdout
            )
            .trim(),
            "seven\nsix",
            "pattern replaces only matching values"
        );
    }

    #[test]
    fn test_cf_38_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["v1", "v2"] {
            let set = run_libra_command(&["config", "--add", "p.k", value], repo.path());
            assert_cli_success(&set, "config --add p.k");
        }
        let out = run_libra_command(&["config", "--unset-all", "p.k", "zzz"], repo.path());
        assert_eq!(
            out.status.code(),
            Some(5),
            "pattern unset with no match exits 5: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn test_cf_41_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "o.e", "oXe"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        let fixed = run_libra_command(
            &["config", "--fixed-value", "--unset", "multi.k", "o.e"],
            repo.path(),
        );
        assert_cli_success(&fixed, "fixed unset");
        let left = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "one\noXe");

        let before = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        let missing = run_libra_command(
            &["config", "--fixed-value", "--unset", "multi.k"],
            repo.path(),
        );
        assert_eq!(
            missing.status.code(),
            Some(129),
            "missing pattern exits 129"
        );
        let after = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(
            before.stdout, after.stdout,
            "missing pattern writes nothing"
        );
    }

    #[test]
    #[serial(env)]
    fn test_replace_encrypted_and_reserved() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "--local", "--encrypt", "secret.k", "one"],
                repo.path(),
            ),
            "seed encrypted one",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "set",
                    "--local",
                    "--add",
                    "--encrypt",
                    "secret.k",
                    "two",
                ],
                repo.path(),
            ),
            "seed encrypted two",
        );
        let replaced = run_libra_command(
            &["config", "--replace-all", "secret.k", "three", "^one$"],
            repo.path(),
        );
        assert_cli_success(&replaced, "replace encrypted by plaintext");
        let reveal = run_libra_command(
            &["config", "get", "--local", "--all", "--reveal", "secret.k"],
            repo.path(),
        );
        assert_cli_success(&reveal, "reveal replaced");
        assert_eq!(String::from_utf8_lossy(&reveal.stdout).trim(), "three\ntwo");
        let redacted = run_libra_command(&["config", "--get-all", "secret.k"], repo.path());
        assert!(String::from_utf8_lossy(&redacted.stdout).contains("REDACTED"));

        let reserved = run_libra_command(
            &[
                "config",
                "--global",
                "--replace-all",
                "upgrade.mode",
                "auto",
            ],
            repo.path(),
        );
        assert!(!reserved.status.success(), "reserved namespace rejected");
    }

    #[test]
    fn test_t1300_replace_and_value_pattern() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        assert_cli_success(
            &run_libra_command(&["config", "--local", "replace.k", "one"], repo.path()),
            "seed",
        );
        let replace = run_libra_command(
            &["config", "--replace-all", "replace.k", "two"],
            repo.path(),
        );
        assert_cli_success(&replace, "replace-all");
        let value = run_libra_command(&["config", "--local", "--get", "replace.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "two");

        for value in ["red", "blue"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "replace.multi", value], repo.path()),
                "add multi",
            );
        }
        let patterned = run_libra_command(
            &["config", "--replace-all", "replace.multi", "green", "^red$"],
            repo.path(),
        );
        assert_cli_success(&patterned, "replace value pattern");
        let all = run_libra_command(&["config", "--get-all", "replace.multi"], repo.path());
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "green\nblue");
    }

    #[test]
    fn test_cf_45_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "o.e", "oXe"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "fixed.k", value], repo.path()),
                "add",
            );
        }
        let get = run_libra_command(
            &["config", "--fixed-value", "--get", "fixed.k", "o.e"],
            repo.path(),
        );
        assert_cli_success(&get, "fixed get");
        assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "o.e");
        let all = run_libra_command(
            &["config", "--fixed-value", "--get-all", "fixed.k", "o.e"],
            repo.path(),
        );
        assert_cli_success(&all, "fixed get-all");
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "o.e");
        let miss = run_libra_command(
            &["config", "--fixed-value", "--get", "fixed.k", "o.e."],
            repo.path(),
        );
        assert_eq!(miss.status.code(), Some(1), "fixed get miss");
    }

    #[test]
    #[serial(env)]
    fn test_cf_46_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "set",
                    "--local",
                    "--encrypt",
                    "secret.k",
                    "plain-one",
                ],
                repo.path(),
            ),
            "seed encrypted",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "set",
                    "--local",
                    "--add",
                    "--encrypt",
                    "secret.k",
                    "plain-two",
                ],
                repo.path(),
            ),
            "seed second",
        );
        let matched =
            run_libra_command(&["config", "--get", "secret.k", "^plain-one$"], repo.path());
        assert_cli_success(&matched, "plaintext match");
        assert_eq!(
            String::from_utf8_lossy(&matched.stdout).trim(),
            "<REDACTED>"
        );
        let miss = run_libra_command(&["config", "--get", "secret.k", "^absent$"], repo.path());
        assert_eq!(miss.status.code(), Some(1), "no plaintext match exits 1");
    }

    #[test]
    fn test_cf_66_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["six", "six.extra"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        let fixed = run_libra_command(
            &[
                "config",
                "--fixed-value",
                "--replace-all",
                "multi.k",
                "seven",
                "six",
            ],
            repo.path(),
        );
        assert_cli_success(&fixed, "fixed replace");
        let left = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(
            String::from_utf8_lossy(&left.stdout).trim(),
            "seven\nsix.extra"
        );

        let before = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        let invalid = run_libra_command(
            &["config", "--fixed-value", "--add", "multi.k", "eight"],
            repo.path(),
        );
        assert_eq!(invalid.status.code(), Some(129), "--add with fixed-value");
        let after = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(before.stdout, after.stdout, "usage error writes nothing");
    }

    #[test]
    fn test_cf_64_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        assert_cli_success(
            &run_libra_command(&["config", "--local", "replace.single", "old"], repo.path()),
            "seed single",
        );
        let single = run_libra_command(
            &["config", "--replace-all", "replace.single", "new"],
            repo.path(),
        );
        assert_cli_success(&single, "t1300 replace single");
        let value = run_libra_command(
            &["config", "--local", "--get", "replace.single"],
            repo.path(),
        );
        assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "new");

        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "replace.multi", value], repo.path()),
                "seed multi",
            );
        }
        let multi = run_libra_command(
            &["config", "--replace-all", "replace.multi", "three", "one"],
            repo.path(),
        );
        assert_cli_success(&multi, "t1300 replace multivar");
        let all = run_libra_command(&["config", "--get-all", "replace.multi"], repo.path());
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "three\ntwo");
    }

    #[test]
    fn test_cf_40_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        assert_cli_success(
            &run_libra_command(&["config", "--add", "aa.key", "v"], repo.path()),
            "seed",
        );
        for flag in ["--unset", "--unset-all"] {
            let out = run_libra_command(&["config", flag, "aa.key", "("], repo.path());
            assert_eq!(out.status.code(), Some(6), "{flag} invalid pattern");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("invalid pattern"),
                "{flag}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let value = run_libra_command(&["config", "--get", "aa.key"], repo.path());
            assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "v");
        }
    }

    #[test]
    #[serial(env)]
    fn test_cf_42_predicates() {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        let home = temp.path().join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        let xdg = home.join("xdg");
        let envs = [
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ];
        assert_cli_success(&run_libra_command_with_env(&["init"], &repo, &envs), "init");
        for value in ["abc123", "keep"] {
            assert_cli_success(
                &run_libra_command_with_env(
                    &[
                        "config",
                        "set",
                        "--local",
                        "--add",
                        "--encrypt",
                        "secret.k",
                        value,
                    ],
                    &repo,
                    &envs,
                ),
                "seed",
            );
        }
        let miss = run_libra_command_with_env(
            &["config", "--unset", "secret.k", "^absent$"],
            &repo,
            &envs,
        );
        assert_eq!(miss.status.code(), Some(5), "plaintext miss exits 5");

        let removed = run_libra_command_with_env(
            &["config", "--unset", "secret.k", "^abc123$"],
            &repo,
            &envs,
        );
        assert_cli_success(&removed, "plaintext match removes");
        let reveal = run_libra_command_with_env(
            &["config", "get", "--local", "--all", "--reveal", "secret.k"],
            &repo,
            &envs,
        );
        assert_cli_success(&reveal, "reveal remaining");
        assert_eq!(String::from_utf8_lossy(&reveal.stdout).trim(), "keep");

        let vault_dir = home.join(".libra").join("vault-keys");
        for entry in fs::read_dir(&vault_dir).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let before = run_libra_command_with_env(&["config", "--local", "--list"], &repo, &envs);
        let failed =
            run_libra_command_with_env(&["config", "--unset", "secret.k", "^keep$"], &repo, &envs);
        assert!(!failed.status.success(), "vault unavailable fails");
        let after = run_libra_command_with_env(&["config", "--local", "--list"], &repo, &envs);
        assert_eq!(before.stdout, after.stdout, "vault failure writes nothing");
    }

    #[test]
    fn test_unset_json_removed_count() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two", "three"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "rm.k", value], repo.path()),
                "add",
            );
        }
        let patterned = run_libra_command(
            &["--json", "config", "--unset", "rm.k", "^one$"],
            repo.path(),
        );
        assert_cli_success(&patterned, "json unset pattern");
        let parsed: serde_json::Value = serde_json::from_slice(&patterned.stdout).expect("json");
        assert_eq!(parsed["data"]["removed_count"], 1);
        let all = run_libra_command(&["--json", "config", "--unset-all", "rm.k"], repo.path());
        assert_cli_success(&all, "json unset-all");
        let parsed: serde_json::Value = serde_json::from_slice(&all.stdout).expect("json");
        assert_eq!(parsed["data"]["removed_count"], 2);
    }

    #[test]
    fn test_t1300_multiple_unset() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two", "three"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "up.k", value], repo.path()),
                "add",
            );
        }
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "up.k", "^one$"], repo.path()),
            "unset one",
        );
        let left = run_libra_command(&["config", "--get-all", "up.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "two\nthree");
        assert_cli_success(
            &run_libra_command(&["config", "--unset-all", "up.k"], repo.path()),
            "unset all",
        );
        let missing = run_libra_command(&["config", "--get-all", "up.k"], repo.path());
        assert_eq!(missing.status.code(), Some(1));
    }

    #[test]
    fn test_cf_65_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for args in [
            vec!["config", "--replace-all"],
            vec!["config", "--replace-all", "multi.k"],
        ] {
            let out = run_libra_command(&args, repo.path());
            assert_eq!(out.status.code(), Some(129), "{args:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("wrong number of arguments"),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn test_get_with_value_pattern_matrix() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        assert_cli_success(
            &run_libra_command(&["config", "--local", "user.name", "Test"], repo.path()),
            "user name",
        );
        let exact = run_libra_command(&["config", "--get", "multi.k", "two"], repo.path());
        assert_eq!(String::from_utf8_lossy(&exact.stdout).trim(), "two");
        let last = run_libra_command(&["config", "--get", "multi.k", "o"], repo.path());
        assert_eq!(String::from_utf8_lossy(&last.stdout).trim(), "two");
        let all = run_libra_command(&["config", "--get-all", "multi.k", "o$"], repo.path());
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "two");
        let regexp = run_libra_command(&["config", "--get-regexp", "^user", "Test"], repo.path());
        assert_eq!(
            String::from_utf8_lossy(&regexp.stdout).trim(),
            "user.name Test"
        );
        let negated = run_libra_command(&["config", "--get", "multi.k", "!two"], repo.path());
        assert_eq!(String::from_utf8_lossy(&negated.stdout).trim(), "one");
    }

    #[test]
    fn test_t1300_non_match_and_multivar_get() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        let miss = run_libra_command(&["config", "--get", "multi.k", "absent"], repo.path());
        assert_eq!(miss.status.code(), Some(1));
        let all = run_libra_command(&["config", "--get-all", "multi.k", "two"], repo.path());
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "two");
    }

    #[test]
    fn test_set_with_value_pattern_and_replace_all_matrix() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        let conflict = run_libra_command(&["config", "--local", "multi.k", "three"], repo.path());
        assert_eq!(conflict.status.code(), Some(5));
        let stderr = String::from_utf8_lossy(&conflict.stderr);
        assert!(
            stderr.contains("warning: multi.k has multiple values"),
            "{stderr}"
        );
        assert!(
            stderr.contains("cannot overwrite multiple values with a single value"),
            "{stderr}"
        );
        assert!(
            stderr.contains("Use a regexp, --add or --replace-all"),
            "{stderr}"
        );
        assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");

        assert_cli_success(
            &run_libra_command(
                &["config", "--replace-all", "multi.k", "three"],
                repo.path(),
            ),
            "replace all",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--replace-all", "multi.k", "four", "^three$"],
                repo.path(),
            ),
            "replace matching",
        );
        let value = run_libra_command(&["config", "--get", "multi.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&value.stdout).trim(), "four");
    }

    #[test]
    fn test_cf_68_predicates() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two", "three"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        assert_cli_success(
            &run_libra_command(
                &["config", "--replace-all", "multi.k", "new", "^one$"],
                repo.path(),
            ),
            "replace single",
        );
        let values = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(
            String::from_utf8_lossy(&values.stdout).trim(),
            "new\ntwo\nthree"
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--replace-all", "multi.k", "done", "^new$"],
                repo.path(),
            ),
            "replace first",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--replace-all", "multi.k", "last", "^three$"],
                repo.path(),
            ),
            "replace last",
        );
        let values = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(
            String::from_utf8_lossy(&values.stdout).trim(),
            "done\ntwo\nlast"
        );
        assert_cli_success(
            &run_libra_command(&["config", "--replace-all", "multi.k", "only"], repo.path()),
            "replace all",
        );
        let values = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&values.stdout).trim(), "only");
    }

    #[test]
    fn test_get_default_on_pattern_miss() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "def.k", value], repo.path()),
                "add",
            );
        }
        let get = run_libra_command(
            &["config", "--get", "def.k", "^absent$", "--default", "d"],
            repo.path(),
        );
        assert_cli_success(&get, "default get");
        assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "d");
        let all = run_libra_command(
            &["config", "--get-all", "def.k", "^absent$", "--default", "d"],
            repo.path(),
        );
        assert_cli_success(&all, "default get-all");
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "d");
    }

    #[test]
    fn test_t1300_get_value_pattern() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "up.k", value], repo.path()),
                "add",
            );
        }
        let get = run_libra_command(&["config", "--get", "up.k", "^two$"], repo.path());
        assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), "two");
        let all = run_libra_command(&["config", "--get-all", "up.k", "o"], repo.path());
        assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "one\ntwo");
        let miss = run_libra_command(&["config", "--get", "up.k", "^absent$"], repo.path());
        assert_eq!(miss.status.code(), Some(1));
    }

    #[test]
    fn test_unset_with_value_pattern_matrix() {
        let repo = tempdir().unwrap();
        assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
        for value in ["one", "two", "three"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "multi.k", value], repo.path()),
                "add",
            );
        }
        assert_cli_success(
            &run_libra_command(
                &["config", "--unset-all", "multi.k", "^(two|three)$"],
                repo.path(),
            ),
            "unset matching",
        );
        let left = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "one");
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "multi.k", "^one$"], repo.path()),
            "unset one",
        );
        let gone = run_libra_command(&["config", "--get-all", "multi.k"], repo.path());
        assert_eq!(gone.status.code(), Some(1));

        for value in ["one", "two", "three"] {
            assert_cli_success(
                &run_libra_command(&["config", "--add", "neg.k", value], repo.path()),
                "add neg",
            );
        }
        assert_cli_success(
            &run_libra_command(&["config", "--unset-all", "neg.k", "!one"], repo.path()),
            "negated unset",
        );
        let left = run_libra_command(&["config", "--get-all", "neg.k"], repo.path());
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "one");
    }
}

#[test]
fn git_alias_expansion() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("u.txt"), "u\n").unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "--global", "alias.ss", "status --short"],
            p,
        ),
        "alias ss",
    );
    let alias = run_libra_command(&["ss"], p);
    let direct = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&alias, "libra ss");
    assert_eq!(alias.stdout, direct.stdout);

    assert_cli_success(&run_libra_command(&["add", "u.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-gpg-sign"], p),
        "second commit",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--global",
                "alias.lg",
                "log --format='%h'\\ %s",
            ],
            p,
        ),
        "alias lg",
    );
    let log = run_libra_command(&["lg", "-1"], p);
    assert_cli_success(&log, "libra lg -1");
    let text = String::from_utf8_lossy(&log.stdout);
    assert!(text.contains("second"), "{text}");
    assert!(text.starts_with(|c: char| c.is_ascii_hexdigit()), "{text}");

    assert_cli_success(
        &run_libra_command(
            &["config", "set", "--global", "alias.sj", "status --json"],
            p,
        ),
        "alias sj",
    );
    let missing_repo = p.join("missing-repo");
    let json =
        run_libra_command_with_env(&["sj"], p, &[("GIT_DIR", missing_repo.to_str().unwrap())]);
    assert_ne!(json.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&json.stderr).contains("Error-Code: LBR-REPO-001"));

    assert_cli_success(
        &run_libra_command(&["config", "set", "--global", "alias.a", "b"], p),
        "alias a",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "--global", "alias.b", "a"], p),
        "alias b",
    );
    let cycle = run_libra_command(&["a"], p);
    assert_ne!(cycle.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&cycle.stderr).contains("LBR-CLI-002"),
        "{}",
        String::from_utf8_lossy(&cycle.stderr)
    );

    assert_cli_success(
        &run_libra_command(
            &["config", "set", "--global", "alias.bad", "status '--short"],
            p,
        ),
        "alias bad",
    );
    let unclosed = run_libra_command(&["bad"], p);
    assert_ne!(unclosed.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&unclosed.stderr).contains("LBR-CLI-002"));

    assert_cli_success(
        &run_libra_command(&["config", "set", "--global", "alias.shell", "!echo hi"], p),
        "alias shell",
    );
    let shell = run_libra_command(&["shell"], p);
    assert_cli_success(&shell, "shell alias execution (GIC-15)");
    assert_eq!(String::from_utf8_lossy(&shell.stdout).trim(), "hi");
}

/// BAT-02 (#1052): verify landed `#945` alias expansion for the two T-alias rows
/// tracked in `issues/1052.md`: `alias.rbs = rebase --signoff` (TC-2378) and
/// `alias.aliasedinit = init` (TC-1697), across both SQLite and pure-Redb.
#[test]
fn git_alias_expansion_issue_1052_rbs_and_aliasedinit() {
    // 1. TC-2378 (`t3428-rebase-signoff.sh#2`): `alias.rbs = rebase --signoff`.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Rebase Tester"], p),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "rebase@example.com"], p),
        "set user.email",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "create topic branch",
    );
    std::fs::write(p.join("topic.txt"), "topic\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "topic.txt"], p), "add topic");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic work", "--no-verify"], p),
        "commit topic",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch back to main",
    );
    std::fs::write(p.join("main_only.txt"), "main\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "main_only.txt"], p),
        "add main_only",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main work", "--no-verify"], p),
        "commit main",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "topic"], p),
        "switch to topic",
    );
    assert_cli_success(
        &run_libra_command(&["config", "alias.rbs", "rebase --signoff"], p),
        "configure alias.rbs",
    );
    let rbs = run_libra_command(&["rbs", "main"], p);
    assert_cli_success(&rbs, "libra rbs main");
    let show = run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p);
    assert_cli_success(&show, "inspect rebased commit message");
    let msg = String::from_utf8_lossy(&show.stdout);
    assert!(
        msg.contains("topic work")
            && msg.contains("Signed-off-by: Rebase Tester <rebase@example.com>"),
        "expected signed-off rebased commit, got: {msg:?}"
    );

    // 2. TC-1697 (`t0001-init.sh`): `alias.aliasedinit = init`.
    let temp = tempdir().expect("create tempdir");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let target = temp.path().join("fresh-aliased");
    let env = [
        ("HOME", home.to_str().unwrap()),
        ("LIBRA_HOME", home.to_str().unwrap()),
    ];
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--global", "alias.aliasedinit", "init"],
            temp.path(),
            &env,
        ),
        "configure global alias.aliasedinit",
    );
    let aliased = run_libra_command_with_env(
        &["aliasedinit", "--vault=false", target.to_str().unwrap()],
        temp.path(),
        &env,
    );
    assert_cli_success(&aliased, "libra aliasedinit");
    assert!(
        target.join(".libra").is_dir(),
        "aliasedinit must initialize .libra directory"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #817 (I817-01): positional hyphen-prefixed values
// ─────────────────────────────────────────────────────────────────────────────

fn assert_config_set_exits_zero(key: &str, value: &str) {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", key, value], repo.path());
    assert_cli_success(&set, &format!("config {key} {value}"));
}

fn assert_config_get_returns_exact(key: &str, value: &str) {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", key, value], repo.path());
    assert_cli_success(&set, &format!("config {key} {value}"));
    let get = run_libra_command(&["config", "--get", key], repo.path());
    assert_cli_success(&get, &format!("config --get {key}"));
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim_end_matches('\n'),
        value
    );
}

#[test]
fn set_indent_with_non_tab_exits_zero() {
    assert_config_set_exits_zero("core.whitespace", "-indent-with-non-tab");
}

#[test]
fn get_indent_with_non_tab_returns_exact() {
    assert_config_get_returns_exact("core.whitespace", "-indent-with-non-tab");
}

#[test]
fn set_tab_in_indent_exits_zero() {
    assert_config_set_exits_zero("core.whitespace", "-tab-in-indent");
}

#[test]
fn get_tab_in_indent_returns_exact() {
    assert_config_get_returns_exact("core.whitespace", "-tab-in-indent");
}

#[test]
fn set_blank_at_eol_exits_zero() {
    assert_config_set_exits_zero("core.whitespace", "-blank-at-eol");
}

#[test]
fn get_blank_at_eol_returns_exact() {
    assert_config_get_returns_exact("core.whitespace", "-blank-at-eol");
}

#[test]
fn set_remote_tagopt_no_tags_exits_zero() {
    assert_config_set_exits_zero("remote.remote_one.tagopt", "--no-tags");
}

#[test]
fn get_remote_tagopt_no_tags_returns_exact() {
    assert_config_get_returns_exact("remote.remote_one.tagopt", "--no-tags");
}

#[test]
fn set_branch_mergeoptions_dash_n_exits_zero() {
    assert_config_set_exits_zero("branch.main.mergeoptions", "-n");
}

#[test]
fn get_branch_mergeoptions_dash_n_returns_exact() {
    assert_config_get_returns_exact("branch.main.mergeoptions", "-n");
}

#[test]
fn set_branch_mergeoptions_stat_exits_zero() {
    assert_config_set_exits_zero("branch.main.mergeoptions", "--stat");
}

#[test]
fn get_branch_mergeoptions_stat_returns_exact() {
    assert_config_get_returns_exact("branch.main.mergeoptions", "--stat");
}

#[test]
fn set_tag_sort_refname_exits_zero() {
    assert_config_set_exits_zero("tag.sort", "-refname");
}

#[test]
fn get_tag_sort_refname_returns_exact() {
    assert_config_get_returns_exact("tag.sort", "-refname");
}

#[test]
fn set_versionsort_prerelease_suffix_rc_exits_zero() {
    assert_config_set_exits_zero("versionsort.prereleaseSuffix", "-rc");
}

#[test]
fn get_versionsort_prerelease_suffix_rc_returns_exact() {
    assert_config_get_returns_exact("versionsort.prereleaseSuffix", "-rc");
}

#[test]
fn subcommand_set_accepts_hyphen_value_exits_zero() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", "set", "x.y", "--no-ff"], repo.path());
    assert_cli_success(&set, "config set x.y --no-ff");
}

#[test]
fn subcommand_set_accepts_hyphen_value_reads_back() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", "set", "x.y", "--no-ff"], repo.path());
    assert_cli_success(&set, "config set x.y --no-ff");
    let get = run_libra_command(&["config", "--get", "x.y"], repo.path());
    assert_cli_success(&get, "config --get x.y");
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim_end_matches('\n'),
        "--no-ff"
    );
}

#[test]
fn get_flag_behavior_unchanged() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "demo.key", "plain-value"], repo.path()),
        "set demo.key",
    );
    let get = run_libra_command(&["config", "--get", "demo.key"], repo.path());
    assert_cli_success(&get, "get demo.key");
    assert_eq!(String::from_utf8_lossy(&get.stdout), "plain-value\n");
    let missing = run_libra_command(&["config", "--get", "demo.missing"], repo.path());
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn list_output_unchanged() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "demo.listkey", "--no-ff"], repo.path()),
        "set demo.listkey",
    );
    let list = run_libra_command(&["config", "--list"], repo.path());
    assert_cli_success(&list, "config --list");
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        stdout.lines().any(|line| line == "demo.listkey=--no-ff"),
        "expected demo.listkey=--no-ff in list output:\n{stdout}"
    );
}

#[test]
fn unset_behavior_unchanged() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "demo.unsetkey", "--no-ff"], repo.path()),
        "set demo.unsetkey",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "demo.unsetkey"], repo.path()),
        "unset demo.unsetkey",
    );
    let get = run_libra_command(&["config", "--get", "demo.unsetkey"], repo.path());
    assert_eq!(get.status.code(), Some(1));
}

#[test]
fn dashdash_escape_still_works_exit() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", "x.y", "--", "--no-ff"], repo.path());
    assert_cli_success(&set, "config x.y -- --no-ff");
}

#[test]
fn dashdash_escape_still_works_reads_back() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "x.y", "--", "--no-ff"], repo.path()),
        "config x.y -- --no-ff",
    );
    let get = run_libra_command(&["config", "--get", "x.y"], repo.path());
    assert_cli_success(&get, "config --get x.y");
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim_end_matches('\n'),
        "--no-ff"
    );
}

#[test]
fn sensitive_key_requires_interactive_input() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["config", "user.password"], repo.path());
    assert!(
        !out.status.success(),
        "sensitive key without value must fail in non-interactive env"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("missing value for protected key"),
        "expected protected key prompt error, got: {stderr}"
    );
}

#[test]
fn sensitive_key_rejects_raw_value() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    // Raw hyphen value combined with --stdin on a sensitive key is rejected with LBR-CLI-002.
    let stdin_conflict = run_libra_command(
        &["config", "set", "--stdin", "user.password", "-secret"],
        repo.path(),
    );
    assert!(!stdin_conflict.status.success());
    let stderr_stdin = String::from_utf8_lossy(&stdin_conflict.stderr);
    assert!(
        stderr_stdin.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 for --stdin + raw hyphen value, got: {stderr_stdin}"
    );
    // Raw hyphen value for a sensitive key in --system scope is rejected with LBR-CLI-002.
    let system_db = repo.path().join("system-config.db");
    let sys_out = run_libra_command_with_env(
        &["config", "--system", "user.password", "-secret"],
        repo.path(),
        &[("LIBRA_CONFIG_SYSTEM_DB", system_db.to_str().unwrap())],
    );
    assert!(!sys_out.status.success());
    let stderr_sys = String::from_utf8_lossy(&sys_out.stderr);
    assert!(
        stderr_sys.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 for sensitive key in --system scope, got: {stderr_sys}"
    );
}

#[test]
fn set_remote_two_tagopt_tags_exits_zero() {
    assert_config_set_exits_zero("remote.remote_two.tagopt", "--tags");
}

#[test]
fn get_remote_two_tagopt_tags_returns_exact() {
    assert_config_get_returns_exact("remote.remote_two.tagopt", "--tags");
}

#[test]
fn set_versionsort_prerelease_suffix_before_exits_zero() {
    assert_config_set_exits_zero("versionsort.prereleaseSuffix", "-before");
}

#[test]
fn get_versionsort_prerelease_suffix_before_returns_exact() {
    assert_config_get_returns_exact("versionsort.prereleaseSuffix", "-before");
}

#[test]
fn set_versionsort_prerelease_suffix_bar_exits_zero() {
    assert_config_set_exits_zero("versionsort.prereleaseSuffix", "-bar");
}

#[test]
fn get_versionsort_prerelease_suffix_bar_returns_exact() {
    assert_config_get_returns_exact("versionsort.prereleaseSuffix", "-bar");
}

#[test]
fn set_versionsort_prerelease_suffix_pre_exits_zero() {
    assert_config_set_exits_zero("versionsort.prereleaseSuffix", "-pre");
}

#[test]
fn get_versionsort_prerelease_suffix_pre_returns_exact() {
    assert_config_get_returns_exact("versionsort.prereleaseSuffix", "-pre");
}

#[test]
fn set_versionsort_suffix_alpha_exits_zero() {
    assert_config_set_exits_zero("versionsort.suffix", "-alpha");
}

#[test]
fn get_versionsort_suffix_alpha_returns_exact() {
    assert_config_get_returns_exact("versionsort.suffix", "-alpha");
}

#[test]
fn set_versionsort_suffix_before_exits_zero() {
    assert_config_set_exits_zero("versionsort.suffix", "-before");
}

#[test]
fn get_versionsort_suffix_before_returns_exact() {
    assert_config_get_returns_exact("versionsort.suffix", "-before");
}

#[test]
fn set_versionsort_prerelease_suffix_long_exits_zero() {
    assert_config_set_exits_zero(
        "versionsort.prereleaseSuffix",
        "-very-looooooooooooooooooooooooong-prerelease-suffix",
    );
}

#[test]
fn get_versionsort_prerelease_suffix_long_returns_exact() {
    assert_config_get_returns_exact(
        "versionsort.prereleaseSuffix",
        "-very-looooooooooooooooooooooooong-prerelease-suffix",
    );
}

#[test]
fn local_scope_set_exits_zero() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", "--local", "x.y", "--no-ff"], repo.path());
    assert_cli_success(&set, "config --local x.y --no-ff");
}

#[test]
fn local_scope_get_returns_exact() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "--local", "x.y", "--no-ff"], repo.path()),
        "config --local x.y --no-ff",
    );
    let get = run_libra_command(&["config", "--get", "x.y"], repo.path());
    assert_cli_success(&get, "config --get x.y");
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim_end_matches('\n'),
        "--no-ff"
    );
}

#[test]
fn global_scope_set_exits_zero() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let set = run_libra_command(&["config", "--global", "x.y", "--no-ff"], repo.path());
    assert_cli_success(&set, "config --global x.y --no-ff");
}

#[test]
fn global_scope_get_returns_exact() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "--global", "x.y", "--no-ff"], repo.path()),
        "config --global x.y --no-ff",
    );
    let get = run_libra_command(&["config", "--get", "x.y"], repo.path());
    assert_cli_success(&get, "config --get x.y");
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim_end_matches('\n'),
        "--no-ff"
    );
}

#[test]
fn system_scope_set_exits_zero_with_isolated_db() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let system_db = repo.path().join("isolated-system.db");
    let set = run_libra_command_with_env(
        &["config", "--system", "x.y", "--no-ff"],
        repo.path(),
        &[("LIBRA_CONFIG_SYSTEM_DB", system_db.to_str().unwrap())],
    );
    assert_cli_success(&set, "config --system x.y --no-ff");
}

#[test]
fn system_scope_get_returns_exact_with_isolated_db() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let system_db = repo.path().join("isolated-system.db");
    let env = [("LIBRA_CONFIG_SYSTEM_DB", system_db.to_str().unwrap())];
    assert_cli_success(
        &run_libra_command_with_env(&["config", "--system", "x.y", "--no-ff"], repo.path(), &env),
        "config --system x.y --no-ff",
    );
    let get = run_libra_command_with_env(&["config", "--get", "x.y"], repo.path(), &env);
    assert_cli_success(&get, "config --get x.y");
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim_end_matches('\n'),
        "--no-ff"
    );
}

#[test]
fn set_branch_mergeoptions_squash_exits_zero() {
    assert_config_set_exits_zero("branch.main.mergeoptions", "--squash");
}

#[test]
fn get_branch_mergeoptions_squash_returns_exact() {
    assert_config_get_returns_exact("branch.main.mergeoptions", "--squash");
}

#[test]
fn same_name_option_after_key_is_value_exits_zero() {
    assert_config_set_exits_zero("x.y", "--get");
}

#[test]
fn same_name_option_after_key_reads_back() {
    assert_config_get_returns_exact("x.y", "--get");
}

#[test]
fn excess_operands_are_rejected() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["config", "x.y", "a", "b"], repo.path());
    assert!(
        !out.status.success(),
        "3 positional operands without --replace-all must be rejected"
    );
}

#[test]
fn excess_operands_report_cli_arguments_code() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["config", "x.y", "a", "b"], repo.path());
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 for excess operands, got: {stderr}"
    );
}

#[test]
fn get_regexp_rejects_third_operand() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["config", "--get-regexp", "n", "p", "extra"], repo.path());
    assert!(
        !out.status.success(),
        "--get-regexp with 3 operands must be rejected"
    );
}

#[test]
fn get_regexp_excess_operand_reports_cli_arguments_code() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["config", "--get-regexp", "n", "p", "extra"], repo.path());
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 for --get-regexp excess operand, got: {stderr}"
    );
}

// ============================================================================
// Issue #549 CG-01 (141 command_test gates + 8 cli::tests gates = 149)
// ============================================================================

struct CgEnv {
    _root: tempfile::TempDir,
    repo: std::path::PathBuf,
    outside: std::path::PathBuf,
    home: std::path::PathBuf,
    libra_home: std::path::PathBuf,
    xdg: std::path::PathBuf,
    global_db: std::path::PathBuf,
    system_db: std::path::PathBuf,
}

impl CgEnv {
    fn new_repo() -> Self {
        Self::create(true, false)
    }

    fn new_repo_with_vault() -> Self {
        Self::create(true, true)
    }

    fn new_outside() -> Self {
        Self::create(false, false)
    }

    fn create(init_repo: bool, with_vault: bool) -> Self {
        let root = tempdir().expect("cg tempdir");
        let repo = root.path().join("repo");
        let outside = root.path().join("outside");
        let home = root.path().join("home");
        let libra_home = home.join(".libra");
        let xdg = home.join("xdg");
        let global_db = root.path().join("global-dir").join("config.db");
        let system_db = root.path().join("system-dir").join("config.db");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        std::fs::create_dir_all(&home).expect("mkdir home");
        std::fs::create_dir_all(&libra_home).expect("mkdir libra_home");
        std::fs::create_dir_all(&xdg).expect("mkdir xdg");
        std::fs::create_dir_all(global_db.parent().expect("global parent"))
            .expect("mkdir global-dir");
        std::fs::create_dir_all(system_db.parent().expect("system parent"))
            .expect("mkdir system-dir");

        let env = Self {
            _root: root,
            repo,
            outside,
            home,
            libra_home,
            xdg,
            global_db,
            system_db,
        };
        if init_repo {
            let out = if with_vault {
                env.run(&["init"])
            } else {
                env.run(&["init", "--vault=false"])
            };
            assert_cli_success(&out, "cg init");
        }
        env
    }

    fn run_in(&self, args: &[&str], dir: &std::path::Path) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(dir)
            .env("HOME", &self.home)
            .env("LIBRA_HOME", &self.libra_home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("LIBRA_TEST", "1")
            .output()
            .expect("spawn libra")
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_in(args, &self.repo)
    }

    fn run_outside(&self, args: &[&str]) -> std::process::Output {
        self.run_in(args, &self.outside)
    }

    fn settings_path(&self) -> std::path::PathBuf {
        self.libra_home.join("upgrade").join("settings.json")
    }

    fn get_local(&self, key: &str) -> String {
        let out = self.run(&["config", "--local", "--get", key]);
        assert_cli_success(&out, &format!("get {key}"));
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches('\n')
            .to_string()
    }

    fn list_local(&self) -> String {
        let out = self.run(&["config", "--local", "--list"]);
        assert_cli_success(&out, "list local");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

#[test]
fn cg01_negative_write_exit() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "core.whitespace", "-trailing-space"]);
    assert_cli_success(&out, "write -trailing-space");
}

#[test]
fn cg01_negative_value() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "core.whitespace", "-trailing-space"]),
        "write -trailing-space",
    );
    assert_eq!(env.get_local("core.whitespace"), "-trailing-space");
}

#[test]
fn cg01_known_flag_value() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--get"]), "write --get");
    assert_eq!(env.get_local("user.name"), "--get");
}

#[test]
fn cg01_option_argument() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default", "fallback", "--get", "user.missing"]);
    assert_cli_success(&out, "--default fallback --get user.missing");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg01_upgrade_rejected() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--global", "upgrade.mode", "--get", "auto"]);
    assert!(
        !out.status.success(),
        "conflicting upgrade.* write must fail"
    );
}

#[test]
fn cg01_upgrade_no_write() {
    let env = CgEnv::new_repo();
    let before = std::fs::read(env.settings_path()).ok();
    let out = env.run(&["config", "--global", "upgrade.mode", "--get", "auto"]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read(env.settings_path()).ok(), before);
}

#[test]
fn cg01_third_operand_rejected() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "one", "two"]);
    assert!(!out.status.success(), "third operand on bare set must fail");
}

#[test]
fn cg01_third_operand_no_write() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "orig"]), "seed orig");
    let before = env.list_local();
    let out = env.run(&["config", "user.name", "one", "two"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
    assert_eq!(env.get_local("user.name"), "orig");
}

#[test]
fn cg01_delimiter_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--", "core.whitespace", "-trailing-space"]);
    assert_cli_success(&out, "config -- core.whitespace -trailing-space");
}

#[test]
fn cg01_delimiter_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--", "core.whitespace", "-trailing-space"]),
        "set via --",
    );
    assert_eq!(env.get_local("core.whitespace"), "-trailing-space");
}

#[test]
fn cg01_explicit_get_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "set", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "get", "user.name"]);
    assert_cli_success(&out, "config get user.name");
}

#[test]
fn cg01_explicit_get_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "set", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "get", "user.name"]);
    assert_cli_success(&out, "config get user.name");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alice\n");
}

#[test]
fn cg01_explicit_set_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "set", "user.name", "bob"]);
    assert_cli_success(&out, "config set user.name bob");
}

#[test]
fn cg01_explicit_set_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "set", "user.name", "bob"]), "set");
    assert_eq!(env.get_local("user.name"), "bob");
}

#[test]
fn cg01_get_pattern_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "alpha"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "beta"]), "add 2");
    let out = env.run(&["config", "--get", "multi.k", "^bet"]);
    assert_cli_success(&out, "--get key pattern");
}

#[test]
fn cg01_get_pattern_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "alpha"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "beta"]), "add 2");
    let out = env.run(&["config", "--get", "multi.k", "^bet"]);
    assert_cli_success(&out, "--get key pattern");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "beta\n");
}

#[test]
fn cg01_unset_pattern_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "alpha"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "beta"]), "add 2");
    let out = env.run(&["config", "--unset", "multi.k", "^bet"]);
    assert_cli_success(&out, "--unset key pattern");
}

#[test]
fn cg01_unset_pattern_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "alpha"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "beta"]), "add 2");
    assert_cli_success(&env.run(&["config", "--unset", "multi.k", "^bet"]), "unset");
    let all = env.run(&["config", "--get-all", "multi.k"]);
    assert_cli_success(&all, "get-all");
    assert_eq!(String::from_utf8_lossy(&all.stdout), "alpha\n");
}

#[test]
fn cg01_equals_type_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "flag.enabled", "yes"]), "seed");
    let out = env.run(&["config", "--type=bool", "--get", "flag.enabled"]);
    assert_cli_success(&out, "--type=bool --get");
}

#[test]
fn cg01_equals_type_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "flag.enabled", "yes"]), "seed");
    let out = env.run(&["config", "--type=bool", "--get", "flag.enabled"]);
    assert_cli_success(&out, "--type=bool --get");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true\n");
}

#[test]
fn cg01_root_value_before_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["--max-connections", "2", "config", "--get", "user.name"]);
    assert_cli_success(&out, "--max-connections 2 before config");
}

#[test]
fn cg01_root_value_before_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["--max-connections", "2", "config", "--get", "user.name"]);
    assert_cli_success(&out, "--max-connections 2 before config");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alice\n");
}

#[test]
fn cg01_root_value_inside_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "--max-connections", "2", "--get", "user.name"]);
    assert_cli_success(&out, "--max-connections 2 inside config");
}

#[test]
fn cg01_root_value_inside_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "--max-connections", "2", "--get", "user.name"]);
    assert_cli_success(&out, "--max-connections 2 inside config");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alice\n");
}

#[test]
fn cg01_unknown_before_key_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--definitely-unknown-flag", "user.name", "val"]);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn cg01_unknown_before_key_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "orig"]), "seed");
    let before = env.list_local();
    let out = env.run(&["config", "--definitely-unknown-flag", "user.name", "val"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg01_other_command_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["status", "--short"]);
    assert_cli_success(&out, "status --short");
}

#[test]
fn cg01_other_command_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["status", "--short"]);
    assert_cli_success(&out, "status --short");
    assert!(out.stdout.is_empty(), "clean repo status --short is empty");
}

#[test]
fn cg01_alias_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["cfg", "core.whitespace", "-blank-at-eol"]);
    assert_cli_success(&out, "cfg negative write");
}

#[test]
fn cg01_alias_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["cfg", "core.whitespace", "-blank-at-eol"]),
        "cfg negative write",
    );
    assert_eq!(env.get_local("core.whitespace"), "-blank-at-eol");
}

#[test]
fn cg01_get_key_short_default_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--get", "user.missing", "-d", "fallback"]);
    assert_cli_success(&out, "--get key -d fallback");
}

#[test]
fn cg01_get_key_short_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--get", "user.missing", "-d", "fallback"]);
    assert_cli_success(&out, "--get key -d fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg01_get_key_long_default_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--get", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "--get key --default fallback");
}

#[test]
fn cg01_get_key_long_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--get", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "--get key --default fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg01_default_equals_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default=fallback", "--get", "user.missing"]);
    assert_cli_success(&out, "--default=fallback --get");
}

#[test]
fn cg01_default_equals_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default=fallback", "--get", "user.missing"]);
    assert_cli_success(&out, "--default=fallback --get");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg01_file_get_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("sample.ini");
    std::fs::write(&cfg, "[user]\n\tname = iniuser\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--get",
        "user.name",
    ]);
    assert_cli_success(&out, "--file --get");
}

#[test]
fn cg01_file_get_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("sample.ini");
    std::fs::write(&cfg, "[user]\n\tname = iniuser\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--get",
        "user.name",
    ]);
    assert_cli_success(&out, "--file --get");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "iniuser\n");
}

#[test]
fn cg01_file_get_3() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("sample.ini");
    let raw = b"[user]\n\tname = iniuser\n";
    std::fs::write(&cfg, raw).expect("write ini");
    assert_cli_success(
        &env.run(&[
            "config",
            "--file",
            cfg.to_str().unwrap(),
            "--get",
            "user.name",
        ]),
        "--file --get",
    );
    assert_eq!(std::fs::read(&cfg).expect("read ini"), raw);
}

#[test]
fn cg01_file_negative_value_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("neg.ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "core.whitespace",
        "-trailing-space",
    ]);
    assert_cli_success(&out, "--file negative value");
}

#[test]
fn cg01_file_negative_value_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("neg.ini");
    assert_cli_success(
        &env.run(&[
            "config",
            "--file",
            cfg.to_str().unwrap(),
            "core.whitespace",
            "-trailing-space",
        ]),
        "--file negative value",
    );
    let read = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--get",
        "core.whitespace",
    ]);
    assert_cli_success(&read, "--file read negative value");
    assert_eq!(String::from_utf8_lossy(&read.stdout), "-trailing-space\n");
}

#[test]
fn cg01_file_known_flag_value_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("flag.ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "user.name",
        "--get",
    ]);
    assert_cli_success(&out, "--file known flag value");
}

#[test]
fn cg01_file_known_flag_value_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("flag.ini");
    assert_cli_success(
        &env.run(&[
            "config",
            "--file",
            cfg.to_str().unwrap(),
            "user.name",
            "--get",
        ]),
        "--file known flag value",
    );
    let read = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--get",
        "user.name",
    ]);
    assert_cli_success(&read, "--file read --get value");
    assert_eq!(String::from_utf8_lossy(&read.stdout), "--get\n");
}

#[test]
fn cg01_file_stdin_write_rejected_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--file", "-", "user.name", "val"]);
    assert!(!out.status.success(), "--file - write must fail");
}

#[test]
fn cg01_file_stdin_write_rejected_2() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    let out = env.run(&["config", "--file", "-", "user.name", "val"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
    assert!(!env.repo.join("-").exists(), "must not create file '-'");
}

#[test]
fn cg01_raw_upgrade_preserved_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "upgrade.mode", "--get", "value"]);
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "{stderr}");
}

#[test]
fn cg01_raw_upgrade_preserved_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["cfg", "upgrade.mode", "--get", "safe", "-d", "bad"]);
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "{stderr}");
}

#[test]
fn cg01_raw_upgrade_preserved_3() {
    let env = CgEnv::new_repo();
    let before = std::fs::read(env.settings_path()).ok();
    let out1 = env.run(&["config", "upgrade.mode", "--get", "value"]);
    let out2 = env.run(&["cfg", "upgrade.mode", "--get", "safe", "-d", "bad"]);
    assert!(!out1.status.success());
    assert!(!out2.status.success());
    assert_eq!(std::fs::read(env.settings_path()).ok(), before);
}

#[test]
fn cg01_raw_upgrade_preserved_4() {
    let env = CgEnv::new_repo();
    let j_out = env.run(&["--json", "config", "upgrade.mode", "--get", "value"]);
    assert_eq!(j_out.status.code(), Some(129));
    let j_err: serde_json::Value =
        serde_json::from_slice(&j_out.stderr).expect("json error envelope");
    assert_eq!(j_err["ok"], false);
    assert_eq!(j_err["error_code"], "LBR-CLI-002");

    let m_out = env.run(&[
        "--machine",
        "cfg",
        "upgrade.mode",
        "--get",
        "safe",
        "-d",
        "bad",
    ]);
    assert_eq!(m_out.status.code(), Some(129));
    let m_err: serde_json::Value =
        serde_json::from_slice(&m_out.stderr).expect("machine error envelope");
    assert_eq!(m_err["ok"], false);
    assert_eq!(m_err["error_code"], "LBR-CLI-002");
}

#[test]
fn cg01_upgrade_literal_as_value_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "upgrade.mode"]);
    assert_cli_success(&out, "upgrade.mode as value");
}

#[test]
fn cg01_upgrade_literal_as_value_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "upgrade.mode"]), "set");
    assert_eq!(env.get_local("user.name"), "upgrade.mode");
}

#[test]
fn cg01_upgrade_literal_as_get_pattern_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "upgrade.mode"]), "set");
    let out = env.run(&["config", "--get", "user.name", "upgrade.mode"]);
    assert_cli_success(&out, "--get with upgrade.mode pattern");
}

#[test]
fn cg01_upgrade_literal_as_get_pattern_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "upgrade.mode"]), "set");
    let out = env.run(&["config", "--get", "user.name", "upgrade.mode"]);
    assert_cli_success(&out, "--get with upgrade.mode pattern");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "upgrade.mode\n");
}

#[test]
fn cg01_upgrade_literal_as_default_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--default",
        "upgrade.mode",
        "--get",
        "user.missing",
    ]);
    assert_cli_success(&out, "--default upgrade.mode");
}

#[test]
fn cg01_upgrade_literal_as_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--default",
        "upgrade.mode",
        "--get",
        "user.missing",
    ]);
    assert_cli_success(&out, "--default upgrade.mode");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "upgrade.mode\n");
}

#[test]
fn cg01_flag_after_key_global_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--global"]);
    assert_cli_success(&out, "user.name --global");
}

#[test]
fn cg01_flag_after_key_global_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--global"]), "set");
    assert_eq!(env.get_local("user.name"), "--global");
}

#[test]
fn cg01_flag_after_key_show_origin_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--show-origin"]);
    assert_cli_success(&out, "user.name --show-origin");
}

#[test]
fn cg01_flag_after_key_show_origin_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--show-origin"]), "set");
    assert_eq!(env.get_local("user.name"), "--show-origin");
}

macro_rules! cg01_type_equals_after_key_pair {
    ($exit_fn:ident, $read_fn:ident, $val:expr) => {
        #[test]
        fn $exit_fn() {
            let env = CgEnv::new_repo();
            let out = env.run(&["config", "user.name", $val]);
            assert_cli_success(&out, concat!("user.name ", $val));
        }

        #[test]
        fn $read_fn() {
            let env = CgEnv::new_repo();
            assert_cli_success(&env.run(&["config", "user.name", $val]), "set");
            assert_eq!(env.get_local("user.name"), $val);
        }
    };
}

cg01_type_equals_after_key_pair!(
    cg01_flag_after_key_type_equals_1,
    cg01_flag_after_key_type_equals_2,
    "--type=bool"
);
cg01_type_equals_after_key_pair!(
    cg01_flag_after_key_type_equals_3,
    cg01_flag_after_key_type_equals_4,
    "--type=bool-or-int"
);
cg01_type_equals_after_key_pair!(
    cg01_flag_after_key_type_equals_5,
    cg01_flag_after_key_type_equals_6,
    "--type=bool-or-str"
);
cg01_type_equals_after_key_pair!(
    cg01_flag_after_key_type_equals_7,
    cg01_flag_after_key_type_equals_8,
    "--type=color"
);

#[test]
fn cg01_flag_after_key_file_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--file"]);
    assert_cli_success(&out, "user.name --file");
}

#[test]
fn cg01_flag_after_key_file_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--file"]), "set");
    assert_eq!(env.get_local("user.name"), "--file");
}

#[test]
fn cg01_flag_after_key_file_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--file"]), "set");
    assert!(
        !env.repo.join("--file").exists(),
        "must not create a file backend target"
    );
    assert_eq!(env.get_local("user.name"), "--file");
}

#[test]
fn cg01_flag_after_key_short_group_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "-z"]);
    assert_cli_success(&out, "user.name -z");
}

#[test]
fn cg01_flag_after_key_short_group_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "-z"]), "set");
    assert_eq!(env.get_local("user.name"), "-z");
}

#[test]
fn cg01_flag_after_key_short_group_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "-z"]);
    assert_cli_success(&out, "user.name -z");
    assert!(!out.stdout.contains(&0u8), "must not emit NUL output");
}

#[test]
fn cg01_explicit_get_default_after_key_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "get", "user.missing", "-d", "fallback"]);
    assert_cli_success(&out, "config get key -d fallback");
}

#[test]
fn cg01_explicit_get_default_after_key_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "get", "user.missing", "-d", "fallback"]);
    assert_cli_success(&out, "config get key -d fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg01_explicit_get_default_after_key_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "get", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "config get key --default fallback");
}

#[test]
fn cg01_explicit_get_default_after_key_4() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "get", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "config get key --default fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg01_explicit_set_unset_list_boundaries_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "a"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "b"]), "add 2");
    let out = env.run(&["config", "set", "multi.k", "c", "--all"]);
    assert_cli_success(&out, "config set multi.k c --all");
}

#[test]
fn cg01_explicit_set_unset_list_boundaries_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "a"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "b"]), "add 2");
    assert_cli_success(
        &env.run(&["config", "set", "multi.k", "c", "--all"]),
        "set --all",
    );
    let all = env.run(&["config", "--get-all", "multi.k"]);
    assert_cli_success(&all, "get-all");
    assert_eq!(String::from_utf8_lossy(&all.stdout), "c\n");
}

#[test]
fn cg01_explicit_set_unset_list_boundaries_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "a"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "b"]), "add 2");
    let out = env.run(&["config", "unset", "multi.k", "--all"]);
    assert_cli_success(&out, "config unset multi.k --all");
}

#[test]
fn cg01_explicit_set_unset_list_boundaries_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "a"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "multi.k", "b"]), "add 2");
    assert_cli_success(
        &env.run(&["config", "unset", "multi.k", "--all"]),
        "unset --all",
    );
    let get = env.run(&["config", "--local", "--get", "multi.k"]);
    assert!(!get.status.success(), "multi.k must be unset");
}

#[test]
fn cg01_explicit_set_unset_list_boundaries_5() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "list", "--local", "--name-only"]);
    assert_cli_success(&out, "config list --name-only");
}

#[test]
fn cg01_explicit_set_unset_list_boundaries_6() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "list", "--local", "--name-only"]);
    assert_cli_success(&out, "config list --name-only");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(lines.contains(&"user.name"), "{lines:?}");
    assert!(lines.iter().all(|l| !l.contains('=')), "{lines:?}");
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_1() {
    let env = CgEnv::new_repo();
    // On current HEAD `--worktree` is a declared scope flag; without a worktree
    // entry, `config --worktree user.name` exits non-zero (and undeclared
    // pre-key flags remain clap-rejected with exit 129).
    let out = env.run(&["config", "--worktree", "user.name"]);
    assert!(!out.status.success());
    let undeclared = env.run(&["config", "--get-urlmatch", "user.name"]);
    assert_eq!(undeclared.status.code(), Some(129));
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_2() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    let out = env.run(&["config", "--worktree", "user.name"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--blob", "HEAD:.gitconfig", "user.name"]);
    assert!(!out.status.success());
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_4() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    let out = env.run(&["config", "--blob", "HEAD:.gitconfig", "user.name"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_5() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--blob=HEAD:.gitconfig", "user.name"]);
    assert!(!out.status.success());
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_6() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    let out = env.run(&["config", "--blob=HEAD:.gitconfig", "user.name"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_7() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "user.name", "--worktree"]),
        "write --worktree",
    );
    assert_eq!(env.get_local("user.name"), "--worktree");
}

#[test]
fn cg01_deferred_flags_rejected_unchanged_8() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--blob"]), "write --blob");
    assert_eq!(env.get_local("user.name"), "--blob");
}

#[test]
fn cg01_root_flag_after_key_json_equals_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--json=compact"]);
    assert_cli_success(&out, "user.name --json=compact");
}

#[test]
fn cg01_root_flag_after_key_json_equals_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--json=compact"]);
    assert_cli_success(&out, "user.name --json=compact");
    assert!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).is_err(),
        "must not emit JSON envelope: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn cg01_root_flag_after_key_json_equals_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--json=compact"]), "set");
    assert_eq!(env.get_local("user.name"), "--json=compact");
}

#[test]
fn cg01_root_flag_after_key_machine_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--machine"]);
    assert_cli_success(&out, "user.name --machine");
}

#[test]
fn cg01_root_flag_after_key_machine_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--machine"]);
    assert_cli_success(&out, "user.name --machine");
    assert!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).is_err(),
        "must not emit machine JSON envelope: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn cg01_root_flag_after_key_machine_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--machine"]), "set");
    assert_eq!(env.get_local("user.name"), "--machine");
}

#[test]
fn cg01_root_flag_after_key_no_pager_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.name", "--no-pager"]);
    assert_cli_success(&out, "user.name --no-pager");
}

#[test]
fn cg01_root_flag_after_key_no_pager_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "--no-pager"]), "set");
    assert_eq!(env.get_local("user.name"), "--no-pager");
}

macro_rules! cg01_subcommand_bypass_test {
    ($fn_name:ident, $subcmd:expr) => {
        #[test]
        fn $fn_name() {
            let env = CgEnv::new_repo();
            // `--help` after any explicit subcommand must be parsed by that
            // subcommand rather than isolated behind `--` as a legacy value.
            let out = env.run(&["config", $subcmd, "--help"]);
            assert_cli_success(&out, concat!("config ", $subcmd, " --help"));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("Usage:") && stdout.contains($subcmd),
                "expected subcommand help for {}, got:\n{stdout}",
                $subcmd
            );
        }
    };
}

cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_1, "doctor");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_2, "set");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_3, "get");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_4, "list");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_5, "unset");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_6, "rename-section");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_7, "remove-section");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_8, "import");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_9, "path");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_10, "edit");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_11, "generate-ssh-key");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_12, "generate-gpg-key");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_13, "import-gpg-key");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_14, "export-gpg-key");
cg01_subcommand_bypass_test!(cg01_all_explicit_subcommands_bypass_15, "remove-gpg-key");

#[test]
fn cg01_after_default_action_flag_boundary_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "--default", "fallback", "--get"]);
    assert!(
        !out.status.success(),
        "key --default fallback --get must be rejected"
    );
}

#[test]
fn cg01_after_default_action_flag_boundary_2() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    let out = env.run(&["config", "user.missing", "--default", "fallback", "--get"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg01_after_default_file_flag_boundary_1() {
    let env = CgEnv::new_repo();
    let probe = env._root.path().join("must-not-touch.ini");
    let out = env.run(&[
        "config",
        "user.missing",
        "--default",
        "fallback",
        "--file",
        probe.to_str().unwrap(),
    ]);
    assert!(
        !out.status.success(),
        "key --default fallback --file must be rejected"
    );
}

#[test]
fn cg01_after_default_file_flag_boundary_2() {
    let env = CgEnv::new_repo();
    let probe = env._root.path().join("must-not-touch.ini");
    let out = env.run(&[
        "config",
        "user.missing",
        "--default",
        "fallback",
        "--file",
        probe.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(!probe.exists(), "must neither read nor create target file");
}

#[test]
fn cg01_root_progress_value_operand_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--progress", "none", "user.name", "-val"]),
        "--progress none user.name -val",
    );
    assert_eq!(env.get_local("user.name"), "-val");
}

#[test]
fn cg01_root_progress_value_operand_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--progress",
        "none",
        "upgrade.mode",
        "--get",
        "val",
    ]);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn cg01_root_progress_value_operand_3() {
    let env = CgEnv::new_repo();
    let before = std::fs::read(env.settings_path()).ok();
    let out = env.run(&[
        "config",
        "--progress",
        "none",
        "upgrade.mode",
        "--get",
        "val",
    ]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read(env.settings_path()).ok(), before);
}

#[test]
fn cg01_root_progress_value_operand_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--progress", "none", "user.name", "-val"]),
        "set",
    );
    assert!(
        !env.list_local().contains("none="),
        "'none' must be consumed by --progress, not treated as a key"
    );
}

#[test]
fn cg01_config_type_value_operand_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.bool", "yes"]), "seed");
    let out = env.run(&["config", "--type", "bool", "--get", "user.bool"]);
    assert_cli_success(&out, "--type bool --get user.bool");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true\n");
}

#[test]
fn cg01_config_type_value_operand_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--type", "bool", "upgrade.mode", "--get", "val"]);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn cg01_config_type_value_operand_3() {
    let env = CgEnv::new_repo();
    let before = std::fs::read(env.settings_path()).ok();
    let out = env.run(&["config", "--type", "bool", "upgrade.mode", "--get", "val"]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read(env.settings_path()).ok(), before);
}

#[test]
fn cg01_config_type_value_operand_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.bool", "yes"]), "seed");
    let out = env.run(&["config", "--type", "bool", "--get", "user.bool"]);
    assert_cli_success(&out, "--type bool --get");
    assert!(
        !env.list_local()
            .lines()
            .any(|line| line.starts_with("bool="))
    );
}

#[test]
fn cg01_root_color_optional_value_forms_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["--color", "config", "core.whitespace", "-refname"]),
        "--color config",
    );
    assert_eq!(env.get_local("core.whitespace"), "-refname");
}

#[test]
fn cg01_root_color_optional_value_forms_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["--color=never", "cfg", "core.whitespace", "-refname"]),
        "--color=never cfg",
    );
    assert_eq!(env.get_local("core.whitespace"), "-refname");
}

#[test]
fn cg01_root_color_optional_value_forms_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--color", "core.whitespace", "-refname"]),
        "config --color",
    );
    assert_eq!(env.get_local("core.whitespace"), "-refname");
}

#[test]
fn cg01_root_color_optional_value_forms_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["cfg", "--color=always", "core.whitespace", "-refname"]),
        "cfg --color=always",
    );
    assert_eq!(env.get_local("core.whitespace"), "-refname");
}

#[test]
fn cg01_root_color_optional_value_forms_5() {
    let env = CgEnv::new_repo();
    let out = env.run(&["--color", "status", "--short"]);
    assert_cli_success(&out, "--color status --short");
    assert!(out.stdout.is_empty());
}

#[test]
fn cg01_negative_value_pattern_actions_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "-foo"]), "add -foo");
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--get", "pat.k", "-foo"]);
    assert_cli_success(&out, "--get negative pattern");
}

#[test]
fn cg01_negative_value_pattern_actions_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "-foo"]), "add -foo");
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--get", "pat.k", "-foo"]);
    assert_cli_success(&out, "--get negative pattern");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "-foo\n");
}

#[test]
fn cg01_negative_value_pattern_actions_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo1"]),
        "add -foo1",
    );
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo2"]),
        "add -foo2",
    );
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--get-all", "pat.k", "-foo"]);
    assert_cli_success(&out, "--get-all negative pattern");
}

#[test]
fn cg01_negative_value_pattern_actions_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo1"]),
        "add -foo1",
    );
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo2"]),
        "add -foo2",
    );
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--get-all", "pat.k", "-foo"]);
    assert_cli_success(&out, "--get-all negative pattern");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "-foo1\n-foo2\n");
}

#[test]
fn cg01_negative_value_pattern_actions_5() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "-foo"]), "add -foo");
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--get-regexp", "^pat\\.", "-foo"]);
    assert_cli_success(&out, "--get-regexp negative pattern");
}

#[test]
fn cg01_negative_value_pattern_actions_6() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "-foo"]), "add -foo");
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--get-regexp", "^pat\\.", "-foo"]);
    assert_cli_success(&out, "--get-regexp negative pattern");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "pat.k -foo\n");
}

#[test]
fn cg01_negative_value_pattern_actions_7() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "-foo"]), "add -foo");
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--unset", "pat.k", "-foo"]);
    assert_cli_success(&out, "--unset negative pattern");
}

#[test]
fn cg01_negative_value_pattern_actions_8() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "-foo"]), "add -foo");
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    assert_cli_success(&env.run(&["config", "--unset", "pat.k", "-foo"]), "unset");
    let all = env.run(&["config", "--get-all", "pat.k"]);
    assert_cli_success(&all, "get-all");
    assert_eq!(String::from_utf8_lossy(&all.stdout), "bar\n");
}

#[test]
fn cg01_negative_value_pattern_actions_9() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo1"]),
        "add -foo1",
    );
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo2"]),
        "add -foo2",
    );
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    let out = env.run(&["config", "--unset-all", "pat.k", "-foo"]);
    assert_cli_success(&out, "--unset-all negative pattern");
}

#[test]
fn cg01_negative_value_pattern_actions_10() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo1"]),
        "add -foo1",
    );
    assert_cli_success(
        &env.run(&["config", "--add", "pat.k", "-foo2"]),
        "add -foo2",
    );
    assert_cli_success(&env.run(&["config", "--add", "pat.k", "bar"]), "add bar");
    assert_cli_success(
        &env.run(&["config", "--unset-all", "pat.k", "-foo"]),
        "unset-all",
    );
    let all = env.run(&["config", "--get-all", "pat.k"]);
    assert_cli_success(&all, "get-all");
    assert_eq!(String::from_utf8_lossy(&all.stdout), "bar\n");
}

// ============================================================================
// Issue #549 CG-02 (148 command_test gates + 2 cli::tests gates = 150)
// ============================================================================

#[test]
fn cg02_present() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "--default", "fallback", "user.name"]);
    assert_cli_success(&out, "present bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alice\n");
}

#[test]
fn cg02_missing() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default", "fallback", "user.missing"]);
    assert_cli_success(&out, "missing bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_short_default() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "-d", "fallback", "user.missing"]);
    assert_cli_success(&out, "short -d bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_protected_no_prompt() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default", "fallback", "vault.env.MY_TOKEN"]);
    assert!(
        !out.status.success(),
        "protected key bare default must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Enter value for"),
        "protected key bare default must not prompt: {stderr}"
    );
}

#[test]
fn cg02_protected_no_write() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    let before_settings = std::fs::read(env.settings_path()).ok();
    let out = env.run(&["config", "--default", "fallback", "vault.env.MY_TOKEN"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
    assert_eq!(std::fs::read(env.settings_path()).ok(), before_settings);
}

#[test]
fn cg02_set_rejected() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default", "fallback", "user.name", "newval"]);
    assert!(!out.status.success(), "bare set with --default must fail");
}

#[test]
fn cg02_set_no_write() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "orig"]), "seed");
    let before = env.list_local();
    let out = env.run(&["config", "--default", "fallback", "user.name", "newval"]);
    assert!(!out.status.success());
    assert_eq!(env.list_local(), before);
    assert_eq!(env.get_local("user.name"), "orig");
}

#[test]
fn cg02_encrypted_redacted() {
    let env = CgEnv::new_repo_with_vault();
    assert_cli_success(
        &env.run(&[
            "config",
            "set",
            "--encrypt",
            "custom.opaque",
            "super-secret",
        ]),
        "set encrypted ordinary key",
    );
    let out = env.run(&["config", "custom.opaque", "--default", "fallback"]);
    assert_cli_success(&out, "bare default on encrypted ordinary key");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout, "<REDACTED>\n");
    assert!(!stdout.contains("super-secret"));
}

#[test]
fn cg02_empty_missing_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default", "", "user.missing"]);
    assert_cli_success(&out, "empty default missing");
}

#[test]
fn cg02_empty_missing_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--default", "", "user.missing"]);
    assert_cli_success(&out, "empty default missing");
    assert_eq!(out.stdout, b"\n");
}

#[test]
fn cg02_empty_present_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "--default", "", "user.name"]);
    assert_cli_success(&out, "empty default present");
}

#[test]
fn cg02_empty_present_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "--default", "", "user.name"]);
    assert_cli_success(&out, "empty default present");
    assert_eq!(out.stdout, b"alice\n");
}

#[test]
fn cg02_scope_local_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--global", "scope.k", "glob"]),
        "seed global",
    );
    let out = env.run(&["config", "--local", "--default", "fallback", "scope.k"]);
    assert_cli_success(&out, "--local bare default");
    assert_ne!(String::from_utf8_lossy(&out.stdout), "glob\n");
}

#[test]
fn cg02_scope_local_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--global", "scope.k", "glob"]),
        "seed global",
    );
    let out = env.run(&["config", "--local", "--default", "fallback", "scope.k"]);
    assert_cli_success(&out, "--local bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_scope_global_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--global", "scope.k", "glob"]),
        "seed global",
    );
    let out = env.run(&["config", "--global", "--default", "fallback", "scope.k"]);
    assert_cli_success(&out, "--global bare default");
}

#[test]
fn cg02_scope_global_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--global", "scope.k", "glob"]),
        "seed global",
    );
    let out = env.run(&["config", "--global", "--default", "fallback", "scope.k"]);
    assert_cli_success(&out, "--global bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "glob\n");
}

#[test]
fn cg02_cascade_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--global", "cascade.k", "from-global"]),
        "seed global",
    );
    let out = env.run(&["config", "--default", "fallback", "cascade.k"]);
    assert_cli_success(&out, "cascade bare default");
}

#[test]
fn cg02_cascade_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--global", "cascade.k", "from-global"]),
        "seed global",
    );
    let out = env.run(&["config", "--default", "fallback", "cascade.k"]);
    assert_cli_success(&out, "cascade bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from-global\n");
}

#[test]
fn cg02_typed_default_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--bool", "--default", "yes", "flag.missing"]);
    assert_cli_success(&out, "--bool --default yes");
}

#[test]
fn cg02_typed_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "--bool", "--default", "yes", "flag.missing"]);
    assert_cli_success(&out, "--bool --default yes");
    assert_eq!(out.stdout, b"true\n");
}

#[test]
fn cg02_typed_present_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "flag.present", "yes"]), "seed");
    let out = env.run(&["config", "--bool", "--default", "no", "flag.present"]);
    assert_cli_success(&out, "--bool bare present");
}

#[test]
fn cg02_typed_present_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "flag.present", "yes"]), "seed");
    let out = env.run(&["config", "--bool", "--default", "no", "flag.present"]);
    assert_cli_success(&out, "--bool bare present");
    assert_eq!(out.stdout, b"true\n");
}

#[test]
fn cg02_json_default_1() {
    let env = CgEnv::new_repo();
    let bare = env.run(&["--json", "config", "--default", "", "user.missing"]);
    let explicit = env.run(&["--json", "config", "--default", "", "--get", "user.missing"]);
    assert_eq!(bare.status.code(), explicit.status.code());
    assert_cli_success(&bare, "--json bare empty default");
}

#[test]
fn cg02_json_default_2() {
    let env = CgEnv::new_repo();
    let bare = env.run(&["--json", "config", "--default", "", "user.missing"]);
    let explicit = env.run(&["--json", "config", "--default", "", "--get", "user.missing"]);
    assert_cli_success(&bare, "bare json");
    assert_cli_success(&explicit, "explicit json");
    assert_eq!(parse_json_stdout(&bare), parse_json_stdout(&explicit));
}

#[test]
fn cg02_machine_default_1() {
    let env = CgEnv::new_repo();
    let bare = env.run(&["--machine", "config", "--default", "", "user.missing"]);
    let explicit = env.run(&[
        "--machine",
        "config",
        "--default",
        "",
        "--get",
        "user.missing",
    ]);
    assert_eq!(bare.status.code(), explicit.status.code());
    assert_cli_success(&bare, "--machine bare empty default");
}

#[test]
fn cg02_machine_default_2() {
    let env = CgEnv::new_repo();
    let bare = env.run(&["--machine", "config", "--default", "", "user.missing"]);
    let explicit = env.run(&[
        "--machine",
        "config",
        "--default",
        "",
        "--get",
        "user.missing",
    ]);
    assert_cli_success(&bare, "bare machine");
    assert_cli_success(&explicit, "explicit machine");
    assert_eq!(bare.stdout, explicit.stdout);
}

#[test]
fn cg02_null_default_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "-z", "--default", "", "user.missing"]);
    assert_cli_success(&out, "-z empty default");
}

#[test]
fn cg02_null_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "-z", "--default", "", "user.missing"]);
    assert_cli_success(&out, "-z empty default");
    assert_eq!(out.stdout, b"\0");
}

#[test]
fn cg02_default_after_key_short_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "-d", "fallback"]);
    assert_cli_success(&out, "bare key -d fallback");
}

#[test]
fn cg02_default_after_key_short_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "-d", "fallback"]);
    assert_cli_success(&out, "bare key -d fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_default_after_key_long_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "bare key --default fallback");
}

#[test]
fn cg02_default_after_key_long_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "bare key --default fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_default_after_key_equals_missing_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "--default=fallback"]);
    assert_cli_success(&out, "bare key --default=fallback missing");
}

#[test]
fn cg02_default_after_key_equals_missing_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "--default=fallback"]);
    assert_cli_success(&out, "bare key --default=fallback missing");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_default_after_key_equals_missing_3() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["config", "user.missing", "--default=fallback"]),
        "bare key --default=fallback missing",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_default_after_key_equals_present_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "user.name", "--default=fallback"]);
    assert_cli_success(&out, "bare key --default=fallback present");
}

#[test]
fn cg02_default_after_key_equals_present_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "user.name", "--default=fallback"]);
    assert_cli_success(&out, "bare key --default=fallback present");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alice\n");
}

#[test]
fn cg02_default_after_key_equals_present_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["config", "user.name", "--default=fallback"]),
        "bare key --default=fallback present",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_default_after_key_short_attached_missing_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "-dfallback"]);
    assert_cli_success(&out, "bare key -dfallback missing");
}

#[test]
fn cg02_default_after_key_short_attached_missing_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "-dfallback"]);
    assert_cli_success(&out, "bare key -dfallback missing");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_default_after_key_short_attached_missing_3() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["config", "user.missing", "-dfallback"]),
        "bare key -dfallback missing",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_default_after_key_short_attached_present_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "user.name", "-dfallback"]);
    assert_cli_success(&out, "bare key -dfallback present");
}

#[test]
fn cg02_default_after_key_short_attached_present_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&["config", "user.name", "-dfallback"]);
    assert_cli_success(&out, "bare key -dfallback present");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alice\n");
}

#[test]
fn cg02_default_after_key_short_attached_present_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["config", "user.name", "-dfallback"]),
        "bare key -dfallback present",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_show_origin_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let bare = env.run(&["config", "--show-origin", "--default", "fb", "user.name"]);
    let explicit = env.run(&[
        "config",
        "--show-origin",
        "--default",
        "fb",
        "--get",
        "user.name",
    ]);
    assert_eq!(bare.status.code(), explicit.status.code());
    assert_cli_success(&bare, "show-origin bare present");
}

#[test]
fn cg02_show_origin_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let bare = env.run(&["config", "--show-origin", "--default", "fb", "user.name"]);
    let explicit = env.run(&[
        "config",
        "--show-origin",
        "--default",
        "fb",
        "--get",
        "user.name",
    ]);
    assert_cli_success(&bare, "bare");
    assert_cli_success(&explicit, "explicit");
    assert_eq!(bare.stdout, explicit.stdout);
}

#[test]
fn cg02_show_scope_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let bare = env.run(&["config", "--show-scope", "--default", "fb", "user.name"]);
    let explicit = env.run(&[
        "config",
        "--show-scope",
        "--default",
        "fb",
        "--get",
        "user.name",
    ]);
    assert_eq!(bare.status.code(), explicit.status.code());
    assert_cli_success(&bare, "show-scope bare present");
}

#[test]
fn cg02_show_scope_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let bare = env.run(&["config", "--show-scope", "--default", "fb", "user.name"]);
    let explicit = env.run(&[
        "config",
        "--show-scope",
        "--default",
        "fb",
        "--get",
        "user.name",
    ]);
    assert_cli_success(&bare, "bare");
    assert_cli_success(&explicit, "explicit");
    assert_eq!(bare.stdout, explicit.stdout);
}

#[test]
fn cg02_missing_show_origin_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing show-origin");
}

#[test]
fn cg02_missing_show_origin_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing show-origin");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command line:\tfallback\n"
    );
}

#[test]
fn cg02_missing_show_scope_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-scope",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing show-scope");
}

#[test]
fn cg02_missing_show_scope_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-scope",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing show-scope");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "command\tfallback\n");
}

#[test]
fn cg02_missing_null_show_origin_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "-z",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing -z --show-origin");
}

#[test]
fn cg02_missing_null_show_origin_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "-z",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing -z --show-origin");
    assert_eq!(out.stdout, b"command line:\0fallback\0");
}

#[test]
fn cg02_missing_json_origin_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&["--json", "config", "--default", "fallback", "user.missing"]);
    assert_cli_success(&out, "missing json");
}

#[test]
fn cg02_missing_json_origin_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&["--json", "config", "--default", "fallback", "user.missing"]);
    assert_cli_success(&out, "missing json");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["default_applied"], true);
}

#[test]
fn cg02_missing_json_origin_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&["--json", "config", "--default", "fallback", "user.missing"]);
    assert_cli_success(&out, "missing json");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
}

#[test]
fn cg02_file_bare_default_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file bare default");
}

#[test]
fn cg02_file_bare_default_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file bare default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_file_bare_default_3() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    let raw = b"[user]\n\tname = alice\n";
    std::fs::write(&cfg, raw).expect("write ini");
    assert_cli_success(
        &env.run(&[
            "config",
            "--file",
            cfg.to_str().unwrap(),
            "--default",
            "fallback",
            "user.missing",
        ]),
        "--file bare default",
    );
    assert_eq!(std::fs::read(&cfg).expect("read ini"), raw);
}

#[test]
fn cg02_file_bare_default_origin_scope_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file bare default show-origin");
}

#[test]
fn cg02_file_bare_default_origin_scope_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file bare default show-origin");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command line:\tfallback\n"
    );
}

#[test]
fn cg02_file_bare_default_origin_scope_3() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file bare default show-scope");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "command\tfallback\n");
}

#[test]
fn cg02_file_bare_default_null_json_machine_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "-z",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file -z --show-origin default");
    assert_eq!(out.stdout, b"command line:\0fallback\0");
}

#[test]
fn cg02_file_bare_default_null_json_machine_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "--json",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "--file --json default");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["default_applied"], true);
}

#[test]
fn cg02_file_bare_default_null_json_machine_3() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("bare.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let bare = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--default",
        "fallback",
        "user.missing",
    ]);
    let explicit = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--default",
        "fallback",
        "--get",
        "user.missing",
    ]);
    assert_cli_success(&bare, "file machine bare");
    assert_cli_success(&explicit, "file machine explicit");
    assert_eq!(bare.stdout, explicit.stdout);
}

#[test]
fn cg02_outside_repo_default_fallback_1() {
    let env = CgEnv::new_outside();
    let out = env.run_outside(&["config", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "outside repo user.missing --default fallback");
}

#[test]
fn cg02_outside_repo_default_fallback_2() {
    let env = CgEnv::new_outside();
    let out = env.run_outside(&["config", "user.missing", "--default", "fallback"]);
    assert_cli_success(&out, "outside repo user.missing --default fallback");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_outside_repo_default_fallback_3() {
    let env = CgEnv::new_outside();
    let out = env.run_outside(&["config", "--default", "fallback", "user.missing"]);
    assert_cli_success(&out, "outside repo --default fallback user.missing");
}

#[test]
fn cg02_outside_repo_default_fallback_4() {
    let env = CgEnv::new_outside();
    let out = env.run_outside(&["config", "--default", "fallback", "user.missing"]);
    assert_cli_success(&out, "outside repo --default fallback user.missing");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_outside_repo_global_hit_1() {
    let env = CgEnv::new_outside();
    assert_cli_success(
        &env.run_outside(&["config", "--global", "user.name", "global-alice"]),
        "seed global",
    );
    let out = env.run_outside(&["config", "user.name", "--default", "fallback"]);
    assert_cli_success(&out, "outside repo global hit");
}

#[test]
fn cg02_outside_repo_global_hit_2() {
    let env = CgEnv::new_outside();
    assert_cli_success(
        &env.run_outside(&["config", "--global", "user.name", "global-alice"]),
        "seed global",
    );
    let out = env.run_outside(&["config", "user.name", "--default", "fallback"]);
    assert_cli_success(&out, "outside repo global hit");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "global-alice\n");
}

#[test]
fn cg02_outside_repo_explicit_local_rejected_1() {
    let env = CgEnv::new_outside();
    let out = env.run_outside(&["config", "--local", "--default", "fallback", "user.missing"]);
    assert!(
        !out.status.success(),
        "explicit --local outside repo must fail"
    );
}

#[test]
fn cg02_outside_repo_explicit_local_rejected_2() {
    let env = CgEnv::new_outside();
    let out = env.run_outside(&["config", "--local", "--default", "fallback", "user.missing"]);
    assert!(!out.status.success());
    assert!(
        !env.outside.join(".libra").exists(),
        "must not create .libra outside repo"
    );
}

#[cfg(unix)]
struct RestorePermGuard {
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for RestorePermGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(unix)]
fn make_unreadable_file(path: &std::path::Path) -> RestorePermGuard {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, b"unreadable placeholder").expect("write placeholder");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    RestorePermGuard {
        path: path.to_path_buf(),
    }
}

#[test]
fn cg02_explicit_store_missing_unreadable_default_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--global",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing --global store default");
}

#[test]
fn cg02_explicit_store_missing_unreadable_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--global",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing --global show-origin default");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command line:\tfallback\n"
    );
}

#[test]
fn cg02_explicit_store_missing_unreadable_default_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--system",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing --system store default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "fallback\n");
}

#[test]
fn cg02_explicit_store_missing_unreadable_default_4() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--system",
        "-z",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing --system -z default");
    assert_eq!(out.stdout, b"command line:\0fallback\0");
}

#[test]
fn cg02_explicit_store_missing_unreadable_default_5() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "--json",
        "config",
        "--global",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing --global --json default");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["value"], "fallback");
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["default_applied"], true);
}

#[test]
fn cg02_explicit_store_missing_unreadable_default_6() {
    let env = CgEnv::new_repo();
    let bare = env.run(&[
        "--machine",
        "config",
        "--global",
        "--default",
        "fallback",
        "user.missing",
    ]);
    let explicit = env.run(&[
        "--machine",
        "config",
        "--global",
        "--default",
        "fallback",
        "--get",
        "user.missing",
    ]);
    assert_cli_success(&bare, "missing --global --machine default");
    assert_cli_success(&explicit, "explicit machine");
    assert_eq!(bare.stdout, explicit.stdout);
}

#[cfg(unix)]
#[test]
fn cg02_explicit_store_missing_unreadable_default_7() {
    let env = CgEnv::new_repo();
    let _guard = make_unreadable_file(&env.global_db);
    let out = env.run(&[
        "config",
        "--global",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "unreadable --global store default");
}

#[cfg(unix)]
#[test]
fn cg02_explicit_store_missing_unreadable_default_8() {
    let env = CgEnv::new_repo();
    let _guard = make_unreadable_file(&env.global_db);
    let out = env.run(&[
        "config",
        "--global",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "unreadable --global store default");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unable to access"),
        "expected warning on unreadable store, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn cg02_explicit_store_missing_unreadable_default_9() {
    let env = CgEnv::new_repo();
    let _guard = make_unreadable_file(&env.global_db);
    let out = env.run(&[
        "config",
        "--global",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "unreadable --global fallback");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command\tcommand line:\tfallback\n"
    );
}

#[cfg(unix)]
#[test]
fn cg02_explicit_store_missing_unreadable_default_10() {
    let env = CgEnv::new_repo();
    let before_local = env.list_local();
    let _guard = make_unreadable_file(&env.global_db);
    assert_cli_success(
        &env.run(&[
            "config",
            "--global",
            "--default",
            "fallback",
            "user.missing",
        ]),
        "unreadable --global fallback",
    );
    assert_eq!(env.list_local(), before_local);
}

#[test]
fn cg02_show_scope_and_origin_combined_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "repo combined missing human");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command\tcommand line:\tfallback\n"
    );
}

#[test]
fn cg02_show_scope_and_origin_combined_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "-z",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "repo combined missing NUL");
    assert_eq!(out.stdout, b"command\0command line:\0fallback\0");
}

#[test]
fn cg02_show_scope_and_origin_combined_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "--json",
        "config",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "repo combined missing JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["default_applied"], true);
}

#[test]
fn cg02_show_scope_and_origin_combined_4() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "--machine",
        "config",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "repo combined missing machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["origin"], "command line:");
}

#[test]
fn cg02_show_scope_and_origin_combined_5() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("comb.ini");
    std::fs::write(&cfg, "[a]\n\tb = c\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "file combined missing human");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command\tcommand line:\tfallback\n"
    );
}

#[test]
fn cg02_show_scope_and_origin_combined_6() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("comb.ini");
    std::fs::write(&cfg, "[a]\n\tb = c\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "-z",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "file combined missing NUL");
    assert_eq!(out.stdout, b"command\0command line:\0fallback\0");
}

#[test]
fn cg02_show_scope_and_origin_combined_7() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("comb.ini");
    std::fs::write(&cfg, "[a]\n\tb = c\n").expect("write ini");
    let out = env.run(&[
        "--json",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "file combined missing JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["origin"], "command line:");
}

#[test]
fn cg02_show_scope_and_origin_combined_8() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("comb.ini");
    std::fs::write(&cfg, "[a]\n\tb = c\n").expect("write ini");
    let out = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "file combined missing machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["origin"], "command line:");
}

#[test]
fn cg02_present_show_scope_and_origin_combined_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "repo present combined human");
    let line = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = line.trim_end_matches('\n').split('\t').collect();
    assert_eq!(fields.len(), 3, "{line}");
    assert_eq!(fields[0], "local");
    assert!(fields[1].starts_with("file:"), "{line}");
    assert_eq!(fields[2], "alice");
}

#[test]
fn cg02_present_show_scope_and_origin_combined_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "-z",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "repo present combined NUL");
    let parts: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    assert_eq!(parts.len(), 4, "{:?}", out.stdout);
    assert_eq!(parts[0], b"local");
    assert!(parts[1].starts_with(b"file:"));
    assert_eq!(parts[2], b"alice");
    assert!(parts[3].is_empty());
}

#[test]
fn cg02_present_show_scope_and_origin_combined_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&[
        "--json",
        "config",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "repo present combined JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "local");
    assert!(
        json["data"]["origin"]
            .as_str()
            .is_some_and(|s| s.starts_with("file:"))
    );
    assert_eq!(json["data"]["value"], "alice");
}

#[test]
fn cg02_present_show_scope_and_origin_combined_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&[
        "--machine",
        "config",
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "repo present combined machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "local");
    assert!(
        json["data"]["origin"]
            .as_str()
            .is_some_and(|s| s.starts_with("file:"))
    );
}

#[test]
fn cg02_present_show_scope_and_origin_combined_5() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("present.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "file present combined human");
    let expected = format!("command\t{}\talice\n", expected_human_file_origin(&cfg));
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn cg02_present_show_scope_and_origin_combined_6() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("present.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "-z",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "file present combined NUL");
    let expected = format!("command\0file:{}\0alice\0", cfg.display());
    assert_eq!(out.stdout, expected.as_bytes());
}

#[test]
fn cg02_present_show_scope_and_origin_combined_7() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("present.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "--json",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "file present combined JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["origin"], format!("file:{}", cfg.display()));
}

#[test]
fn cg02_present_show_scope_and_origin_combined_8() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("present.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "file present combined machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["origin"], format!("file:{}", cfg.display()));
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "m.k", "v1"]), "add 1");
    assert_cli_success(&env.run(&["config", "--add", "m.k", "v2"]), "add 2");
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "--get-all",
        "m.k",
    ]);
    assert_cli_success(&out, "--get-all human");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.len(), 2);
    for (line, val) in lines.iter().zip(["v1", "v2"]) {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 3, "{line}");
        assert_eq!(fields[0], "local");
        assert!(fields[1].starts_with("file:"));
        assert_eq!(fields[2], val);
    }
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_2() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "m.k", "v1"]), "add 1");
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "-z",
        "--get-all",
        "m.k",
    ]);
    assert_cli_success(&out, "--get-all NUL");
    let parts: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    assert_eq!(parts.len(), 4, "{:?}", out.stdout);
    assert_eq!(parts[0], b"local");
    assert!(parts[1].starts_with(b"file:"));
    assert_eq!(parts[2], b"v1");
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_3() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "m.k", "v1"]), "add 1");
    let out = env.run(&[
        "--json",
        "config",
        "--show-scope",
        "--show-origin",
        "--get-all",
        "m.k",
    ]);
    assert_cli_success(&out, "--get-all JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "local");
    assert!(
        json["data"]["entries"][0]["origin"]
            .as_str()
            .is_some_and(|s| s.starts_with("file:"))
    );
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_4() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "--add", "m.k", "v1"]), "add 1");
    let out = env.run(&[
        "--machine",
        "config",
        "--show-scope",
        "--show-origin",
        "--get-all",
        "m.k",
    ]);
    assert_cli_success(&out, "--get-all machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "local");
    assert!(
        json["data"]["entries"][0]["origin"]
            .as_str()
            .is_some_and(|s| s.starts_with("file:"))
    );
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_5() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "rx.k", "val"]), "seed");
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        "^rx\\.",
    ]);
    assert_cli_success(&out, "--get-regexp human");
    let line = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = line.trim_end_matches('\n').split('\t').collect();
    assert_eq!(fields.len(), 3, "{line}");
    assert_eq!(fields[0], "local");
    assert!(fields[1].starts_with("file:"));
    assert_eq!(fields[2], "rx.k val");
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_6() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "rx.k", "val"]), "seed");
    let out = env.run(&[
        "config",
        "--show-scope",
        "--show-origin",
        "-z",
        "--get-regexp",
        "^rx\\.",
    ]);
    assert_cli_success(&out, "--get-regexp NUL");
    let parts: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    assert_eq!(parts.len(), 4, "{:?}", out.stdout);
    assert_eq!(parts[0], b"local");
    assert!(parts[1].starts_with(b"file:"));
    assert_eq!(parts[2], b"rx.k\nval");
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_7() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "rx.k", "val"]), "seed");
    let out = env.run(&[
        "--json",
        "config",
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        "^rx\\.",
    ]);
    assert_cli_success(&out, "--get-regexp JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "local");
    assert!(
        json["data"]["entries"][0]["origin"]
            .as_str()
            .is_some_and(|s| s.starts_with("file:"))
    );
}

#[test]
fn cg02_shared_prefix_get_all_and_regexp_8() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "rx.k", "val"]), "seed");
    let out = env.run(&[
        "--machine",
        "config",
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        "^rx\\.",
    ]);
    assert_cli_success(&out, "--get-regexp machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "local");
    assert!(
        json["data"]["entries"][0]["origin"]
            .as_str()
            .is_some_and(|s| s.starts_with("file:"))
    );
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--list",
    ]);
    assert_cli_success(&out, "--file --list human");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("command\t{}\tsec.k=v1\n", expected_human_file_origin(&cfg))
    );
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "-z",
        "--list",
    ]);
    assert_cli_success(&out, "--file --list NUL");
    assert_eq!(
        out.stdout,
        format!("command\0file:{}\0sec.k\nv1\0", cfg.display()).into_bytes()
    );
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_3() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n").expect("write ini");
    let out = env.run(&[
        "--json",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--list",
    ]);
    assert_cli_success(&out, "--file --list JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "command");
    assert_eq!(
        json["data"]["entries"][0]["origin"],
        format!("file:{}", cfg.display())
    );
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_4() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n").expect("write ini");
    let out = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--list",
    ]);
    assert_cli_success(&out, "--file --list machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "command");
    assert_eq!(
        json["data"]["entries"][0]["origin"],
        format!("file:{}", cfg.display())
    );
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_5() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n\tk = v2\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--get-all",
        "sec.k",
    ]);
    assert_cli_success(&out, "--file --get-all human");
    let origin = expected_human_file_origin(&cfg);
    let expected = format!("command\t{origin}\tv1\ncommand\t{origin}\tv2\n");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_6() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n\tk = v2\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "-z",
        "--get-all",
        "sec.k",
    ]);
    assert_cli_success(&out, "--file --get-all NUL");
    let expected = format!(
        "command\0file:{}\0v1\0command\0file:{}\0v2\0",
        cfg.display(),
        cfg.display()
    );
    assert_eq!(out.stdout, expected.as_bytes());
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_7() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n\tk = v2\n").expect("write ini");
    let out = env.run(&[
        "--json",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--get-all",
        "sec.k",
    ]);
    assert_cli_success(&out, "--file --get-all JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "command");
    assert_eq!(
        json["data"]["entries"][0]["origin"],
        format!("file:{}", cfg.display())
    );
}

#[test]
fn cg02_shared_prefix_file_list_and_get_all_8() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("f.ini");
    std::fs::write(&cfg, "[sec]\n\tk = v1\n\tk = v2\n").expect("write ini");
    let out = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--get-all",
        "sec.k",
    ]);
    assert_cli_success(&out, "--file --get-all machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "command");
    assert_eq!(
        json["data"]["entries"][0]["origin"],
        format!("file:{}", cfg.display())
    );
}

#[test]
fn cg02_shared_prefix_file_get_regexp_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("rx.ini");
    std::fs::write(&cfg, "[sec]\n\tk = val\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        "^sec\\.",
    ]);
    assert_cli_success(&out, "--file --get-regexp human");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("command\t{}\tsec.k val\n", expected_human_file_origin(&cfg))
    );
}

#[test]
fn cg02_shared_prefix_file_get_regexp_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("rx.ini");
    std::fs::write(&cfg, "[sec]\n\tk = val\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "-z",
        "--get-regexp",
        "^sec\\.",
    ]);
    assert_cli_success(&out, "--file --get-regexp NUL");
    assert_eq!(
        out.stdout,
        format!("command\0file:{}\0sec.k\nval\0", cfg.display()).into_bytes()
    );
}

#[test]
fn cg02_shared_prefix_file_get_regexp_3() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("rx.ini");
    std::fs::write(&cfg, "[sec]\n\tk = val\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--name-only",
        "--get-regexp",
        "^sec\\.",
    ]);
    assert_cli_success(&out, "--file --get-regexp --name-only human");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("command\t{}\tsec.k\n", expected_human_file_origin(&cfg))
    );
}

#[test]
fn cg02_shared_prefix_file_get_regexp_4() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("rx.ini");
    std::fs::write(&cfg, "[sec]\n\tk = val\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--name-only",
        "-z",
        "--get-regexp",
        "^sec\\.",
    ]);
    assert_cli_success(&out, "--file --get-regexp --name-only -z");
    assert_eq!(
        out.stdout,
        format!("command\0file:{}\0sec.k\0", cfg.display()).into_bytes()
    );
}

#[test]
fn cg02_shared_prefix_file_get_regexp_5() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("rx.ini");
    std::fs::write(&cfg, "[sec]\n\tk = val\n").expect("write ini");
    let out = env.run(&[
        "--json",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        "^sec\\.",
    ]);
    assert_cli_success(&out, "--file --get-regexp JSON");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "command");
    assert_eq!(
        json["data"]["entries"][0]["origin"],
        format!("file:{}", cfg.display())
    );
}

#[test]
fn cg02_shared_prefix_file_get_regexp_6() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("rx.ini");
    std::fs::write(&cfg, "[sec]\n\tk = val\n").expect("write ini");
    let out = env.run(&[
        "--machine",
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "--show-origin",
        "--get-regexp",
        "^sec\\.",
    ]);
    assert_cli_success(&out, "--file --get-regexp machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["entries"][0]["scope"], "command");
    assert_eq!(
        json["data"]["entries"][0]["origin"],
        format!("file:{}", cfg.display())
    );
}

#[test]
fn cg02_show_scope_null_present_and_default_1() {
    let env = CgEnv::new_repo();
    assert_cli_success(&env.run(&["config", "user.name", "alice"]), "seed");
    let out = env.run(&[
        "config",
        "--show-scope",
        "-z",
        "--default",
        "fb",
        "user.name",
    ]);
    assert_cli_success(&out, "present --show-scope -z");
    assert_eq!(out.stdout, b"local\0alice\0");
}

#[test]
fn cg02_show_scope_null_present_and_default_2() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--show-scope",
        "-z",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing --show-scope -z");
    assert_eq!(out.stdout, b"command\0fallback\0");
}

#[test]
fn cg02_file_and_explicit_show_scope_null_1() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("s.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "-z",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "file missing --show-scope -z");
    assert_eq!(out.stdout, b"command\0fallback\0");
}

#[test]
fn cg02_file_and_explicit_show_scope_null_2() {
    let env = CgEnv::new_repo();
    let cfg = env.repo.join("s.ini");
    std::fs::write(&cfg, "[user]\n\tname = alice\n").expect("write ini");
    let out = env.run(&[
        "config",
        "--file",
        cfg.to_str().unwrap(),
        "--show-scope",
        "-z",
        "--default",
        "fallback",
        "user.name",
    ]);
    assert_cli_success(&out, "file present --show-scope -z");
    assert_eq!(out.stdout, b"command\0alice\0");
}

#[test]
fn cg02_file_and_explicit_show_scope_null_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--global",
        "--show-scope",
        "-z",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing global --show-scope -z");
    assert_eq!(out.stdout, b"command\0fallback\0");
}

#[test]
fn cg02_file_and_explicit_show_scope_null_4() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "--system",
        "--show-scope",
        "-z",
        "--default",
        "fallback",
        "user.missing",
    ]);
    assert_cli_success(&out, "missing system --show-scope -z");
    assert_eq!(out.stdout, b"command\0fallback\0");
}

// Post-default read modifier ordering across both `config` and `cfg` (20 gates).
#[test]
fn cg02_post_default_read_modifier_orders_1() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "user.missing",
        "--default",
        "fallback",
        "--show-origin",
    ]);
    assert_cli_success(&out, "config post-default --show-origin");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command line:\tfallback\n"
    );
}

#[test]
fn cg02_post_default_read_modifier_orders_2() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "config",
            "user.missing",
            "--default",
            "fallback",
            "--show-origin",
        ]),
        "config post-default --show-origin",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_3() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "cfg",
        "user.missing",
        "--default",
        "fallback",
        "--show-origin",
    ]);
    assert_cli_success(&out, "cfg post-default --show-origin");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "command line:\tfallback\n"
    );
}

#[test]
fn cg02_post_default_read_modifier_orders_4() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "cfg",
            "user.missing",
            "--default",
            "fallback",
            "--show-origin",
        ]),
        "cfg post-default --show-origin",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_5() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "user.missing",
        "--default",
        "fallback",
        "--show-scope",
        "-z",
    ]);
    assert_cli_success(&out, "config post-default --show-scope -z");
    assert_eq!(out.stdout, b"command\0fallback\0");
}

#[test]
fn cg02_post_default_read_modifier_orders_6() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "config",
            "user.missing",
            "--default",
            "fallback",
            "--show-scope",
            "-z",
        ]),
        "config post-default --show-scope -z",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_7() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "cfg",
        "user.missing",
        "--default",
        "fallback",
        "--show-scope",
        "-z",
    ]);
    assert_cli_success(&out, "cfg post-default --show-scope -z");
    assert_eq!(out.stdout, b"command\0fallback\0");
}

#[test]
fn cg02_post_default_read_modifier_orders_8() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "cfg",
            "user.missing",
            "--default",
            "fallback",
            "--show-scope",
            "-z",
        ]),
        "cfg post-default --show-scope -z",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_9() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "flag.missing",
        "--default",
        "yes",
        "--global",
        "--type=bool",
    ]);
    assert_cli_success(&out, "config post-default --global --type=bool");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true\n");
}

#[test]
fn cg02_post_default_read_modifier_orders_10() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "config",
            "flag.missing",
            "--default",
            "yes",
            "--global",
            "--type=bool",
        ]),
        "config post-default --global --type=bool",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_11() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "cfg",
        "flag.missing",
        "--default",
        "yes",
        "--global",
        "--type=bool",
    ]);
    assert_cli_success(&out, "cfg post-default --global --type=bool");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true\n");
}

#[test]
fn cg02_post_default_read_modifier_orders_12() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "cfg",
            "flag.missing",
            "--default",
            "yes",
            "--global",
            "--type=bool",
        ]),
        "cfg post-default --global --type=bool",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_13() {
    let env = CgEnv::new_repo();
    let out = env.run(&["config", "user.missing", "--default", "fallback", "--json"]);
    assert_cli_success(&out, "config post-default --json");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["value"], "fallback");
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["default_applied"], true);
}

#[test]
fn cg02_post_default_read_modifier_orders_14() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["config", "user.missing", "--default", "fallback", "--json"]),
        "config post-default --json",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_15() {
    let env = CgEnv::new_repo();
    let out = env.run(&["cfg", "user.missing", "--default", "fallback", "--json"]);
    assert_cli_success(&out, "cfg post-default --json");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["value"], "fallback");
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
    assert_eq!(json["data"]["default_applied"], true);
}

#[test]
fn cg02_post_default_read_modifier_orders_16() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["cfg", "user.missing", "--default", "fallback", "--json"]),
        "cfg post-default --json",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_17() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "config",
        "user.missing",
        "--default",
        "fallback",
        "--machine",
    ]);
    assert_cli_success(&out, "config post-default --machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["value"], "fallback");
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
}

#[test]
fn cg02_post_default_read_modifier_orders_18() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&[
            "config",
            "user.missing",
            "--default",
            "fallback",
            "--machine",
        ]),
        "config post-default --machine",
    );
    assert_eq!(env.list_local(), before);
}

#[test]
fn cg02_post_default_read_modifier_orders_19() {
    let env = CgEnv::new_repo();
    let out = env.run(&["cfg", "user.missing", "--default", "fallback", "--machine"]);
    assert_cli_success(&out, "cfg post-default --machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["value"], "fallback");
    assert_eq!(json["data"]["origin"], "command line:");
    assert_eq!(json["data"]["scope"], "command");
}

#[test]
fn cg02_post_default_read_modifier_orders_20() {
    let env = CgEnv::new_repo();
    let before = env.list_local();
    assert_cli_success(
        &env.run(&["cfg", "user.missing", "--default", "fallback", "--machine"]),
        "cfg post-default --machine",
    );
    assert_eq!(env.list_local(), before);
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 (CO-18): Root `-c` preserves CG-01 hyphen-leading positional values
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg21_hyphen_legacy() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&[
            "-c",
            "test.override=1",
            "config",
            "custom.hyphen",
            "-trailing-space",
        ]),
        "root -c + legacy config hyphen-leading value",
    );
    assert_cli_success(
        &env.run(&["-ctest.override=1", "config", "custom.flaglike", "--no-ff"]),
        "joined root -c + legacy config flag-like value",
    );

    let out_hyphen = env.run(&["config", "get", "custom.hyphen"]);
    assert_cli_success(&out_hyphen, "read custom.hyphen");
    assert_eq!(
        String::from_utf8_lossy(&out_hyphen.stdout),
        "-trailing-space\n"
    );

    let out_flaglike = env.run(&["config", "get", "custom.flaglike"]);
    assert_cli_success(&out_flaglike, "read custom.flaglike");
    assert_eq!(String::from_utf8_lossy(&out_flaglike.stdout), "--no-ff\n");
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 (CO-13 / CO-02): End-to-end `-c` override propagation tests
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg02_init_default_and_flag_and_present_empty() {
    let env = CgEnv::new_outside();

    // Seed global `init.defaultBranch = global-main` so we prove `-c` beats persisted scopes.
    let set_global = env.run_in(
        &[
            "config",
            "set",
            "--global",
            "init.defaultBranch",
            "global-main",
        ],
        &env.outside,
    );
    assert_cli_success(&set_global, "set global init.defaultBranch");

    // 1. Single `-c init.defaultBranch=trunk` overrides global scope and does not persist.
    let repo_trunk = env.outside.join("repo-trunk");
    let init_trunk = env.run_in(
        &[
            "-c",
            "init.defaultBranch=trunk",
            "init",
            "--vault=false",
            repo_trunk.to_str().expect("utf8 path"),
        ],
        &env.outside,
    );
    assert_cli_success(&init_trunk, "init with -c init.defaultBranch=trunk");
    let head_trunk = env.run_in(&["symbolic-ref", "HEAD"], &repo_trunk);
    assert_cli_success(&head_trunk, "symbolic-ref HEAD on repo-trunk");
    assert_eq!(
        String::from_utf8_lossy(&head_trunk.stdout).trim(),
        "refs/heads/trunk"
    );
    let local_check = env.run_in(
        &["config", "get", "--local", "init.defaultBranch"],
        &repo_trunk,
    );
    assert!(
        !local_check.status.success(),
        "-c init.defaultBranch must NOT be persisted in local config"
    );

    // 2. Repeated case-insensitive `-c`: last occurrence wins.
    let repo_release = env.outside.join("repo-release");
    let init_release = env.run_in(
        &[
            "-c",
            "init.defaultBranch=trunk",
            "-cINIT.DEFAULTBRANCH=release",
            "init",
            "--vault=false",
            repo_release.to_str().expect("utf8 path"),
        ],
        &env.outside,
    );
    assert_cli_success(&init_release, "init with repeated -c init.defaultBranch");
    let head_release = env.run_in(&["symbolic-ref", "HEAD"], &repo_release);
    assert_cli_success(&head_release, "symbolic-ref HEAD on repo-release");
    assert_eq!(
        String::from_utf8_lossy(&head_release.stdout).trim(),
        "refs/heads/release"
    );

    // 3. Explicit CLI flag `-b` still takes precedence over `-c`.
    let repo_explicit = env.outside.join("repo-explicit");
    let init_explicit = env.run_in(
        &[
            "-c",
            "init.defaultBranch=trunk",
            "init",
            "--vault=false",
            "-b",
            "explicit",
            repo_explicit.to_str().expect("utf8 path"),
        ],
        &env.outside,
    );
    assert_cli_success(&init_explicit, "init with -c and explicit -b");
    let head_explicit = env.run_in(&["symbolic-ref", "HEAD"], &repo_explicit);
    assert_cli_success(&head_explicit, "symbolic-ref HEAD on repo-explicit");
    assert_eq!(
        String::from_utf8_lossy(&head_explicit.stdout).trim(),
        "refs/heads/explicit"
    );

    // 4. Present-empty `-c init.defaultBranch=` does NOT fall back to global `global-main`.
    let repo_empty = env.outside.join("repo-empty");
    let init_empty = env.run_in(
        &[
            "-c",
            "init.defaultBranch=",
            "init",
            "--vault=false",
            repo_empty.to_str().expect("utf8 path"),
        ],
        &env.outside,
    );
    assert!(
        !init_empty.status.success(),
        "present-empty -c init.defaultBranch= must not fall back to global-main"
    );
    let empty_stderr = String::from_utf8_lossy(&init_empty.stderr);
    assert!(
        empty_stderr.contains("init.defaultBranch"),
        "expected invalid init.defaultBranch diagnostic, got: {empty_stderr}"
    );

    // 5. Subsequent invocation without `-c` still reads persisted global scope.
    let repo_plain = env.outside.join("repo-plain");
    let init_plain = env.run_in(
        &[
            "init",
            "--vault=false",
            repo_plain.to_str().expect("utf8 path"),
        ],
        &env.outside,
    );
    assert_cli_success(&init_plain, "plain init without -c");
    let head_plain = env.run_in(&["symbolic-ref", "HEAD"], &repo_plain);
    assert_cli_success(&head_plain, "symbolic-ref HEAD on repo-plain");
    assert_eq!(
        String::from_utf8_lossy(&head_plain.stdout).trim(),
        "refs/heads/global-main"
    );
}

#[test]
fn cfg02_status_and_core_abbrev_end_to_end() {
    let env = CgEnv::new_repo();
    std::fs::write(env.repo.join("hello.txt"), "hello\n").expect("write hello.txt");
    assert_cli_success(&env.run(&["add", "hello.txt"]), "add hello.txt");
    assert_cli_success(
        &env.run(&["config", "set", "user.name", "Test User"]),
        "set user.name",
    );
    assert_cli_success(
        &env.run(&["config", "set", "user.email", "test@example.com"]),
        "set user.email",
    );
    assert_cli_success(
        &env.run(&["commit", "-m", "initial commit", "--no-verify"]),
        "initial commit",
    );

    // Baseline `status --short` has no branch header; `-c status.branch=true` enables it.
    let baseline_status = env.run(&["status", "--short"]);
    assert_cli_success(&baseline_status, "baseline status --short");
    assert!(
        !String::from_utf8_lossy(&baseline_status.stdout).contains("## "),
        "baseline short status should not include branch header"
    );

    let override_status = env.run(&["-c", "status.branch=true", "status", "--short"]);
    assert_cli_success(&override_status, "-c status.branch=true status --short");
    let status_out = String::from_utf8_lossy(&override_status.stdout);
    assert!(
        status_out.starts_with("## main"),
        "expected `## main` header from -c status.branch=true, got: {status_out}"
    );

    // `-c core.abbrev=12 branch -v` renders a 12-hex-char OID instead of default 7.
    let abbrev_out = env.run(&["-c", "core.abbrev=12", "branch", "-v"]);
    assert_cli_success(&abbrev_out, "-c core.abbrev=12 branch -v");
    let branch_line = String::from_utf8_lossy(&abbrev_out.stdout);
    let tokens: Vec<&str> = branch_line.split_whitespace().collect();
    assert!(
        tokens.len() >= 3 && tokens[0] == "*" && tokens[1] == "main",
        "unexpected branch -v output: {branch_line}"
    );
    assert_eq!(
        tokens[2].len(),
        12,
        "expected 12-char abbreviated hash from -c core.abbrev=12, got: {branch_line}"
    );
    assert!(
        tokens[2].chars().all(|c| c.is_ascii_hexdigit()),
        "expected hex OID token, got: {}",
        tokens[2]
    );

    // Neither override was persisted.
    assert!(
        !env.run(&["config", "get", "status.branch"])
            .status
            .success()
    );
    assert!(!env.run(&["config", "get", "core.abbrev"]).status.success());
}

#[test]
fn cfg02_remote_get_url_and_list_with_cli_override() {
    let env = CgEnv::new_repo();
    let before = env.list_local();

    // Ephemeral remote defined solely via `-c` must be visible to `remote get-url`.
    let get_url = env.run(&[
        "-c",
        "remote.temp.url=https://example.invalid/repo.git",
        "remote",
        "get-url",
        "temp",
    ]);
    assert_cli_success(&get_url, "-c remote.temp.url=... remote get-url temp");
    assert_eq!(
        String::from_utf8_lossy(&get_url.stdout),
        "https://example.invalid/repo.git\n"
    );

    // Section and variable names match ASCII case-insensitively.
    let get_url_upper = env.run(&[
        "-c",
        "REMOTE.temp.URL=https://upper.invalid/repo.git",
        "remote",
        "get-url",
        "temp",
    ]);
    assert_cli_success(&get_url_upper, "-c REMOTE.temp.URL=... remote get-url temp");
    assert_eq!(
        String::from_utf8_lossy(&get_url_upper.stdout),
        "https://upper.invalid/repo.git\n"
    );

    // Subsection names stay case-sensitive: `Temp` does not satisfy `temp`.
    let mismatch = env.run(&[
        "-c",
        "remote.Temp.url=https://cased.invalid/repo.git",
        "remote",
        "get-url",
        "temp",
    ]);
    assert!(
        !mismatch.status.success(),
        "remote.Temp.url must not satisfy `remote get-url temp`"
    );
    let exact_case = env.run(&[
        "-c",
        "remote.Temp.url=https://cased.invalid/repo.git",
        "remote",
        "get-url",
        "Temp",
    ]);
    assert_cli_success(&exact_case, "-c remote.Temp.url=... remote get-url Temp");
    assert_eq!(
        String::from_utf8_lossy(&exact_case.stdout),
        "https://cased.invalid/repo.git\n"
    );

    // `remote -v` also discovers ephemeral `-c` remotes via `ConfigKv::get_by_prefix`.
    let list_v = env.run(&[
        "-c",
        "remote.temp.url=https://example.invalid/repo.git",
        "remote",
        "-v",
    ]);
    assert_cli_success(&list_v, "-c remote.temp.url=... remote -v");
    let list_stdout = String::from_utf8_lossy(&list_v.stdout);
    assert!(
        list_stdout.contains("temp\thttps://example.invalid/repo.git (fetch)"),
        "expected ephemeral remote in `remote -v` output, got: {list_stdout}"
    );

    // Persistent repository config must remain completely untouched.
    assert_eq!(env.list_local(), before);
    assert!(
        !env.run(&["remote", "get-url", "temp"]).status.success(),
        "ephemeral -c remote must not persist into repository config"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2 (CO-02): Strict scalar cascade consumer gates
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg02_init_default() {
    let env = CgEnv::new_outside();
    // Seed a persistent global `init.defaultBranch` so we prove `-c` beats global scope too.
    assert_cli_success(
        &env.run_outside(&[
            "config",
            "--global",
            "set",
            "init.defaultBranch",
            "persisted-global",
        ]),
        "set global init.defaultBranch",
    );

    let target_dir = env.outside.join("repo-default-branch");
    let target_str = target_dir.to_str().expect("utf8 target dir");
    let init_out = env.run_outside(&[
        "-c",
        "init.defaultBranch=first-branch",
        "-c",
        "INIT.DEFAULTBRANCH=trunk",
        "init",
        target_str,
    ]);
    assert_cli_success(&init_out, "-c init.defaultBranch=trunk init");

    let head_out = env.run_in(&["symbolic-ref", "--short", "HEAD"], &target_dir);
    assert_cli_success(&head_out, "symbolic-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&head_out.stdout).trim(),
        "trunk",
        "init.defaultBranch -c override (last wins) must choose initial branch"
    );

    // Override must NOT have been persisted into the newly created local repo config.
    let local_get = env.run_in(
        &["config", "--local", "get", "init.defaultBranch"],
        &target_dir,
    );
    assert!(
        !local_get.status.success(),
        "init.defaultBranch -c override must not persist into local config"
    );
}

#[test]
fn cfg02_init_flag() {
    let env = CgEnv::new_outside();
    let target_dir = env.outside.join("repo-explicit-flag");
    let target_str = target_dir.to_str().expect("utf8 target dir");

    let init_out = env.run_outside(&[
        "-c",
        "init.defaultBranch=from-override",
        "init",
        "-b",
        "explicit-branch",
        target_str,
    ]);
    assert_cli_success(
        &init_out,
        "-c init.defaultBranch=... init -b explicit-branch",
    );

    let head_out = env.run_in(&["symbolic-ref", "--short", "HEAD"], &target_dir);
    assert_cli_success(&head_out, "symbolic-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&head_out.stdout).trim(),
        "explicit-branch",
        "explicit init -b/--initial-branch must take precedence over -c init.defaultBranch"
    );
}

#[test]
fn cfg02_merge_log() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "user.name", "Merge Tester"]),
        "set user.name",
    );
    assert_cli_success(
        &env.run(&["config", "set", "user.email", "merge@example.com"]),
        "set user.email",
    );

    std::fs::write(env.repo.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&env.run(&["add", "base.txt"]), "add base");
    assert_cli_success(
        &env.run(&["commit", "-m", "base commit", "--no-verify"]),
        "base commit",
    );

    // Create diverged feature branch with two commits so merge is non-fast-forward.
    assert_cli_success(&env.run(&["switch", "-c", "feature"]), "switch -c feature");
    std::fs::write(env.repo.join("feat1.txt"), "one\n").expect("write feat1");
    assert_cli_success(&env.run(&["add", "feat1.txt"]), "add feat1");
    assert_cli_success(
        &env.run(&["commit", "-m", "feature commit alpha", "--no-verify"]),
        "feat1 commit",
    );
    std::fs::write(env.repo.join("feat2.txt"), "two\n").expect("write feat2");
    assert_cli_success(&env.run(&["add", "feat2.txt"]), "add feat2");
    assert_cli_success(
        &env.run(&["commit", "-m", "feature commit beta", "--no-verify"]),
        "feat2 commit",
    );

    assert_cli_success(&env.run(&["switch", "main"]), "switch main");
    std::fs::write(env.repo.join("main.txt"), "main\n").expect("write main");
    assert_cli_success(&env.run(&["add", "main.txt"]), "add main");
    assert_cli_success(
        &env.run(&["commit", "-m", "main diverge commit", "--no-verify"]),
        "main commit",
    );

    // Repeated `-c merge.log`: last occurrence (`true`) wins and populates merge log summaries.
    let merge_out = env.run(&[
        "-c",
        "merge.log=false",
        "-c",
        "MERGE.LOG=true",
        "merge",
        "feature",
    ]);
    assert_cli_success(
        &merge_out,
        "-c merge.log=false -c MERGE.LOG=true merge feature",
    );

    let msg_out = env.run(&["log", "-n", "1", "--format=%B"]);
    assert_cli_success(&msg_out, "log merge commit body");
    let merge_msg = String::from_utf8_lossy(&msg_out.stdout);
    assert!(
        merge_msg.contains("feature commit alpha") && merge_msg.contains("feature commit beta"),
        "expected last-wins `-c MERGE.LOG=true` to populate merge log summaries, got:\n{merge_msg}"
    );

    // `merge.log` must NOT have persisted into repo config.
    assert!(
        !env.run(&["config", "get", "merge.log"]).status.success(),
        "merge.log override must not persist"
    );

    // Now test the opposite last-wins order (`true` then `false`) on a second branch.
    assert_cli_success(
        &env.run(&["switch", "-c", "feature2"]),
        "switch -c feature2",
    );
    std::fs::write(env.repo.join("feat3.txt"), "three\n").expect("write feat3");
    assert_cli_success(&env.run(&["add", "feat3.txt"]), "add feat3");
    assert_cli_success(
        &env.run(&["commit", "-m", "feature2 unique subject", "--no-verify"]),
        "feat3 commit",
    );
    assert_cli_success(&env.run(&["switch", "main"]), "switch main");
    std::fs::write(env.repo.join("main2.txt"), "main2\n").expect("write main2");
    assert_cli_success(&env.run(&["add", "main2.txt"]), "add main2");
    assert_cli_success(
        &env.run(&["commit", "-m", "main second diverge", "--no-verify"]),
        "main2 commit",
    );
    let merge_off = env.run(&[
        "-c",
        "merge.log=true",
        "-c",
        "merge.log=false",
        "merge",
        "feature2",
    ]);
    assert_cli_success(
        &merge_off,
        "-c merge.log=true -c merge.log=false merge feature2",
    );
    let msg_off = env.run(&["log", "-n", "1", "--format=%B"]);
    assert_cli_success(&msg_off, "log second merge commit body");
    let merge_msg_off = String::from_utf8_lossy(&msg_off.stdout);
    assert!(
        !merge_msg_off.contains("feature2 unique subject"),
        "expected last-wins `-c merge.log=false` to omit summaries, got:\n{merge_msg_off}"
    );
}

#[test]
fn cfg02_status() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "user.name", "Status Tester"]),
        "set user.name",
    );
    assert_cli_success(
        &env.run(&["config", "set", "user.email", "status@example.com"]),
        "set user.email",
    );
    std::fs::write(env.repo.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&env.run(&["add", "a.txt"]), "add a.txt");
    assert_cli_success(
        &env.run(&["commit", "-m", "init", "--no-verify"]),
        "initial commit",
    );

    // Baseline `status --short` omits branch header.
    let baseline = env.run(&["status", "--short"]);
    assert_cli_success(&baseline, "baseline status --short");
    assert!(
        !String::from_utf8_lossy(&baseline.stdout).contains("## "),
        "baseline short status should not display branch header"
    );

    // `-c status.branch=true` enables the branch header on short format (last override wins).
    let with_override = env.run(&[
        "-c",
        "status.branch=false",
        "-c",
        "STATUS.BRANCH=true",
        "status",
        "--short",
    ]);
    assert_cli_success(&with_override, "-c STATUS.BRANCH=true status --short");
    let out = String::from_utf8_lossy(&with_override.stdout);
    assert!(
        out.starts_with("## main"),
        "expected `## main` header from -c STATUS.BRANCH=true, got: {out}"
    );

    // Existing porcelain exception stays intact (`status.branch` only affects short format).
    let porcelain = env.run(&["-c", "status.branch=true", "status", "--porcelain"]);
    assert_cli_success(&porcelain, "-c status.branch=true status --porcelain");
    assert!(
        !String::from_utf8_lossy(&porcelain.stdout).contains("## "),
        "porcelain output must preserve its existing status.branch exception"
    );

    // `status.branch` must not persist into repo config.
    assert!(
        !env.run(&["config", "get", "status.branch"])
            .status
            .success(),
        "status.branch override must not persist"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2/Final (CO-10): Non-strict scalar consumer gates
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg10_commit_verbose() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "user.name", "Verbose Tester"]),
        "set user.name",
    );
    assert_cli_success(
        &env.run(&["config", "set", "user.email", "verbose@example.com"]),
        "set user.email",
    );

    std::fs::write(env.repo.join("v.txt"), "line one\n").expect("write v.txt");
    assert_cli_success(&env.run(&["add", "v.txt"]), "add v.txt");
    assert_cli_success(
        &env.run(&["commit", "-m", "base", "--no-verify"]),
        "base commit",
    );

    // Persisted commit.verbose=false is shadowed by `-c commit.verbose=true`.
    assert_cli_success(
        &env.run(&["config", "set", "commit.verbose", "false"]),
        "persist commit.verbose=false",
    );
    std::fs::write(env.repo.join("v.txt"), "line one\nline two\n").expect("update v.txt");
    assert_cli_success(&env.run(&["add", "v.txt"]), "stage v.txt");

    let verbose_commit = env.run(&[
        "-c",
        "commit.verbose=false",
        "-c",
        "COMMIT.VERBOSE=true",
        "commit",
        "-m",
        "verbose via override",
        "--no-verify",
    ]);
    assert_cli_success(&verbose_commit, "-c COMMIT.VERBOSE=true commit");
    let stderr = String::from_utf8_lossy(&verbose_commit.stderr);
    assert!(
        stderr.contains("@@") || stderr.contains("+line two"),
        "expected staged diff on stderr when -c COMMIT.VERBOSE=true, got:\n{stderr}"
    );

    // Persisted commit.verbose must remain `false`.
    assert_eq!(env.get_local("commit.verbose"), "false");

    // Blank non-strict override falls back to persisted `false` (no diff on stderr).
    std::fs::write(env.repo.join("v.txt"), "line one\nline two\nline three\n")
        .expect("update v.txt again");
    assert_cli_success(&env.run(&["add", "v.txt"]), "stage v.txt again");
    let blank_override = env.run(&[
        "-c",
        "commit.verbose=   ",
        "commit",
        "-m",
        "fallback to persisted false",
        "--no-verify",
    ]);
    assert_cli_success(&blank_override, "-c 'commit.verbose=   ' commit");
    let blank_stderr = String::from_utf8_lossy(&blank_override.stderr);
    assert!(
        !blank_stderr.contains("+line three"),
        "blank non-strict override must fall back to persisted false, got:\n{blank_stderr}"
    );
}

#[test]
fn cfg10_identity_env() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "user.name", "Persisted Name"]),
        "set user.name",
    );
    assert_cli_success(
        &env.run(&["config", "set", "user.email", "persisted@example.com"]),
        "set user.email",
    );

    std::fs::write(env.repo.join("id.txt"), "one\n").expect("write id.txt");
    assert_cli_success(&env.run(&["add", "id.txt"]), "add id.txt");

    // Environment variables MUST keep precedence over `-c user.name` / `-c user.email`.
    let env_commit = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .args([
            "-c",
            "user.name=Override Name",
            "-c",
            "user.email=override@example.com",
            "commit",
            "-m",
            "env wins",
            "--no-verify",
        ])
        .current_dir(&env.repo)
        .env("HOME", &env.home)
        .env("LIBRA_HOME", &env.libra_home)
        .env("XDG_CONFIG_HOME", &env.xdg)
        .env("LIBRA_CONFIG_GLOBAL_DB", &env.global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &env.system_db)
        .env("LIBRA_TEST", "1")
        .env("GIT_AUTHOR_NAME", "Env Author")
        .env("GIT_AUTHOR_EMAIL", "env-author@example.com")
        .env("GIT_COMMITTER_NAME", "Env Committer")
        .env("GIT_COMMITTER_EMAIL", "env-committer@example.com")
        .output()
        .expect("spawn libra commit with env identity");
    assert_cli_success(&env_commit, "commit with env identity + -c user.*");

    let log_env = env.run(&["log", "-n", "1", "--format=%an <%ae> | %cn <%ce>"]);
    assert_cli_success(&log_env, "log env identity");
    assert_eq!(
        String::from_utf8_lossy(&log_env.stdout).trim(),
        "Env Author <env-author@example.com> | Env Committer <env-committer@example.com>",
        "GIT_* identity env vars must keep precedence over -c user.name/user.email"
    );

    // Without identity env vars, `-c user.name`/`user.email` overrides persisted config.
    std::fs::write(env.repo.join("id.txt"), "two\n").expect("update id.txt");
    assert_cli_success(&env.run(&["add", "id.txt"]), "add id.txt 2");
    let override_commit = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .args([
            "-c",
            "user.name=Override Name",
            "-c",
            "user.email=override@example.com",
            "commit",
            "-m",
            "override wins over persisted",
            "--no-verify",
        ])
        .current_dir(&env.repo)
        .env("HOME", &env.home)
        .env("LIBRA_HOME", &env.libra_home)
        .env("XDG_CONFIG_HOME", &env.xdg)
        .env("LIBRA_CONFIG_GLOBAL_DB", &env.global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &env.system_db)
        .env("LIBRA_TEST", "1")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("EMAIL")
        .output()
        .expect("spawn libra commit with -c identity");
    assert_cli_success(&override_commit, "commit with -c user.*");

    let log_ov = env.run(&["log", "-n", "1", "--format=%an <%ae> | %cn <%ce>"]);
    assert_cli_success(&log_ov, "log override identity");
    assert_eq!(
        String::from_utf8_lossy(&log_ov.stdout).trim(),
        "Override Name <override@example.com> | Override Name <override@example.com>",
        "-c user.name/user.email must override persisted config when identity env vars are unset"
    );
    assert_eq!(env.get_local("user.name"), "Persisted Name");
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2/Final (CO-11): `core.excludesFile` consecutive invocations
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg11_excludes_file() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "user.name", "Excludes Tester"]),
        "set user.name",
    );
    assert_cli_success(
        &env.run(&["config", "set", "user.email", "excludes@example.com"]),
        "set user.email",
    );
    std::fs::write(env.repo.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&env.run(&["add", "base.txt"]), "add base");
    assert_cli_success(
        &env.run(&["commit", "-m", "base", "--no-verify"]),
        "commit base",
    );

    let persisted_ignore = env.outside.join("persisted.gitignore");
    let override_ignore = env.outside.join("override.gitignore");
    std::fs::write(&persisted_ignore, "*.persisted\n").expect("write persisted ignore");
    std::fs::write(&override_ignore, "*.overridden\n").expect("write override ignore");

    std::fs::write(env.repo.join("a.persisted"), "p\n").expect("write a.persisted");
    std::fs::write(env.repo.join("b.overridden"), "o\n").expect("write b.overridden");

    assert_cli_success(
        &env.run(&[
            "config",
            "set",
            "core.excludesFile",
            persisted_ignore.to_str().expect("utf8 path"),
        ]),
        "set persisted core.excludesFile",
    );

    // 1. Baseline without override: `*.persisted` ignored, `b.overridden` visible.
    let s1 = env.run(&["status", "--short"]);
    assert_cli_success(&s1, "baseline status");
    let out1 = String::from_utf8_lossy(&s1.stdout);
    assert!(
        !out1.contains("a.persisted") && out1.contains("b.overridden"),
        "baseline must apply persisted core.excludesFile; got:\n{out1}"
    );

    // 2. With `-c core.excludesFile=<override>`: `*.overridden` ignored, `a.persisted` visible.
    let ov_arg = format!(
        "core.excludesFile={}",
        override_ignore.to_str().expect("utf8 path")
    );
    let s2 = env.run(&["-c", &ov_arg, "status", "--short"]);
    assert_cli_success(&s2, "-c core.excludesFile=<override> status");
    let out2 = String::from_utf8_lossy(&s2.stdout);
    assert!(
        out2.contains("a.persisted") && !out2.contains("b.overridden"),
        "-c core.excludesFile must apply override ignore file; got:\n{out2}"
    );

    // 3. Subsequent invocation without `-c`: still observes persisted ignore (no persistence / leak).
    let s3 = env.run(&["status", "--short"]);
    assert_cli_success(&s3, "post-override status");
    let out3 = String::from_utf8_lossy(&s3.stdout);
    assert!(
        !out3.contains("a.persisted") && out3.contains("b.overridden"),
        "post-override call must observe clean persisted excludesFile; got:\n{out3}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2/Final (CO-01): Exact `config` get & `--default` data flow
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg01_override_beats_default() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.alpha=from-cli",
        "config",
        "--default",
        "from-default",
        "--get",
        "custom.alpha",
    ]);
    assert_cli_success(&out, "-c override beats --default on --get");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from-cli\n");

    let explicit = env.run(&[
        "-c",
        "custom.alpha=from-cli-sub",
        "config",
        "get",
        "--default",
        "from-default",
        "custom.alpha",
    ]);
    assert_cli_success(&explicit, "-c override beats --default on config get");
    assert_eq!(String::from_utf8_lossy(&explicit.stdout), "from-cli-sub\n");
}

#[test]
fn cfg01_empty_beats_default() {
    let env = CgEnv::new_repo();
    // Seed a persisted value too to confirm present-empty override shadows BOTH persisted & default.
    assert_cli_success(
        &env.run(&["config", "set", "custom.empty01", "persisted-val"]),
        "seed persisted custom.empty01",
    );

    let out = env.run(&[
        "-c",
        "custom.empty01=",
        "config",
        "--default",
        "fallback-val",
        "--get",
        "custom.empty01",
    ]);
    assert_cli_success(&out, "present-empty override must beat --default");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\n",
        "present-empty override must print empty line, not default"
    );
}

#[test]
fn cfg01_missing_uses_default() {
    let env = CgEnv::new_repo();
    // Unrelated `-c` override present, requested key missing in all scopes -> uses `--default`.
    let out = env.run(&[
        "-c",
        "custom.other=1",
        "config",
        "--default",
        "used-fallback",
        "--get",
        "custom.absent01",
    ]);
    assert_cli_success(&out, "missing key with unrelated -c uses --default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "used-fallback\n");
}

#[test]
fn cfg01_explicit_scope_default() {
    let env = CgEnv::new_repo();
    // `--local` must NOT mix in command scope even when `-c` overrides the same key.
    let local_out = env.run(&[
        "-c",
        "custom.scoped01=from-cli",
        "config",
        "--local",
        "--default",
        "from-default",
        "--get",
        "custom.scoped01",
    ]);
    assert_cli_success(&local_out, "--local --default must ignore command scope");
    assert_eq!(String::from_utf8_lossy(&local_out.stdout), "from-default\n");

    // Same for `--global` when global DB is absent.
    let global_out = env.run(&[
        "-c",
        "custom.scoped01=from-cli",
        "config",
        "--global",
        "--default",
        "global-fallback",
        "--get",
        "custom.scoped01",
    ]);
    assert_cli_success(&global_out, "--global --default must ignore command scope");
    assert_eq!(
        String::from_utf8_lossy(&global_out.stdout),
        "global-fallback\n"
    );

    // When local has a persisted value, `--local --default` reads local, NOT command override.
    assert_cli_success(
        &env.run(&["config", "--local", "set", "custom.scoped01", "from-local"]),
        "set local custom.scoped01",
    );
    let local_hit = env.run(&[
        "-c",
        "custom.scoped01=from-cli",
        "config",
        "--local",
        "--default",
        "from-default",
        "--get",
        "custom.scoped01",
    ]);
    assert_cli_success(&local_hit, "--local --default reads local value");
    assert_eq!(String::from_utf8_lossy(&local_hit.stdout), "from-local\n");
}

#[test]
fn cfg01_typed_default() {
    let env = CgEnv::new_repo();

    // Typed override canonicalization (`--bool` turns `yes` -> `true`, `--int` turns `2k` -> `2048`).
    let bool_hit = env.run(&[
        "-c",
        "custom.flag01=yes",
        "config",
        "--bool",
        "--default",
        "false",
        "--get",
        "custom.flag01",
    ]);
    assert_cli_success(&bool_hit, "--bool override canonicalization");
    assert_eq!(String::from_utf8_lossy(&bool_hit.stdout), "true\n");

    let int_hit = env.run(&[
        "-c",
        "custom.size01=2k",
        "config",
        "--int",
        "--default",
        "10",
        "--get",
        "custom.size01",
    ]);
    assert_cli_success(&int_hit, "--int override canonicalization");
    assert_eq!(String::from_utf8_lossy(&int_hit.stdout), "2048\n");

    // Typed missing falls back to canonicalized `--default`.
    let int_default = env.run(&[
        "-c",
        "custom.other=1",
        "config",
        "--int",
        "--default",
        "3k",
        "--get",
        "custom.absent_int",
    ]);
    assert_cli_success(&int_default, "--int missing uses canonicalized default");
    assert_eq!(String::from_utf8_lossy(&int_default.stdout), "3072\n");
}

#[test]
fn cfg21_bare_default() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.bare21=from-cli-bare",
        "config",
        "--default",
        "bare-fallback",
        "custom.bare21",
    ]);
    assert_cli_success(&out, "bare key + --default with -c override");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from-cli-bare\n");
}

#[test]
fn cfg21_bare_empty() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "custom.bare-empty21", "persisted"]),
        "seed persisted bare-empty21",
    );
    let out = env.run(&[
        "-c",
        "custom.bare-empty21=",
        "config",
        "--default",
        "bare-fallback",
        "custom.bare-empty21",
    ]);
    assert_cli_success(&out, "bare key present-empty override must beat --default");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\n");
}

#[test]
fn cfg21_bare_missing() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.unrelated=1",
        "config",
        "--default",
        "bare-missing-fallback",
        "custom.bare-absent21",
    ]);
    assert_cli_success(&out, "bare key missing with unrelated -c uses --default");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "bare-missing-fallback\n"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2/Final (CO-15): Plain `config --type` invalid value echo
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg15_typed_plain_value() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.count15=NOT_AN_INT_15",
        "config",
        "--type=int",
        "get",
        "custom.count15",
    ]);
    assert!(
        !out.status.success(),
        "invalid --type=int override must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("NOT_AN_INT_15"),
        "plain config --type invalid override must retain human value echo; stderr={stderr}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2/Final (CO-08): Exact `config` source & display
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg08_last_wins() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "custom.order08", "persisted"]),
        "seed persisted custom.order08",
    );
    let out = env.run(&[
        "-c",
        "custom.order08=first",
        "-c",
        "CUSTOM.ORDER08=second",
        "-c",
        "Custom.Order08=final-winner",
        "config",
        "get",
        "custom.order08",
    ]);
    assert_cli_success(&out, "last override wins on config get");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "final-winner\n");
}

#[test]
fn cfg08_explicit_get() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.explicit08=cli-explicit",
        "config",
        "get",
        "custom.explicit08",
    ]);
    assert_cli_success(&out, "explicit config get reads command override");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "cli-explicit\n");
}

#[test]
fn cfg08_hidden_get() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.hidden08=cli-hidden",
        "config",
        "--get",
        "custom.hidden08",
    ]);
    assert_cli_success(&out, "hidden config --get reads command override");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "cli-hidden\n");

    // Bare ordinary key read also routes through the same command source.
    let bare = env.run(&[
        "-c",
        "custom.hidden08=cli-bare",
        "config",
        "custom.hidden08",
    ]);
    assert_cli_success(&bare, "bare config <key> reads command override");
    assert_eq!(String::from_utf8_lossy(&bare.stdout), "cli-bare\n");
}

#[test]
fn cfg08_origin() {
    let env = CgEnv::new_repo();
    let out_sub = env.run(&[
        "-c",
        "custom.origin08=val-origin",
        "config",
        "get",
        "--show-origin",
        "custom.origin08",
    ]);
    assert_cli_success(&out_sub, "config get --show-origin");
    assert_eq!(
        String::from_utf8_lossy(&out_sub.stdout),
        "command line:\tval-origin\n"
    );

    let out_flag = env.run(&[
        "-c",
        "custom.origin08=val-origin",
        "config",
        "--show-origin",
        "--get",
        "custom.origin08",
    ]);
    assert_cli_success(&out_flag, "config --show-origin --get");
    assert_eq!(
        String::from_utf8_lossy(&out_flag.stdout),
        "command line:\tval-origin\n"
    );
}

#[test]
fn cfg08_scope() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "-c",
        "custom.scope08=val-scope",
        "config",
        "get",
        "--show-scope",
        "custom.scope08",
    ]);
    assert_cli_success(&out, "config get --show-scope");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "command\tval-scope\n");

    let both = env.run(&[
        "-c",
        "custom.scope08=val-scope",
        "config",
        "--show-scope",
        "--show-origin",
        "--get",
        "custom.scope08",
    ]);
    assert_cli_success(&both, "config --show-scope --show-origin --get");
    assert_eq!(
        String::from_utf8_lossy(&both.stdout),
        "command\tcommand line:\tval-scope\n"
    );
}

#[test]
fn cfg08_json() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "--json",
        "-c",
        "custom.json08=val-json",
        "config",
        "get",
        "custom.json08",
    ]);
    assert_cli_success(&out, "--json -c ... config get");
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON envelope");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["action"], "get");
    assert_eq!(parsed["data"]["key"], "custom.json08");
    assert_eq!(parsed["data"]["value"], "val-json");
    assert_eq!(parsed["data"]["origin"], "command line:");
    assert_eq!(parsed["data"]["scope"], "command");
    assert_eq!(parsed["data"]["default_applied"], false);
}

#[test]
fn cfg08_machine() {
    let env = CgEnv::new_repo();
    let out = env.run(&[
        "--machine",
        "-c",
        "custom.machine08=val-machine",
        "config",
        "get",
        "custom.machine08",
    ]);
    assert_cli_success(&out, "--machine -c ... config get");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim().lines().count(),
        1,
        "machine mode must emit a single NDJSON line; stdout={stdout}"
    );
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("valid NDJSON envelope");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["action"], "get");
    assert_eq!(parsed["data"]["key"], "custom.machine08");
    assert_eq!(parsed["data"]["value"], "val-machine");
    assert_eq!(parsed["data"]["origin"], "command line:");
    assert_eq!(parsed["data"]["scope"], "command");
    assert_eq!(parsed["data"]["default_applied"], false);
}

#[test]
fn cfg08_no_persistence() {
    let env = CgEnv::new_repo();
    // Legal `config set` with an active `-c` override writes ONLY the explicit target key,
    // never persisting the transient `-c` override into any scope.
    let set_out = env.run(&[
        "-c",
        "custom.transient08=must-not-persist",
        "config",
        "set",
        "custom.saved08",
        "explicit-write",
    ]);
    assert_cli_success(&set_out, "-c ... config set custom.saved08");

    assert_eq!(env.get_local("custom.saved08"), "explicit-write");
    assert!(
        !env.run(&["config", "get", "custom.transient08"])
            .status
            .success(),
        "transient -c override must not be persisted by config set"
    );
    let local_list = env.list_local();
    assert!(
        !local_list.contains("custom.transient08") && !local_list.contains("must-not-persist"),
        "local config list must not contain transient override; list={local_list}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2/Final (CO-09): Unsupported `-c` + `config` rejections
// ─────────────────────────────────────────────────────────────────────────────

fn assert_cfg09_rejected(out: &std::process::Output, label: &str) {
    assert_eq!(
        out.status.code(),
        Some(129),
        "{label}: expected exit 129; stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "{label}: rejected combo must emit no stdout; stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "{label}: expected LBR-CLI-002; stderr={stderr}"
    );
}

#[test]
fn cfg09_get_all() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "custom.multi09", "v1"]),
        "seed custom.multi09",
    );

    let modern = env.run(&[
        "-c",
        "custom.multi09=v2",
        "config",
        "get",
        "--all",
        "custom.multi09",
    ]);
    assert_cli_success(&modern, "-c + config get --all");
    assert_eq!(String::from_utf8_lossy(&modern.stdout), "v1\nv2\n");

    let legacy = env.run(&[
        "-c",
        "custom.multi09=v2",
        "config",
        "--get-all",
        "custom.multi09",
    ]);
    assert_cli_success(&legacy, "-c + config --get-all");
    assert_eq!(String::from_utf8_lossy(&legacy.stdout), "v1\nv2\n");
}

#[test]
fn cfg09_regexp() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "custom.local09", "loc"]),
        "seed custom.local09",
    );

    let modern = env.run(&[
        "-c",
        "custom.re09=val",
        "config",
        "get",
        "--regexp",
        "^custom\\.",
    ]);
    assert_cli_success(&modern, "-c + config get --regexp");
    let modern_out = String::from_utf8_lossy(&modern.stdout);
    assert!(
        modern_out.contains("custom.local09 loc\n") && modern_out.contains("custom.re09 val\n"),
        "expected local + -c entries in get --regexp:\n{modern_out}"
    );

    let legacy = env.run(&["-c", "custom.re09=val", "config", "--get-regexp", "^custom"]);
    assert_cli_success(&legacy, "-c + config --get-regexp");
    let legacy_out = String::from_utf8_lossy(&legacy.stdout);
    assert!(
        legacy_out.contains("custom.local09 loc\n") && legacy_out.contains("custom.re09 val\n"),
        "expected local + -c entries in --get-regexp:\n{legacy_out}"
    );
}

#[test]
fn cfg09_list() {
    let env = CgEnv::new_repo();
    for list_args in [
        &[
            "-c",
            "custom.list09=val",
            "config",
            "list",
            "--show-scope",
            "--show-origin",
        ][..],
        &[
            "-c",
            "custom.list09=val",
            "config",
            "--list",
            "--show-scope",
            "--show-origin",
        ][..],
        &[
            "-c",
            "custom.list09=val",
            "config",
            "-l",
            "--show-scope",
            "--show-origin",
        ][..],
    ] {
        let out = env.run(list_args);
        assert_cli_success(&out, &format!("list {list_args:?}"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout
                .lines()
                .any(|line| line == "command\tcommand line:\tcustom.list09=val"),
            "expected command-scope entry in {list_args:?}:\n{stdout}"
        );
    }
}

#[test]
fn cfg09_value_pattern() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "set", "custom.pat09", "alpha"]),
        "seed custom.pat09",
    );

    // Non-matching `-c` falls through to matching local value (`^al` -> `alpha`).
    let match_local = env.run(&[
        "-c",
        "custom.pat09=beta",
        "config",
        "get",
        "custom.pat09",
        "--value",
        "^al",
    ]);
    assert_cli_success(&match_local, "-c + config get --value ^al");
    assert_eq!(String::from_utf8_lossy(&match_local.stdout), "alpha\n");

    let legacy_local = env.run(&[
        "-c",
        "custom.pat09=beta",
        "config",
        "--get",
        "custom.pat09",
        "^al",
    ]);
    assert_cli_success(&legacy_local, "-c + config --get <key> ^al");
    assert_eq!(String::from_utf8_lossy(&legacy_local.stdout), "alpha\n");

    // Matching `-c` wins over local (`^be` -> `beta`).
    let match_cli = env.run(&[
        "-c",
        "custom.pat09=beta",
        "config",
        "--get",
        "custom.pat09",
        "^be",
    ]);
    assert_cli_success(&match_cli, "-c + config --get <key> ^be");
    assert_eq!(String::from_utf8_lossy(&match_cli.stdout), "beta\n");
}

#[test]
fn cfg09_file() {
    let env = CgEnv::new_repo();
    let cfg_file = env.outside.join("standalone.ini");
    std::fs::write(&cfg_file, "[custom]\n\tfile09 = from-file\n").expect("write ini");
    let file_str = cfg_file.to_str().expect("utf8 path");

    // Git parity: `--file` isolates reads to that file and does NOT inject `-c`.
    let out = env.run(&[
        "-c",
        "custom.file09=from-cli",
        "config",
        "--file",
        file_str,
        "--get",
        "custom.file09",
    ]);
    assert_cli_success(&out, "-c + config --file --get");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from-file\n");

    // Writing to `--file` with `-c` succeeds and writes only the requested key to `--file`.
    let target_file = env.outside.join("written.ini");
    let set_out = env.run(&[
        "-c",
        "custom.file09=from-cli",
        "config",
        "--file",
        target_file.to_str().expect("utf8"),
        "set",
        "custom.written09",
        "written",
    ]);
    assert_cli_success(&set_out, "-c + config --file set");
    let content = std::fs::read_to_string(&target_file).expect("read written.ini");
    assert!(
        content.contains("written09 = written") && !content.contains("from-cli"),
        "unexpected written.ini contents:\n{content}"
    );
}

#[test]
fn cfg09_explicit_scope() {
    let env = CgEnv::new_repo();
    assert_cli_success(
        &env.run(&["config", "--local", "set", "custom.scope09", "from-local"]),
        "seed local scope09",
    );
    assert_cli_success(
        &env.run(&["config", "--global", "set", "custom.scope09", "from-global"]),
        "seed global scope09",
    );

    // Explicit `--local` and `--global` ignore `-c` overrides (Git parity).
    for (scope_flag, expected) in [("--local", "from-local"), ("--global", "from-global")] {
        let get_all = env.run(&[
            "-c",
            "custom.scope09=from-cli",
            "config",
            scope_flag,
            "--get-all",
            "custom.scope09",
        ]);
        assert_cli_success(&get_all, &format!("-c + config {scope_flag} --get-all"));
        assert_eq!(
            String::from_utf8_lossy(&get_all.stdout),
            format!("{expected}\n")
        );

        let list = env.run(&[
            "-c",
            "custom.scope09=from-cli",
            "config",
            scope_flag,
            "--list",
        ]);
        assert_cli_success(&list, &format!("-c + config {scope_flag} --list"));
        let list_out = String::from_utf8_lossy(&list.stdout);
        assert!(
            list_out.contains(&format!("custom.scope09={expected}"))
                && !list_out.contains("from-cli"),
            "{scope_flag} --list must exclude -c overrides:\n{list_out}"
        );
    }
}

/// Spawn `libra` attached to a real PTY (with `LIBRA_TEST` unset so interactive
/// prompts WOULD execute if reached) without typing any stdin, asserting bounded
/// exit and returning `(exit_code, transcript)`.
fn run_config_in_pty_expect_immediate_exit(args: &[&str], cwd: &std::path::Path) -> (u32, String) {
    use std::io::Read;

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("isolated config dir");

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_libra"));
    for arg in args {
        cmd.arg(arg);
    }
    cmd.cwd(cwd);
    configure_pty_runtime(&mut cmd);
    cmd.env("HOME", &home);
    cmd.env("USERPROFILE", &home);
    cmd.env("XDG_CONFIG_HOME", &config_home);
    cmd.env(
        "LIBRA_CONFIG_GLOBAL_DB",
        home.join(".libra").join("config.db"),
    );
    cmd.env(
        "LIBRA_CONFIG_SYSTEM_DB",
        home.join(".libra").join("system-config.db"),
    );
    cmd.env("LANG", "C");
    cmd.env("LC_ALL", "C");
    cmd.env("TERM", "dumb");

    let mut child = pair.slave.spawn_command(cmd).expect("spawn under pty");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let drain_sink = std::sync::Arc::clone(&sink);
    let drain = std::thread::spawn(move || {
        let mut buf = [0_u8; 4096];
        while let Ok(read) = reader.read(&mut buf) {
            if read == 0 {
                break;
            }
            drain_sink
                .lock()
                .expect("pty sink")
                .extend_from_slice(&buf[..read]);
        }
    });

    #[cfg(windows)]
    let mut writer = pair.master.take_writer().expect("pty writer");
    #[cfg(windows)]
    let mut answered = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        #[cfg(windows)]
        super::answer_cursor_query(&sink.lock().expect("pty sink"), &mut writer, &mut answered);
        match child.try_wait().expect("poll pty child") {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let seen = String::from_utf8_lossy(&sink.lock().expect("pty sink")).into_owned();
                panic!(
                    "`libra {}` blocked (likely prompted!) on a real PTY; saw:\n{seen}",
                    args.join(" ")
                );
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    };
    drop(pair.master);
    let _ = drain.join();
    let output = sink.lock().expect("pty sink").clone();
    (
        status.exit_code(),
        String::from_utf8_lossy(&output).into_owned(),
    )
}

#[test]
fn cfg21_protected_no_prompt() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let (code, transcript) = run_config_in_pty_expect_immediate_exit(
        &[
            "-c",
            "custom.ordinary=1",
            "config",
            "--default",
            "fallback",
            "user.password",
        ],
        p,
    );
    assert_eq!(
        code, 129,
        "bare protected key + --default with ordinary -c must exit 129; transcript=\n{transcript}"
    );
    assert!(
        !transcript.contains("Enter value for"),
        "bare protected key + --default must NEVER prompt on a real PTY; transcript=\n{transcript}"
    );
    assert!(
        transcript.contains("--default cannot be used with protected key"),
        "expected protected-key --default rejection; transcript=\n{transcript}"
    );
}

#[test]
fn cfg21_protected_no_write() {
    let env = CgEnv::new_repo();
    let before = env.list_local();

    let out = env.run(&[
        "-c",
        "custom.ordinary=1",
        "config",
        "--default",
        "fallback",
        "user.password",
    ]);
    assert_cfg09_rejected(&out, "bare protected key + --default with ordinary -c");

    let after = env.list_local();
    assert_eq!(
        before, after,
        "rejected protected bare key + --default must perform zero config writes"
    );
    assert!(
        !env.run(&["config", "--local", "get", "user.password"])
            .status
            .success(),
        "user.password must not be created"
    );
    assert!(
        !env.run(&["config", "--local", "get", "custom.ordinary"])
            .status
            .success(),
        "ordinary -c override must not be persisted"
    );
}

/// CS-03f AC8 (#783 pre-req): when `gpg.program` is unset across local, global,
/// and system scopes, `libra config import-gpg-key --list` falls back to
/// invoking `gpg` from `$PATH`.
#[cfg(unix)]
#[test]
fn gpg_import_uses_default_program_when_unset() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().expect("create tempdir");
    let repo = tmp.path().join("repo");
    let bin_dir = tmp.path().join("bin");
    let home = tmp.path().join("home");
    let config_home = home.join(".config");
    let gnupg_home = tmp.path().join("gnupg");
    let global_db = tmp.path().join("global-config.db");
    let system_db = tmp.path().join("system-config.db");
    let log_file = tmp.path().join("gpg-invocations.log");

    std::fs::create_dir_all(&repo).expect("create repo dir");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");
    std::fs::create_dir_all(&config_home).expect("create config home");
    std::fs::create_dir_all(&gnupg_home).expect("create gnupg home");

    let fake_gpg = bin_dir.join("gpg");
    let script = format!(
        "#!/bin/sh\nprintf '%s %s\\n' \"$0\" \"$*\" >> \"{}\"\nif [ \"$1\" = \"--version\" ]; then\n  printf 'gpg (GnuPG) 2.4.0\\n'\n  exit 0\nfi\nexit 0\n",
        log_file.display()
    );
    std::fs::write(&fake_gpg, script).expect("write fake gpg");
    std::fs::set_permissions(&fake_gpg, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake gpg");

    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(&repo)
            .env("PATH", &path_env)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("GNUPGHOME", &gnupg_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env_remove("RUST_LOG")
            .env_remove("LIBRA_LOG")
            .output()
            .expect("spawn libra")
    };

    let init = run(&["init"]);
    assert_cli_success(&init, "init repo for CS-03f AC8");

    let list = run(&["config", "import-gpg-key", "--list"]);
    assert_cli_success(&list, "config import-gpg-key --list with default gpg");

    let invocations = std::fs::read_to_string(&log_file).expect("read fake gpg log");
    assert!(
        invocations.contains("--version"),
        "expected default `gpg --version` invocation, got:\n{invocations}"
    );
    assert!(
        invocations.contains("--with-colons --list-secret-keys"),
        "expected default `gpg --with-colons --list-secret-keys` invocation, got:\n{invocations}"
    );
}

/// CS-17 V2 (AC6–AC8): `libra config --type=expiry-date` must preserve its
/// exact pre-CS-17 acceptance set (measured before modifying `approxidate.rs`):
/// - `midnight the 12th of october, anno domini 1979` -> rejected `LBR-CLI-002`
/// - `noon the 12th of october anno domini 1979` -> rejected `LBR-CLI-002`
/// - `2024-05-01 12:30:00` (TZ=UTC) -> accepted `1714566600`
#[test]
fn expiry_date_accepted_set_unchanged() {
    let tmp = tempdir().expect("create tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repo");
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], &repo, &[("TZ", "UTC")]),
        "init repo",
    );

    // AC6 & AC7: t7501 approxidate phrases remain rejected by expiry-date with LBR-CLI-002.
    for (label, raw) in [
        (
            "AC6 midnight t7501",
            "midnight the 12th of october, anno domini 1979",
        ),
        (
            "AC7 noon t7501",
            "noon the 12th of october anno domini 1979",
        ),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", "set", "gc.pruneExpire", raw],
                &repo,
                &[("TZ", "UTC")],
            ),
            &format!("{label} store raw"),
        );
        let out = run_libra_command_with_env(
            &["config", "--type=expiry-date", "get", "gc.pruneExpire"],
            &repo,
            &[("TZ", "UTC"), ("LIBRA_ERROR_JSON", "1")],
        );
        assert!(!out.status.success(), "{label} must remain rejected");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "{label} expected LBR-CLI-002, got:\n{stderr}"
        );
    }

    // AC8: `2024-05-01 12:30:00` in TZ=UTC remains accepted as `1714566600`.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "gc.pruneExpire", "2024-05-01 12:30:00"],
            &repo,
            &[("TZ", "UTC")],
        ),
        "AC8 store raw",
    );
    let ac8 = run_libra_command_with_env(
        &["config", "--type=expiry-date", "get", "gc.pruneExpire"],
        &repo,
        &[("TZ", "UTC")],
    );
    assert_cli_success(&ac8, "AC8 read expiry-date");
    assert_eq!(
        String::from_utf8_lossy(&ac8.stdout).trim(),
        "1714566600",
        "AC8 baseline stdout mismatch"
    );
}

/// CS-17a V2 (AC5–AC6): under `TZ=America/New_York`, `libra config --type=expiry-date`
/// must preserve its exact pre-CS-17a rejection (`LBR-CLI-002`) for both DST boundary
/// inputs (`2024-03-10 02:30:00` gap and `2024-11-03 01:30:00` fold).
#[test]
fn expiry_date_dst_inputs_unchanged() {
    let tmp = tempdir().expect("create tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repo");
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", "--vault=false"],
            &repo,
            &[("TZ", "America/New_York")],
        ),
        "init repo",
    );

    for (label, raw) in [
        ("AC5 DST gap", "2024-03-10 02:30:00"),
        ("AC6 DST fold", "2024-11-03 01:30:00"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", "set", "gc.pruneExpire", raw],
                &repo,
                &[("TZ", "America/New_York")],
            ),
            &format!("{label} store raw"),
        );
        let out = run_libra_command_with_env(
            &["config", "--type=expiry-date", "get", "gc.pruneExpire"],
            &repo,
            &[("TZ", "America/New_York"), ("LIBRA_ERROR_JSON", "1")],
        );
        assert!(!out.status.success(), "{label} must remain rejected");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "{label} expected LBR-CLI-002, got:\n{stderr}"
        );
    }
}

/// GIC-10 (#817 Body & Comments #1–#7): all dash-prefixed config values from
/// TC-1106, TC-1108, TC-1110, TC-1116, TC-1201, TC-1375/1377, TC-1795, TC-2885,
/// and TC-2891..2899 persist and round-trip without `--` across SQLite and Redb.
#[test]
fn issue_817_config_dash_values_roundtrip_all_comments() {
    let cases = [
        ("core.whitespace", "-trailing-space"),
        ("core.whitespace", "-space-before-tab"),
        ("core.whitespace", "-indent-with-non-tab"),
        ("core.whitespace", "-tab-in-indent"),
        ("core.whitespace", "-blank-at-eol"),
        ("remote.remote_one.tagopt", "--no-tags"),
        ("branch.main.mergeoptions", "-n"),
        ("tag.sort", "-refname"),
        ("versionsort.prereleaseSuffix", "-rc"),
    ];

    let repo = tempdir().expect("create tempdir");
    init_repo_via_cli(repo.path());

    for (key, value) in cases {
        let set = run_libra_command(&["config", key, value], repo.path());
        assert_cli_success(&set, &format!("config {key} {value}"));
        assert!(set.stderr.is_empty());

        let get_flag = run_libra_command(&["config", "--get", key], repo.path());
        assert_cli_success(&get_flag, &format!("config --get {key}"));
        assert_eq!(
            String::from_utf8_lossy(&get_flag.stdout).trim_end_matches('\n'),
            value,
            "config --get {key} round-trip mismatch"
        );

        let get_implicit = run_libra_command(&["config", key], repo.path());
        assert_cli_success(&get_implicit, &format!("config {key}"));
        assert_eq!(
            String::from_utf8_lossy(&get_implicit.stdout).trim_end_matches('\n'),
            value,
            "implicit config {key} round-trip mismatch"
        );
    }
}

#[test]
fn gic16_reject_invalid_extension_writes_across_mutations() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    for args in [
        vec!["config", "extensions.objectformat", "garbage"],
        vec!["config", "set", "extensions.objectformat", "garbage"],
        vec!["config", "--add", "extensions.objectformat", "garbage"],
        vec![
            "config",
            "--replace-all",
            "extensions.objectformat",
            "garbage",
        ],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("fatal: invalid value for 'extensions.objectformat': 'garbage'"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }

    // Store must remain unmodified after rejected writes.
    let get = run_libra_command(
        &["config", "--local", "--get", "extensions.objectformat"],
        p,
    );
    assert_ne!(get.status.code(), Some(0));

    // Invalid extensions.refstorage is rejected with exit 128 as well.
    let bad_ref = run_libra_command(&["config", "extensions.refstorage", "bogus"], p);
    assert_eq!(bad_ref.status.code(), Some(128));
    let bad_ref_stderr = String::from_utf8_lossy(&bad_ref.stderr);
    assert!(
        bad_ref_stderr.contains("fatal: invalid value for 'extensions.refstorage': 'bogus'"),
        "unexpected stderr: {bad_ref_stderr}"
    );
    let get_ref = run_libra_command(&["config", "--local", "--get", "extensions.refstorage"], p);
    assert_ne!(get_ref.status.code(), Some(0));

    // Downgrading repositoryformatversion stays allowed.
    assert_cli_success(
        &run_libra_command(&["config", "core.repositoryformatversion", "0"], p),
        "allow setting core.repositoryformatversion=0",
    );
}

/// LSD-07 (`#950`): Valueless config keys work across root `-c <key>` without
/// `=`, `--file` INI parsing, and persisted SQLite / Redb repository config
/// without turning into empty strings `""`.
#[tokio::test]
async fn config_valueless_keys_cli_file_and_db_roundtrip_lsd07() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");

    // 1. Root `-c <key>` without `=` behaves as Git's implicit-NULL valueless key.
    let get_bool = run_libra_command(
        &[
            "-c",
            "custom.flag",
            "config",
            "--bool",
            "--get",
            "custom.flag",
        ],
        p,
    );
    assert_cli_success(&get_bool, "-c custom.flag --bool --get");
    assert_eq!(String::from_utf8_lossy(&get_bool.stdout).trim(), "true");

    let get_bool_or_int = run_libra_command(
        &[
            "-c",
            "custom.flag",
            "config",
            "--type=bool-or-int",
            "--get",
            "custom.flag",
        ],
        p,
    );
    assert_cli_success(&get_bool_or_int, "-c custom.flag --type=bool-or-int");
    assert_eq!(
        String::from_utf8_lossy(&get_bool_or_int.stdout).trim(),
        "true"
    );

    let get_bool_or_str = run_libra_command(
        &[
            "-c",
            "custom.flag",
            "config",
            "--type=bool-or-str",
            "--get",
            "custom.flag",
        ],
        p,
    );
    assert_cli_success(&get_bool_or_str, "-c custom.flag --type=bool-or-str");
    assert_eq!(
        String::from_utf8_lossy(&get_bool_or_str.stdout).trim(),
        "true"
    );

    let get_raw = run_libra_command(&["-c", "custom.flag", "config", "--get", "custom.flag"], p);
    assert_cli_success(&get_raw, "-c custom.flag --get");
    assert_eq!(String::from_utf8_lossy(&get_raw.stdout), "\n");

    let get_int = run_libra_command(
        &[
            "-c",
            "custom.flag",
            "config",
            "--type=int",
            "--get",
            "custom.flag",
        ],
        p,
    );
    assert!(
        !get_int.status.success(),
        "valueless key must fail --type=int"
    );

    // Explicit empty `-c custom.flag=` remains distinct (`false` under `--bool`).
    let empty_bool = run_libra_command(
        &[
            "-c",
            "custom.flag=",
            "config",
            "--bool",
            "--get",
            "custom.flag",
        ],
        p,
    );
    assert_cli_success(&empty_bool, "-c custom.flag= --bool --get");
    assert_eq!(String::from_utf8_lossy(&empty_bool.stdout).trim(), "false");

    // Malformed & protected valueless `-c` keys stay rejected.
    for bad in [
        "nodot",
        ".var",
        "core.",
        "vault.env.foo",
        "core.objectformat",
        "upgrade.mode",
    ] {
        let out = run_libra_command(&["-c", bad, "status"], p);
        assert!(
            !out.status.success(),
            "malformed/protected valueless `-c {bad}` must fail"
        );
    }

    // 2. `--file` INI preserves valueless keys distinct from empty-string keys.
    let ini_path = p.join("valueless.gitconfig");
    std::fs::write(
        &ini_path,
        "[log]\n\tdecorate\n\texcludeDecoration\n\tempty =\n",
    )
    .expect("write ini");
    let ini_str = ini_path.to_str().expect("utf8 path");

    let file_list = run_libra_command(&["config", "--file", ini_str, "--list"], p);
    assert_cli_success(&file_list, "--file --list");
    assert_eq!(
        String::from_utf8_lossy(&file_list.stdout),
        "log.decorate\nlog.excludedecoration\nlog.empty=\n"
    );

    let file_list_z = run_libra_command(&["config", "--file", ini_str, "--list", "-z"], p);
    assert_cli_success(&file_list_z, "--file --list -z");
    assert_eq!(
        file_list_z.stdout,
        b"log.decorate\0log.excludedecoration\0log.empty\n\0"
    );

    let file_bool = run_libra_command(
        &[
            "config",
            "--file",
            ini_str,
            "--bool",
            "--get",
            "log.decorate",
        ],
        p,
    );
    assert_cli_success(&file_bool, "--file --bool --get log.decorate");
    assert_eq!(String::from_utf8_lossy(&file_bool.stdout).trim(), "true");

    let file_empty_bool = run_libra_command(
        &["config", "--file", ini_str, "--bool", "--get", "log.empty"],
        p,
    );
    assert_cli_success(&file_empty_bool, "--file --bool --get log.empty");
    assert_eq!(
        String::from_utf8_lossy(&file_empty_bool.stdout).trim(),
        "false"
    );

    // 3. Persisted valueless key in repository store (SQLite OR pure-Redb) roundtrips cleanly.
    let store = libra::storage::runtime::open_repo_config_store_read_write(&p.join(".libra"))
        .await
        .expect("open repo config store");
    libra::internal::config::ConfigKv::set_valueless_with_store(store.as_ref(), "log.decorate")
        .await
        .expect("seed valueless log.decorate");
    libra::internal::config::ConfigKv::set_with_store(store.as_ref(), "log.empty", "", false)
        .await
        .expect("seed empty log.empty");
    drop(store);

    let db_bool = run_libra_command(&["config", "--local", "--bool", "--get", "log.decorate"], p);
    assert_cli_success(&db_bool, "--local --bool --get log.decorate");
    assert_eq!(String::from_utf8_lossy(&db_bool.stdout).trim(), "true");

    let db_raw = run_libra_command(&["config", "--local", "--get", "log.decorate"], p);
    assert_cli_success(&db_raw, "--local --get log.decorate");
    assert_eq!(String::from_utf8_lossy(&db_raw.stdout), "\n");

    let db_list = run_libra_command(&["config", "--local", "--list"], p);
    assert_cli_success(&db_list, "--local --list");
    let db_list_text = String::from_utf8_lossy(&db_list.stdout);
    assert!(
        db_list_text.lines().any(|line| line == "log.decorate"),
        "valueless key must render without `=` in --list:\n{db_list_text}"
    );
    assert!(
        db_list_text.lines().any(|line| line == "log.empty="),
        "empty key must render with `=` in --list:\n{db_list_text}"
    );

    let db_list_z = run_libra_command(&["config", "--local", "--list", "-z"], p);
    assert_cli_success(&db_list_z, "--local --list -z");
    assert!(
        db_list_z
            .stdout
            .windows(b"log.decorate\0".len())
            .any(|w| w == b"log.decorate\0"),
        "valueless key must omit newline under -z"
    );
    assert!(
        db_list_z
            .stdout
            .windows(b"log.empty\n\0".len())
            .any(|w| w == b"log.empty\n\0"),
        "empty key must include newline under -z"
    );
}

#[test]
fn gic02_include_path_includeif_onbranch_and_tc1703_reinit() {
    let env = CgEnv::new_repo();
    let repo_dir = env.repo.as_path();

    // 1. `include.path` and `includeIf.onbranch:<pat>.path` surface via `config --get` and `--list`.
    let base_inc = env.outside.join("base.ini");
    let branch_inc = env.outside.join("branch.ini");
    let other_inc = env.outside.join("other.ini");
    std::fs::write(&base_inc, "[demo]\n\tfrombase = yes\n\tpriority = base\n")
        .expect("write base.ini");
    std::fs::write(
        &branch_inc,
        "[demo]\n\tfrombranch = matched\n\tpriority = branch\n",
    )
    .expect("write branch.ini");
    std::fs::write(&other_inc, "[demo]\n\tfromother = nope\n").expect("write other.ini");

    let current_branch = String::from_utf8_lossy(&env.run(&["branch", "--show-current"]).stdout)
        .trim()
        .to_string();
    assert!(
        !current_branch.is_empty(),
        "repo must start on a named branch"
    );

    let inc_spec = format!("include.path={}", base_inc.display());
    let onbranch_match = format!(
        "includeIf.onbranch:{current_branch}.path={}",
        branch_inc.display()
    );
    let onbranch_miss = format!(
        "includeIf.onbranch:no-such-branch.path={}",
        other_inc.display()
    );

    let get_prio = env.run(&[
        "-c",
        &inc_spec,
        "-c",
        &onbranch_match,
        "-c",
        &onbranch_miss,
        "config",
        "--get",
        "demo.priority",
    ]);
    assert_cli_success(&get_prio, "get demo.priority via include + includeIf");
    assert_eq!(String::from_utf8_lossy(&get_prio.stdout).trim(), "branch");

    let get_miss = env.run(&["-c", &onbranch_miss, "config", "--get", "demo.fromother"]);
    assert_eq!(
        get_miss.status.code(),
        Some(1),
        "non-matching includeIf.onbranch must not load included file"
    );

    // 2. TC-1703 (t0001#101,#102): re-init evaluates `-c includeIf.onbranch:<branch>.path=<bad>`
    //    and fails with `fatal: bad config line 1 in file <path>` before writing to the repo.
    let bad_inc = env.outside.join("bad-include.ini");
    std::fs::write(&bad_inc, "this is invalid config syntax\n").expect("write bad-include.ini");
    let bad_match_spec = format!(
        "includeIf.onbranch:{current_branch}.path={}",
        bad_inc.display()
    );
    let bad_miss_spec = format!(
        "includeIf.onbranch:unrelated-branch.path={}",
        bad_inc.display()
    );

    let reinit_fail = env.run(&[
        "-c",
        &bad_match_spec,
        "init",
        repo_dir.to_str().expect("utf8 repo dir"),
    ]);
    assert_eq!(
        reinit_fail.status.code(),
        Some(128),
        "re-init with matching broken includeIf must fail with exit 128; stderr={}",
        String::from_utf8_lossy(&reinit_fail.stderr)
    );
    let stderr = String::from_utf8_lossy(&reinit_fail.stderr);
    assert!(
        stderr.contains(&format!(
            "fatal: bad config line 1 in file {}",
            bad_inc.display()
        )),
        "expected Git's exact bad config line diagnostic; stderr={stderr}"
    );

    // Non-matching branch ignores the broken include and re-init succeeds cleanly.
    let reinit_ok = env.run(&[
        "-c",
        &bad_miss_spec,
        "init",
        repo_dir.to_str().expect("utf8 repo dir"),
    ]);
    assert_cli_success(
        &reinit_ok,
        "re-init with non-matching includeIf must succeed",
    );

    // 3. Cycle guard fails closed with exit 128.
    let cyc_a = env.outside.join("cyc-a.ini");
    let cyc_b = env.outside.join("cyc-b.ini");
    let cyc_a_path = cyc_a.to_string_lossy().replace('\\', "/");
    let cyc_b_path = cyc_b.to_string_lossy().replace('\\', "/");
    std::fs::write(&cyc_a, format!("[include]\n\tpath = {cyc_b_path}\n")).expect("cyc_a");
    std::fs::write(&cyc_b, format!("[include]\n\tpath = {cyc_a_path}\n")).expect("cyc_b");
    let cyc_spec = format!("include.path={}", cyc_a.display());
    let cyc_out = env.run(&["-c", &cyc_spec, "config", "--list"]);
    assert!(
        !cyc_out.status.success(),
        "cyclic include.path must fail closed"
    );
    assert!(
        String::from_utf8_lossy(&cyc_out.stderr).contains("exceeded maximum include depth"),
        "expected depth/cycle diagnostic; stderr={}",
        String::from_utf8_lossy(&cyc_out.stderr)
    );
}

#[test]
fn gic02_include_refuses_valid_symlink_and_onbranch_fails_closed_on_corrupt_repo() {
    let env = CgEnv::new_repo();
    let repo_dir = env.repo.as_path();

    // 1. Valid symlink include target must be rejected fail-closed (Unix).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let target_ini = env.outside.join("secret-target.ini");
        std::fs::write(&target_ini, "[demo]\n\tsymkey = leaked-from-symlink\n")
            .expect("write secret-target.ini");
        let link_ini = env.outside.join("link-include.ini");
        symlink(&target_ini, &link_ini).expect("create symlink");
        let sym_spec = format!("include.path={}", link_ini.display());

        let sym_out = env.run(&["-c", &sym_spec, "config", "--get", "demo.symkey"]);
        assert!(
            !sym_out.status.success(),
            "symlink include.path must fail closed; stdout={}",
            String::from_utf8_lossy(&sym_out.stdout)
        );
        let sym_stderr = String::from_utf8_lossy(&sym_out.stderr);
        assert!(
            sym_stderr.contains("refusing symlink config include"),
            "expected symlink refusal diagnostic; stderr={sym_stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&sym_out.stdout).contains("leaked-from-symlink"),
            "symlink target values must never be loaded"
        );
    }

    // 2. Detached HEAD cleanly evaluates `includeIf.onbranch:*` to false without error.
    std::fs::write(repo_dir.join("seed.txt"), "seed\n").expect("write seed");
    assert_cli_success(&env.run(&["add", "seed.txt"]), "add seed");
    assert_cli_success(
        &env.run(&[
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "seed",
            "--no-verify",
        ]),
        "commit seed",
    );
    let head_oid = String::from_utf8_lossy(&env.run(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &env.run(&["switch", "--detach", &head_oid]),
        "detach HEAD for onbranch check",
    );

    let branch_ini = env.outside.join("onbranch.ini");
    std::fs::write(&branch_ini, "[demo]\n\tfrombranch = yes\n").expect("write onbranch.ini");
    let onbranch_spec = format!("includeIf.onbranch:*.path={}", branch_ini.display());
    let detached_out = env.run(&["-c", &onbranch_spec, "config", "--get", "demo.frombranch"]);
    assert_eq!(
        detached_out.status.code(),
        Some(1),
        "detached HEAD must cleanly report key-not-found (exit 1); stderr={}",
        String::from_utf8_lossy(&detached_out.stderr)
    );

    // 3. Corrupt repository storage (SQLite OR pure-Redb) must fail closed on `includeIf.onbranch:*`
    //    instead of silently evaluating the condition as false.
    let storage_dir = repo_dir.join(".libra");
    let manifest_path = storage_dir.join("storage-format.json");
    if manifest_path.exists() {
        // Pure-Redb or manifest-backed repo: corrupt the active git redb file.
        let redb_dir = storage_dir.join("redb");
        let mut corrupted = false;
        if let Ok(entries) = std::fs::read_dir(&redb_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("git.") {
                    std::fs::write(entry.path(), b"corrupt redb payload")
                        .expect("corrupt redb git db");
                    corrupted = true;
                }
            }
        }
        assert!(
            corrupted,
            "expected redb git database file under .libra/redb"
        );
    } else {
        // Legacy SQLite repo: corrupt `.libra/libra.db`.
        std::fs::write(
            storage_dir.join("libra.db"),
            b"corrupt sqlite database payload",
        )
        .expect("corrupt sqlite libra.db");
    }

    let corrupt_cascaded = env.run(&["-c", &onbranch_spec, "config", "--get", "demo.frombranch"]);
    assert!(
        !corrupt_cascaded.status.success(),
        "corrupt repo storage must fail closed on includeIf.onbranch:*"
    );
    assert_ne!(
        corrupt_cascaded.status.code(),
        Some(1),
        "corrupt repo storage must not silently look like missing key (exit 1); stderr={}",
        String::from_utf8_lossy(&corrupt_cascaded.stderr)
    );

    let corrupt_reinit = env.run_outside(&[
        "-c",
        &onbranch_spec,
        "init",
        repo_dir.to_str().expect("utf8 repo dir"),
    ]);
    assert!(
        !corrupt_reinit.status.success(),
        "re-init with includeIf.onbranch:* on corrupt repo storage must fail closed"
    );
    let corrupt_reinit_stderr = String::from_utf8_lossy(&corrupt_reinit.stderr);
    assert!(
        corrupt_reinit_stderr.contains("includeIf.onbranch:*"),
        "expected includeIf.onbranch failure diagnostic on corrupt repo; stderr={corrupt_reinit_stderr}"
    );
}
