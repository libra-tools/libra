//! Integration tests for `libra commit-graph` (`CSR2-02` / `#671`).
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::fs;

use super::*;

#[test]
fn commit_graph_write_reachable_edge_chunk_verify_and_corruption() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Build root + 3 diverged branches + octopus merge (3 parents -> exercises EDGE chunk).
    fs::write(p.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "commit root",
    );

    for branch in ["b1", "b2", "b3"] {
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", branch, "main"], p),
            "checkout branch",
        );
        fs::write(p.join(format!("{branch}.txt")), format!("{branch}\n")).expect("write branch");
        assert_cli_success(
            &run_libra_command(&["add", &format!("{branch}.txt")], p),
            "add branch",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", branch, "--no-verify"], p),
            "commit branch",
        );
    }
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "b1", "b2", "b3", "-m", "octopus"], p),
        "octopus merge",
    );

    let write_out = run_libra_command(
        &["commit-graph", "write", "--reachable", "--no-progress"],
        p,
    );
    assert_cli_success(&write_out, "commit-graph write --reachable");

    let graph_path = p.join(".libra/objects/info/commit-graph");
    assert!(graph_path.is_file(), "commit-graph file must exist");
    let raw = fs::read(&graph_path).expect("read commit-graph");
    assert_eq!(&raw[..4], b"CGPH", "commit-graph magic header");

    let verify_out = run_libra_command(&["commit-graph", "verify", "--no-progress"], p);
    assert_cli_success(&verify_out, "commit-graph verify");
    let shallow_out = run_libra_command(&["commit-graph", "verify", "--shallow"], p);
    assert_cli_success(&shallow_out, "commit-graph verify --shallow");

    // `--json` output works cleanly for both write and verify.
    let json_write = run_libra_command(&["--json", "commit-graph", "write", "--reachable"], p);
    assert_cli_success(&json_write, "--json commit-graph write");
    let parsed_write = parse_json_stdout(&json_write);
    assert_eq!(parsed_write["ok"], true);
    assert!(
        parsed_write["data"]["commits_written"]
            .as_u64()
            .unwrap_or(0)
            >= 5,
        "expected >= 5 commits in graph: {parsed_write}"
    );

    let json_verify = run_libra_command(&["--json", "commit-graph", "verify"], p);
    assert_cli_success(&json_verify, "--json commit-graph verify");
    let parsed_verify = parse_json_stdout(&json_verify);
    assert_eq!(parsed_verify["ok"], true);
    assert_eq!(parsed_verify["data"]["valid"], true);

    // Corrupt a byte in the commit-graph file and assert `verify` fails closed.
    let mut corrupted = fs::read(&graph_path).expect("read graph for corruption");
    let last_idx = corrupted.len().saturating_sub(1);
    corrupted[last_idx] ^= 0xff;
    fs::write(&graph_path, corrupted).expect("write corrupted graph");

    let corrupt_verify = run_libra_command(&["commit-graph", "verify"], p);
    assert!(
        !corrupt_verify.status.success(),
        "corrupted commit-graph must fail verify"
    );
}

#[test]
fn commit_graph_stdin_commits_append_and_split_chain() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let stdin_out = run_libra_command_with_stdin(
        &["commit-graph", "write", "--stdin-commits"],
        p,
        &format!("{c1}\n"),
    );
    assert_cli_success(&stdin_out, "commit-graph write --stdin-commits");
    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify"], p),
        "verify c1",
    );

    // Add c2 and `--append` into the graph.
    fs::write(p.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "write", "--reachable", "--append"], p),
        "commit-graph write --append",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify"], p),
        "verify appended",
    );

    // Switch to split chain with `--split=no-merge`, add c3, write second layer, then `--split=replace`.
    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--split=replace"],
            p,
        ),
        "commit-graph write --split=replace",
    );
    let chain_path = p.join(".libra/objects/info/commit-graphs/commit-graph-chain");
    assert!(
        chain_path.is_file(),
        "commit-graph-chain must exist after --split"
    );
    let chain1 = fs::read_to_string(&chain_path).expect("read chain1");
    assert_eq!(
        chain1.lines().count(),
        1,
        "expected 1 layer after replace: {chain1}"
    );

    fs::write(p.join("f.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "commit c3",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
            p,
        ),
        "commit-graph write --split=no-merge",
    );
    let chain2 = fs::read_to_string(&chain_path).expect("read chain2");
    assert_eq!(
        chain2.lines().count(),
        2,
        "expected 2 layers after no-merge: {chain2}"
    );

    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify"], p),
        "verify split chain",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify", "--shallow"], p),
        "verify --shallow split chain",
    );

    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--split=replace"],
            p,
        ),
        "collapse split chain with replace",
    );
    let chain3 = fs::read_to_string(&chain_path).expect("read chain3");
    assert_eq!(
        chain3.lines().count(),
        1,
        "expected 1 layer after second replace: {chain3}"
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify"], p),
        "verify collapsed",
    );
}

#[test]
fn commit_graph_stdin_packs_object_dir_and_sha256() {
    // 1. `--stdin-packs` + `--object-dir` on SHA-1 repo.
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("a.txt"), "alpha\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "alpha", "--no-verify"], p),
        "commit alpha",
    );
    assert_cli_success(&run_libra_command(&["repack", "-a", "-d"], p), "repack");

    let pack_dir = p.join(".libra/objects/pack");
    let idx_name = fs::read_dir(&pack_dir)
        .expect("read pack dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|name| name.ends_with(".idx"))
        .expect("expected .idx file after repack");

    let pack_write = run_libra_command_with_stdin(
        &["commit-graph", "write", "--stdin-packs"],
        p,
        &format!("{idx_name}\n"),
    );
    assert_cli_success(&pack_write, "commit-graph write --stdin-packs");

    let other_dir = tempdir().expect("other dir");
    let obj_dir = p.join(".libra/objects");
    let verify_obj_dir = run_libra_command(
        &[
            "commit-graph",
            "verify",
            "--object-dir",
            obj_dir.to_str().unwrap(),
        ],
        other_dir.path(),
    );
    assert_cli_success(&verify_obj_dir, "commit-graph verify --object-dir");

    // 2. SHA-256 repository support.
    let sha256_repo = tempdir().expect("sha256 repo");
    let s = sha256_repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], s),
        "init sha256",
    );
    configure_identity_via_cli(s);
    fs::write(s.join("s.txt"), "sha256\n").expect("write s");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], s), "add s");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sha256 commit", "--no-verify"], s),
        "commit s",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "write", "--reachable"], s),
        "sha256 commit-graph write",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify"], s),
        "sha256 commit-graph verify",
    );
}

#[test]
fn commit_graph_append_and_split_fail_closed_on_corrupt_existing_graph() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "write", "--reachable"], p),
        "write initial commit-graph",
    );

    // Corrupt existing single `commit-graph` file.
    let graph_path = p.join(".libra/objects/info/commit-graph");
    let corrupt_bytes = b"CORRUPT_SINGLE_COMMIT_GRAPH_BYTES".to_vec();
    fs::write(&graph_path, &corrupt_bytes).expect("corrupt commit-graph");

    fs::write(p.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    let chain_path = p.join(".libra/objects/info/commit-graphs/commit-graph-chain");
    for argv in [
        &["commit-graph", "write", "--reachable", "--append"][..],
        &["commit-graph", "write", "--reachable", "--split=no-merge"][..],
        &["commit-graph", "write", "--reachable", "--split"][..],
    ] {
        let out = run_libra_command(argv, p);
        assert!(
            !out.status.success(),
            "{argv:?} must fail closed on corrupt existing commit-graph; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(&graph_path).expect("read corrupt commit-graph"),
            corrupt_bytes,
            "{argv:?} must not overwrite corrupt commit-graph"
        );
        assert!(
            !chain_path.exists(),
            "{argv:?} must not create commit-graph-chain after failing"
        );
    }

    // Replace explicitly creates a clean split chain, then corrupt the split chain and verify
    // `--append` and `--split=no-merge` fail closed without overwriting it.
    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--split=replace"],
            p,
        ),
        "replace with clean split chain",
    );
    assert!(chain_path.is_file());

    let corrupt_chain = b"not-a-valid-oid-in-chain\n".to_vec();
    fs::write(&chain_path, &corrupt_chain).expect("corrupt commit-graph-chain");

    fs::write(p.join("f.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "commit c3",
    );

    for argv in [
        &["commit-graph", "write", "--reachable", "--append"][..],
        &["commit-graph", "write", "--reachable", "--split=no-merge"][..],
    ] {
        let out = run_libra_command(argv, p);
        assert!(
            !out.status.success(),
            "{argv:?} must fail closed on corrupt commit-graph-chain; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(&chain_path).expect("read corrupt chain"),
            corrupt_chain,
            "{argv:?} must not overwrite corrupt commit-graph-chain"
        );
    }
}

fn parse_cgph_chunks(raw: &[u8]) -> std::collections::HashMap<[u8; 4], Vec<u8>> {
    assert!(raw.len() >= 20 && &raw[0..4] == b"CGPH", "valid CGPH magic");
    let num_chunks = raw[6] as usize;
    let mut toc = Vec::with_capacity(num_chunks + 1);
    for i in 0..=num_chunks {
        let off = 8 + i * 12;
        let id = [raw[off], raw[off + 1], raw[off + 2], raw[off + 3]];
        let chunk_off = u64::from_be_bytes([
            raw[off + 4],
            raw[off + 5],
            raw[off + 6],
            raw[off + 7],
            raw[off + 8],
            raw[off + 9],
            raw[off + 10],
            raw[off + 11],
        ]) as usize;
        toc.push((id, chunk_off));
    }
    let mut map = std::collections::HashMap::new();
    for i in 0..num_chunks {
        map.insert(toc[i].0, raw[toc[i].1..toc[i + 1].1].to_vec());
    }
    map
}

#[test]
fn commit_graph_changed_paths_writes_and_verifies_bidx_bdat_and_matches_git_oracle() {
    use sha1::Digest as _;

    const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };

    // 1. Dual-backend native Libra repo test (SQLite & pure-Redb) with `--changed-paths`.
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("a/b")).expect("mkdir a/b");
    fs::write(p.join("a/b/c.txt"), "hello\n").expect("write c.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );

    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--changed-paths"],
            p,
        ),
        "libra commit-graph write --reachable --changed-paths",
    );

    let graph_path = p.join(".libra/objects/info/commit-graph");
    let raw = fs::read(&graph_path).expect("read commit-graph");
    let chunks = parse_cgph_chunks(&raw);
    let bidx = chunks.get(b"BIDX").expect("BIDX chunk must be present");
    let bdat = chunks.get(b"BDAT").expect("BDAT chunk must be present");
    assert_eq!(bidx.len(), 4, "1 commit -> 4-byte BIDX");
    assert!(
        bdat.len() >= 16,
        "BDAT must contain 12-byte header + filter"
    );
    assert_eq!(u32::from_be_bytes([bdat[0], bdat[1], bdat[2], bdat[3]]), 1);
    assert_eq!(u32::from_be_bytes([bdat[4], bdat[5], bdat[6], bdat[7]]), 7);
    assert_eq!(
        u32::from_be_bytes([bdat[8], bdat[9], bdat[10], bdat[11]]),
        10
    );
    assert_eq!(
        hex::encode(&bdat[12..]),
        "a550570d",
        "single-commit BDAT filter for a/b/c.txt must match Git v1 reference bytes"
    );

    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify"], p),
        "libra commit-graph verify with BIDX/BDAT",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "verify", "--shallow"], p),
        "libra commit-graph verify --shallow with BIDX/BDAT",
    );

    // Corrupt a Bloom filter payload byte AND recompute the SHA-1 trailer checksum so
    // non-shallow verify must catch the tampered Bloom filter specifically!
    let mut tampered = raw.clone();
    let num_chunks = tampered[6] as usize;
    let mut bdat_start = None;
    for i in 0..num_chunks {
        let off = 8 + i * 12;
        if &tampered[off..off + 4] == b"BDAT" {
            let start = u64::from_be_bytes([
                tampered[off + 4],
                tampered[off + 5],
                tampered[off + 6],
                tampered[off + 7],
                tampered[off + 8],
                tampered[off + 9],
                tampered[off + 10],
                tampered[off + 11],
            ]) as usize;
            bdat_start = Some(start);
        }
    }
    let bdat_payload_off = bdat_start.expect("BDAT offset") + 12;
    tampered[bdat_payload_off] = 0x00;
    let trailer_off = tampered.len() - 20;
    let new_digest = sha1::Sha1::digest(&tampered[..trailer_off]);
    tampered[trailer_off..].copy_from_slice(&new_digest);
    fs::write(&graph_path, &tampered).expect("write tampered BDAT graph");
    let tampered_verify = run_libra_command(&["commit-graph", "verify"], p);
    assert!(
        !tampered_verify.status.success(),
        "tampered BDAT filter bytes must fail commit-graph verify even with valid file checksum"
    );

    // 2. Direct `/usr/bin/git commit-graph verify` oracle test in a `/tmp` tempdir!
    #[cfg(windows)]
    let git_available = std::process::Command::new(GIT_BIN)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(not(windows))]
    let git_available = std::path::Path::new(GIT_BIN).is_file();
    if !git_available {
        return;
    }
    let git_dir = tempfile::Builder::new()
        .prefix("libra-cg-bloom-oracle-")
        .tempdir_in(std::env::temp_dir())
        .expect("tmp git dir");
    let g = git_dir.path();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new(GIT_BIN)
            .args(args)
            .current_dir(g)
            .output()
            .expect("spawn /usr/bin/git");
        assert!(
            out.status.success(),
            "git {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Oracle"]);
    run_git(&["config", "user.email", "oracle@example.com"]);

    // c1: root commit with nested path a/b/c.txt
    fs::create_dir_all(g.join("a/b")).expect("mkdir a/b");
    fs::write(g.join("a/b/c.txt"), "hello\n").expect("write c.txt");
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", "c1"]);

    // c2: empty diff commit -> [0x00]
    run_git(&["commit", "--allow-empty", "-m", "c2"]);

    // c3: branch + merge + non-ASCII UTF-8 path dir/café.txt
    run_git(&["checkout", "-b", "side"]);
    fs::create_dir_all(g.join("dir")).expect("mkdir dir");
    fs::write(g.join("dir/café.txt"), "cafe\n").expect("write cafe");
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", "side-cafe"]);

    run_git(&["checkout", "main"]);
    fs::write(g.join("a/b/c.txt"), "hello2\n").expect("modify c.txt");
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", "main-edit"]);
    run_git(&["merge", "--no-ff", "side", "-m", "merge-side"]);

    // c5: > 512 changed paths -> [0xff] truncated Bloom filter
    fs::create_dir_all(g.join("many")).expect("mkdir many");
    for i in 0..513 {
        fs::write(g.join(format!("many/f{i:03}.txt")), format!("{i}\n")).expect("write many file");
    }
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", "many-files"]);

    let tip = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let git_obj_dir = g.join(".git/objects");

    // Write single-file commit-graph WITH `--changed-paths` via `libra`.
    let libra_write = run_libra_command_with_stdin(
        &[
            "commit-graph",
            "write",
            "--stdin-commits",
            "--changed-paths",
            "--object-dir",
            git_obj_dir.to_str().expect("obj dir str"),
        ],
        g,
        &format!("{tip}\n"),
    );
    assert_cli_success(&libra_write, "libra write --changed-paths on git repo");

    // Verify with `/usr/bin/git commit-graph verify` AND `libra commit-graph verify`!
    let git_verify = run_git(&["commit-graph", "verify"]);
    assert!(
        git_verify.stderr.is_empty(),
        "git commit-graph verify must pass cleanly, stderr={}",
        String::from_utf8_lossy(&git_verify.stderr)
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit-graph",
                "verify",
                "--object-dir",
                git_obj_dir.to_str().expect("obj dir str"),
            ],
            g,
        ),
        "libra verify on git repo",
    );

    // Confirm Git pathspec history walk using our BIDX/BDAT returns the exact commits for `a/b/c.txt` and `dir/café.txt`.
    let log_c =
        String::from_utf8_lossy(&run_git(&["log", "--format=%s", "--", "a/b/c.txt"]).stdout)
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(",");
    assert_eq!(log_c, "main-edit,c1");
    let log_cafe =
        String::from_utf8_lossy(&run_git(&["log", "--format=%s", "--", "dir/café.txt"]).stdout)
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(",");
    assert_eq!(log_cafe, "side-cafe");

    // Now test split chain (`--split=replace` + new commit + `--split=no-merge`) with `--changed-paths`!
    assert_cli_success(
        &run_libra_command_with_stdin(
            &[
                "commit-graph",
                "write",
                "--stdin-commits",
                "--changed-paths",
                "--split=replace",
                "--object-dir",
                git_obj_dir.to_str().expect("obj dir str"),
            ],
            g,
            &format!("{tip}\n"),
        ),
        "libra split=replace --changed-paths",
    );

    fs::write(g.join("top_layer.txt"), "top\n").expect("write top_layer.txt");
    run_git(&["add", "top_layer.txt"]);
    run_git(&["commit", "-m", "top-layer"]);
    let tip2 = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command_with_stdin(
            &[
                "commit-graph",
                "write",
                "--stdin-commits",
                "--changed-paths",
                "--split=no-merge",
                "--object-dir",
                git_obj_dir.to_str().expect("obj dir str"),
            ],
            g,
            &format!("{tip2}\n"),
        ),
        "libra split=no-merge --changed-paths",
    );

    // Check BOTH split layers contain BIDX + BDAT and pass `/usr/bin/git commit-graph verify`!
    let chain = fs::read_to_string(git_obj_dir.join("info/commit-graphs/commit-graph-chain"))
        .expect("read split chain");
    let layer_hashes: Vec<&str> = chain.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(layer_hashes.len(), 2, "expected 2 split layers");
    for h in &layer_hashes {
        let layer_bytes = fs::read(git_obj_dir.join(format!("info/commit-graphs/graph-{h}.graph")))
            .expect("read split layer");
        let layer_chunks = parse_cgph_chunks(&layer_bytes);
        assert!(layer_chunks.contains_key(b"BIDX"), "layer {h} missing BIDX");
        assert!(layer_chunks.contains_key(b"BDAT"), "layer {h} missing BDAT");
    }

    let git_verify_split = run_git(&["commit-graph", "verify"]);
    assert!(
        git_verify_split.stderr.is_empty(),
        "git commit-graph verify on split BIDX/BDAT must pass cleanly, stderr={}",
        String::from_utf8_lossy(&git_verify_split.stderr)
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit-graph",
                "verify",
                "--object-dir",
                git_obj_dir.to_str().expect("obj dir str"),
            ],
            g,
        ),
        "libra verify split BIDX/BDAT on git repo",
    );
}
