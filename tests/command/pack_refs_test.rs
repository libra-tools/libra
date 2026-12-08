//! Integration tests for `libra pack-refs` (`CSR2-03` / `#676`).
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::fs;

use libra::{
    command::pack_refs::{self, PackRefsArgs},
    utils::{output::OutputConfig, test},
};
use serial_test::serial;

use super::*;

fn default_pack_refs_args() -> PackRefsArgs {
    PackRefsArgs {
        all: false,
        no_all: false,
        prune: false,
        no_prune: false,
        auto: false,
        no_auto: false,
        include: Vec::new(),
        exclude: Vec::new(),
    }
}

/// CSR2-03 AC2: `pack_refs::execute_safe` with `--all --prune` packs DB-backed
/// branches, lightweight/annotated tags (with peeled `^<commit>` lines), and
/// loose ref files under `.libra/refs/`, pruning loose files while keeping
/// DB-backed refs readable on both SQLite and pure-Redb backends.
#[tokio::test]
#[serial(cwd)]
async fn pack_refs_all_prune_packs_db_and_loose_refs_with_peeled_tags() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "topic"], root),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1.0", "-m", "annotated release"], root),
        "tag -a v1.0",
    );
    assert_cli_success(&run_libra_command(&["tag", "light"], root), "tag light");

    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Seed a loose ref file and a loose symbolic ref under `.libra/refs/`.
    let loose_branch = root.join(".libra/refs/heads/loose-only");
    fs::create_dir_all(loose_branch.parent().unwrap()).unwrap();
    fs::write(&loose_branch, format!("{head_oid}\n")).unwrap();
    let loose_symref = root.join(".libra/refs/heads/sym-keep");
    fs::write(&loose_symref, "ref: refs/heads/main\n").unwrap();

    let _guard = test::ChangeDirGuard::new(root);
    let args = PackRefsArgs {
        all: true,
        prune: true,
        ..default_pack_refs_args()
    };
    pack_refs::execute_safe(args, &OutputConfig::default())
        .await
        .expect("pack-refs --all --prune");

    let packed = fs::read_to_string(root.join(".libra/packed-refs"))
        .expect("packed-refs file must be created");
    assert!(
        packed.starts_with("# pack-refs with: peeled fully-peeled sorted\n"),
        "expected standard packed-refs header, got:\n{packed}"
    );
    assert!(
        packed.contains(&format!("{head_oid} refs/heads/main\n")),
        "missing refs/heads/main in packed-refs:\n{packed}"
    );
    assert!(
        packed.contains(&format!("{head_oid} refs/heads/topic\n")),
        "missing refs/heads/topic in packed-refs:\n{packed}"
    );
    assert!(
        packed.contains(&format!("{head_oid} refs/heads/loose-only\n")),
        "missing refs/heads/loose-only in packed-refs:\n{packed}"
    );
    assert!(
        packed.contains(&format!("{head_oid} refs/tags/light\n")),
        "missing refs/tags/light in packed-refs:\n{packed}"
    );
    assert!(
        packed.contains("refs/tags/v1.0\n") && packed.contains(&format!("^{head_oid}\n")),
        "missing annotated tag and peeled line in packed-refs:\n{packed}"
    );
    assert!(
        !packed.contains("refs/heads/sym-keep"),
        "symbolic ref must not be packed:\n{packed}"
    );

    // Loose regular ref was pruned; loose symbolic ref was kept untouched.
    assert!(
        !loose_branch.exists(),
        "packed loose ref must be pruned when --prune is enabled"
    );
    assert!(
        loose_symref.exists(),
        "symbolic loose ref must never be pruned"
    );

    // DB-backed branches and tags remain intact after pack-refs.
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], root),
        "topic branch still resolves",
    );
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/tags/v1.0"], root),
        "v1.0 tag still resolves",
    );
}

/// CSR2-03: `--no-prune` writes `.libra/packed-refs` while keeping loose ref
/// files intact, and default (no `--all`) packs tags only while `--include` /
/// `--exclude` filter matched refs.
#[tokio::test]
#[serial(cwd)]
async fn pack_refs_no_prune_and_include_exclude_filters() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(&run_libra_command(&["branch", "keep"], root), "branch keep");
    assert_cli_success(&run_libra_command(&["branch", "skip"], root), "branch skip");
    assert_cli_success(&run_libra_command(&["tag", "v1"], root), "tag v1");

    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    let loose_keep = root.join(".libra/refs/heads/loose-keep");
    fs::create_dir_all(loose_keep.parent().unwrap()).unwrap();
    fs::write(&loose_keep, format!("{head_oid}\n")).unwrap();

    let _guard = test::ChangeDirGuard::new(root);

    // 1. Default (without `--all`): packs tags only.
    pack_refs::execute_safe(default_pack_refs_args(), &OutputConfig::default())
        .await
        .expect("default pack-refs");
    let packed_tags = fs::read_to_string(root.join(".libra/packed-refs")).unwrap();
    assert!(packed_tags.contains("refs/tags/v1\n"));
    assert!(
        !packed_tags.contains("refs/heads/keep\n"),
        "default pack-refs without --all should only pack tags:\n{packed_tags}"
    );
    assert!(
        loose_keep.exists(),
        "unselected loose branch must not be pruned"
    );

    // 2. `--all --no-prune --exclude refs/heads/skip` keeps loose files and excludes `skip`.
    fs::remove_file(root.join(".libra/packed-refs")).unwrap();
    let args = PackRefsArgs {
        all: true,
        no_prune: true,
        exclude: vec!["refs/heads/skip".to_string()],
        ..default_pack_refs_args()
    };
    pack_refs::execute_safe(args, &OutputConfig::default())
        .await
        .expect("pack-refs --all --no-prune --exclude");
    let packed_filtered = fs::read_to_string(root.join(".libra/packed-refs")).unwrap();
    assert!(packed_filtered.contains("refs/heads/keep\n"));
    assert!(packed_filtered.contains("refs/heads/loose-keep\n"));
    assert!(
        !packed_filtered.contains("refs/heads/skip\n"),
        "excluded ref must be omitted:\n{packed_filtered}"
    );
    assert!(
        loose_keep.exists(),
        "--no-prune must preserve loose ref file"
    );
}

/// CSR2-03 AC2 (`TC-0322` / `t/t2011-checkout-invalid-head.sh#10`): after
/// packing refs (`pack-refs --all --prune`), switching with
/// `checkout --detach main` from a D/F-colliding unborn HEAD
/// (`refs/heads/outer` while `refs/heads/outer/inner` exists) with staged
/// `world` exits 0, detaches HEAD at `main`, and preserves staged `world`.
#[tokio::test]
#[serial(cwd)]
async fn pack_refs_all_prune_then_checkout_detach_from_df_unborn_head_tc0322() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "outer/inner", "main"], root),
        "branch outer/inner",
    );

    {
        let _guard = test::ChangeDirGuard::new(root);
        let args = PackRefsArgs {
            all: true,
            prune: true,
            ..default_pack_refs_args()
        };
        pack_refs::execute_safe(args, &OutputConfig::default())
            .await
            .expect("pack-refs --all --prune");
    }

    let packed = fs::read_to_string(root.join(".libra/packed-refs")).unwrap();
    assert!(
        packed.contains("refs/heads/outer/inner\n"),
        "outer/inner must be packed:\n{packed}"
    );

    // Point HEAD to unborn D/F-colliding `refs/heads/outer` and stage `world`.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/outer"], root),
        "symbolic-ref HEAD refs/heads/outer",
    );
    fs::write(root.join("world"), "hello world\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "world"], root), "add world");

    let detach = run_libra_command(&["checkout", "--detach", "main"], root);
    assert_cli_success(
        &detach,
        "checkout --detach main from packed D/F unborn HEAD",
    );

    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after, main_oid, "HEAD must detach at main");

    let cur_branch =
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim()
            .to_string();
    assert!(cur_branch.is_empty(), "HEAD must be detached");

    let status = run_libra_command(&["status", "--porcelain"], root);
    assert_cli_success(&status, "status --porcelain");
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains("A  world"),
        "staged world must be preserved across --detach, got:\n{status_out}"
    );
}

/// Subprocess CLI verification for `libra pack-refs --all --prune` (`TC-0322`).
#[test]
fn pack_refs_cli_subprocess_all_prune_tc0322() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "outer/inner", "main"], root),
        "branch outer/inner",
    );
    assert_cli_success(
        &run_libra_command(&["pack-refs", "--all", "--prune"], root),
        "libra pack-refs --all --prune",
    );
    let packed = fs::read_to_string(root.join(".libra/packed-refs")).unwrap();
    assert!(packed.contains("refs/heads/main\n"));
    assert!(packed.contains("refs/heads/outer/inner\n"));
}

/// Regression test for pack-refs `--prune` concurrency safety:
/// (a) a loose ref modified to a new OID before prune is NOT deleted, and
/// (b) a loose ref locked by `<ref>.lock` is NOT deleted (and its lockfile
///     is neither deleted nor packed into `packed-refs`).
#[tokio::test]
#[serial(cwd)]
async fn pack_refs_prune_preserves_modified_and_locked_loose_refs() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let first_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();

    // Create a second distinct commit so we have two valid repository OIDs.
    fs::write(root.join("second.txt"), "second commit\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "second.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second"], root),
        "commit second",
    );
    let second_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_ne!(first_oid, second_oid);

    let refs_root = root.join(".libra/refs");
    let heads = refs_root.join("heads");
    fs::create_dir_all(&heads).unwrap();

    // (a) Simulate a loose ref whose OID changed between packing `first_oid`
    // and pruning: `prune_loose_ref_if_unchanged` must keep the loose ref.
    let modified_ref = heads.join("concurrent-update");
    fs::write(&modified_ref, format!("{second_oid}\n")).unwrap();
    {
        let _guard = test::ChangeDirGuard::new(root);
        let pruned = libra::command::maintenance::prune_loose_ref_if_unchanged(
            &refs_root,
            &modified_ref,
            &first_oid,
        )
        .expect("prune check on concurrently modified loose ref");
        assert!(
            !pruned,
            "loose ref updated to a new OID before prune must NOT be deleted"
        );
    }
    assert_eq!(
        fs::read_to_string(&modified_ref).unwrap().trim(),
        second_oid,
        "updated loose ref content must remain intact"
    );
    assert!(
        !heads.join("concurrent-update.lock").exists(),
        "temporary prune lockfile must be removed after skipping"
    );

    // (b) A loose ref guarded by `<ref>.lock` must NOT be pruned during
    // `pack-refs --all --prune`, while an unlocked loose ref is still pruned.
    let locked_ref = heads.join("locked-ref");
    let locked_ref_lock = heads.join("locked-ref.lock");
    let unlocked_ref = heads.join("unlocked-ref");
    fs::write(&locked_ref, format!("{first_oid}\n")).unwrap();
    fs::write(&locked_ref_lock, format!("{second_oid}\n")).unwrap();
    fs::write(&unlocked_ref, format!("{first_oid}\n")).unwrap();

    {
        let _guard = test::ChangeDirGuard::new(root);
        let args = PackRefsArgs {
            all: true,
            prune: true,
            ..default_pack_refs_args()
        };
        pack_refs::execute_safe(args, &OutputConfig::default())
            .await
            .expect("pack-refs --all --prune with locked ref");
    }

    let packed = fs::read_to_string(root.join(".libra/packed-refs")).unwrap();
    assert!(
        packed.contains(&format!("{first_oid} refs/heads/locked-ref\n")),
        "locked-ref should still be recorded in packed-refs:\n{packed}"
    );
    assert!(
        !packed.contains("locked-ref.lock"),
        ".lock files must never be packed into packed-refs:\n{packed}"
    );
    assert!(
        locked_ref.exists(),
        "loose ref with an active <ref>.lock must NOT be deleted"
    );
    assert!(
        locked_ref_lock.exists(),
        "pre-existing <ref>.lock owned by another writer must NOT be removed"
    );
    assert!(
        !unlocked_ref.exists(),
        "unlocked unchanged loose ref must still be pruned"
    );
}
