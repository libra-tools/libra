//! Integration smoke tests for the `archive` command output formats.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

use super::*;

fn create_archive_test_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create archive test repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    fs::create_dir_all(repo.path().join("src")).expect("failed to create src directory");
    fs::write(repo.path().join("README.md"), "# Test\n").expect("failed to write README");
    fs::write(repo.path().join("src/main.rs"), "fn main() {}\n").expect("failed to write main.rs");

    let output = run_libra_command(&["add", "README.md", "src/main.rs"], repo.path());
    assert_cli_success(&output, "failed to add archive fixture files");

    let output = run_libra_command(&["commit", "-m", "initial", "--no-verify"], repo.path());
    assert_cli_success(&output, "failed to commit archive fixture files");

    repo
}

fn read_bytes(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .expect("failed to open archive output")
        .read_to_end(&mut bytes)
        .expect("failed to read archive output");
    bytes
}

fn is_tar(data: &[u8]) -> bool {
    data.len() >= 263
        && (&data[257..263] == b"ustar\0".as_slice() || &data[257..263] == b"ustar ".as_slice())
}

fn is_gzip(data: &[u8]) -> bool {
    data.starts_with(&[0x1f, 0x8b])
}

fn is_bzip2(data: &[u8]) -> bool {
    data.starts_with(b"BZh")
}

fn is_zip(data: &[u8]) -> bool {
    data.starts_with(b"PK\x03\x04")
}

#[test]
fn archive_default_produces_tar() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive"], repo.path());

    assert_cli_success(&output, "archive default");
    assert!(is_tar(&output.stdout), "expected tar output on stdout");
}

#[test]
fn archive_lists_supported_formats_without_repository() {
    let temp = tempdir().expect("failed to create non-repository archive list test directory");

    let output = run_libra_command(&["archive", "--list"], temp.path());

    assert_cli_success(&output, "archive --list");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout, "tar\ntgz\ntar.gz\nzip\n",
        "built-in --list outside a repository must match Git's four built-in formats"
    );
    assert!(
        !temp.path().join(".libra").exists(),
        "archive --list outside a repository must not create .libra"
    );
}

#[test]
fn archive_pathspec_limits_tar_entries_to_matching_directory() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("src-only.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(&["archive", "-o", out_str, "HEAD", "src"], repo.path());

    assert_cli_success(&output, "archive HEAD src");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("src/main.rs"),
        "tar should contain matched path"
    );
    assert!(
        !text.contains("README.md"),
        "tar should omit unmatched root file"
    );
}

#[test]
fn archive_pathspec_limits_tar_entries_to_matching_file() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("readme-only.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(
        &["archive", "-o", out_str, "HEAD", "README.md"],
        repo.path(),
    );

    assert_cli_success(&output, "archive HEAD README.md");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("README.md"),
        "tar should contain matched file"
    );
    assert!(
        !text.contains("src/main.rs"),
        "tar should omit unmatched nested file"
    );
}

#[test]
fn archive_add_file_includes_untracked_working_tree_file() {
    let repo = create_archive_test_repo();
    let p = repo.path();
    // An untracked file in the working tree (never committed).
    std::fs::write(p.join("EXTRA.txt"), "added bytes\n").expect("write untracked file");

    // `--add-file` must precede the tree-ish (the `paths` positional is
    // trailing_var_arg), matching `git archive --add-file=<file> <tree>`.
    let out = p.join("with-extra.tar");
    let output = run_libra_command(
        &[
            "archive",
            "-o",
            out.to_str().unwrap(),
            "--add-file=EXTRA.txt",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&output, "archive --add-file");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("README.md"),
        "tracked tree files must still be archived"
    );
    assert!(
        text.contains("EXTRA.txt") && text.contains("added bytes"),
        "the added file's name and content must be in the archive"
    );

    // Under --prefix the added file sits at <prefix><basename>.
    let prefixed = p.join("prefixed.tar");
    let output = run_libra_command(
        &[
            "archive",
            "-o",
            prefixed.to_str().unwrap(),
            "--prefix=proj/",
            "--add-file=EXTRA.txt",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&output, "archive --add-file --prefix");
    let prefixed_text = String::from_utf8_lossy(&read_bytes(&prefixed)).to_string();
    assert!(
        prefixed_text.contains("proj/EXTRA.txt"),
        "added file must sit under the prefix at its basename"
    );

    // A missing --add-file path is a hard error, not a silent skip.
    let missing = run_libra_command(
        &[
            "archive",
            "-o",
            out.to_str().unwrap(),
            "--add-file=nope.txt",
            "HEAD",
        ],
        p,
    );
    assert!(
        !missing.status.success(),
        "a non-existent --add-file path must fail"
    );
}

#[test]
fn archive_supports_compressed_and_zip_formats() {
    let repo = create_archive_test_repo();

    let gzip = run_libra_command(&["archive", "--format=tar.gz"], repo.path());
    assert_cli_success(&gzip, "archive tar.gz");
    assert!(is_gzip(&gzip.stdout), "expected gzip output");

    let bzip2 = run_libra_command(&["archive", "--format=tar.bz2"], repo.path());
    assert_cli_success(&bzip2, "archive tar.bz2");
    assert!(is_bzip2(&bzip2.stdout), "expected bzip2 output");

    let zip = run_libra_command(&["archive", "--format=zip"], repo.path());
    assert_cli_success(&zip, "archive zip");
    assert!(is_zip(&zip.stdout), "expected zip output");
}

#[test]
fn archive_accepts_compression_format_aliases() {
    let repo = create_archive_test_repo();

    let gzip = run_libra_command(&["archive", "--format=tgz"], repo.path());
    assert_cli_success(&gzip, "archive tgz");
    assert!(is_gzip(&gzip.stdout), "tgz should produce gzip output");

    let bzip2 = run_libra_command(&["archive", "--format=tbz2"], repo.path());
    assert_cli_success(&bzip2, "archive tbz2");
    assert!(is_bzip2(&bzip2.stdout), "tbz2 should produce bzip2 output");

    let short_bzip2 = run_libra_command(&["archive", "--format=tbz"], repo.path());
    assert_cli_success(&short_bzip2, "archive tbz");
    assert!(
        is_bzip2(&short_bzip2.stdout),
        "tbz should produce bzip2 output"
    );
}

#[test]
fn archive_writes_output_file() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("out.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive -o");
    assert!(
        output.stdout.is_empty(),
        "file output should not write archive bytes to stdout"
    );
    assert!(
        is_tar(&read_bytes(&out)),
        "output file should contain tar data"
    );
}

#[test]
fn archive_applies_prefix_to_tar_paths() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("prefixed.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(
        &["archive", "-o", out_str, "--prefix", "myapp/"],
        repo.path(),
    );

    assert_cli_success(&output, "archive --prefix");
    let data = read_bytes(&out);
    let text = String::from_utf8_lossy(&data);
    assert!(
        text.contains("myapp/README.md"),
        "tar should contain prefixed README path"
    );
    assert!(
        text.contains("myapp/src/main.rs"),
        "tar should contain prefixed source path"
    );
}

#[test]
fn archive_empty_repo_reports_invalid_target() {
    let repo = tempdir().expect("failed to create empty archive test repository");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["archive"], repo.path());

    assert!(
        !output.status.success(),
        "archive should fail without commits"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report.message.contains("failed to resolve"),
        "unexpected empty repo message: {}",
        report.message
    );
}

#[test]
fn archive_rejects_invalid_treeish() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive", "nonexistent-branch"], repo.path());

    assert!(
        !output.status.success(),
        "archive should reject an unknown tree-ish"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn archive_rejects_invalid_format() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive", "--format=bogus"], repo.path());

    assert!(
        !output.status.success(),
        "archive should reject unknown formats"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("unknown archive format"),
        "unexpected format error message: {}",
        report.message
    );
}

#[test]
fn archive_rejects_empty_format() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive", "--format="], repo.path());

    assert!(
        !output.status.success(),
        "archive should reject an empty format"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("unknown archive format"),
        "unexpected empty format error message: {}",
        report.message
    );
}

#[test]
fn archive_rejects_archive_slip_prefix() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive", "--prefix", "../release"], repo.path());

    assert!(
        !output.status.success(),
        "archive should reject parent-directory prefixes"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("invalid archive prefix"),
        "unexpected prefix error message: {}",
        report.message
    );
}

#[test]
fn archive_rejects_output_in_missing_directory() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("missing").join("out.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert!(
        !output.status.success(),
        "archive should fail when output parent directory is missing"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
}

#[test]
fn archive_outside_repository_reports_repo_not_found() {
    let temp = tempdir().expect("failed to create non-repository archive test directory");

    let output = run_libra_command(&["archive"], temp.path());

    assert!(
        !output.status.success(),
        "archive should fail outside a repository"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001");
}

#[test]
fn archive_preserves_unicode_filenames() {
    let repo = tempdir().expect("failed to create unicode archive test repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("你好世界.txt"), "unicode content\n")
        .expect("failed to write unicode file");

    let output = run_libra_command(&["add", "你好世界.txt"], repo.path());
    assert_cli_success(&output, "failed to add unicode file");
    let output = run_libra_command(&["commit", "-m", "unicode", "--no-verify"], repo.path());
    assert_cli_success(&output, "failed to commit unicode file");

    let out = repo.path().join("unicode.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");
    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive unicode");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("你好世界.txt"),
        "tar should contain unicode filename"
    );
}

#[test]
fn archive_preserves_spaces_in_filenames() {
    let repo = tempdir().expect("failed to create spaced filename archive test repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::create_dir_all(repo.path().join("my docs")).expect("failed to create spaced directory");
    fs::write(
        repo.path().join("my docs").join("hello world.txt"),
        "hello\n",
    )
    .expect("failed to write spaced filename");

    let output = run_libra_command(&["add", "my docs/hello world.txt"], repo.path());
    assert_cli_success(&output, "failed to add spaced filename");
    let output = run_libra_command(&["commit", "-m", "spaces", "--no-verify"], repo.path());
    assert_cli_success(&output, "failed to commit spaced filename");

    let out = repo.path().join("spaces.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");
    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive spaces");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("my docs/hello world.txt"),
        "tar should contain filename with spaces"
    );
}

#[test]
fn archive_preserves_deeply_nested_paths() {
    let repo = tempdir().expect("failed to create deep archive test repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let deep = repo.path().join("a/b/c/d/e/f/g");
    fs::create_dir_all(&deep).expect("failed to create deep directory");
    fs::write(deep.join("deep.txt"), "bottom\n").expect("failed to write deep file");

    let output = run_libra_command(&["add", "a/"], repo.path());
    assert_cli_success(&output, "failed to add deep path");
    let output = run_libra_command(&["commit", "-m", "deep", "--no-verify"], repo.path());
    assert_cli_success(&output, "failed to commit deep path");

    let out = repo.path().join("deep.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");
    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive deep path");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("a/b/c/d/e/f/g/deep.txt"),
        "tar should contain full nested path"
    );
}

#[test]
fn archive_preserves_empty_files() {
    let repo = tempdir().expect("failed to create empty file archive test repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("empty.txt"), "").expect("failed to write empty file");

    let output = run_libra_command(&["add", "empty.txt"], repo.path());
    assert_cli_success(&output, "failed to add empty file");
    let output = run_libra_command(&["commit", "-m", "empty", "--no-verify"], repo.path());
    assert_cli_success(&output, "failed to commit empty file");

    let out = repo.path().join("empty.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");
    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive empty file");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(text.contains("empty.txt"), "tar should contain empty file");
}

#[test]
fn archive_short_format_flag_writes_zip() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive", "-f", "zip"], repo.path());

    assert_cli_success(&output, "archive -f zip");
    assert!(is_zip(&output.stdout), "expected zip output from -f zip");
}

#[test]
fn archive_zip_writes_output_file() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("out.zip");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(&["archive", "--format=zip", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive zip -o");
    assert!(
        output.stdout.is_empty(),
        "zip file output should not write archive bytes to stdout"
    );
    assert!(
        is_zip(&read_bytes(&out)),
        "output file should contain zip data"
    );
}

#[test]
fn archive_help_mentions_archive_options() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["archive", "--help"], repo.path());

    assert_cli_success(&output, "archive --help");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--format"), "help should mention --format");
    assert!(stdout.contains("--output"), "help should mention --output");
    assert!(stdout.contains("--prefix"), "help should mention --prefix");
}

#[test]
fn archive_preserves_subdirectory_paths() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("dirs.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(&["archive", "-o", out_str], repo.path());

    assert_cli_success(&output, "archive subdirectories");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(text.contains("README.md"), "tar should contain root file");
    assert!(
        text.contains("src/main.rs"),
        "tar should contain nested source file"
    );
}

#[test]
fn archive_prefix_accepts_trailing_slash() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("prefixed-slash.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(
        &["archive", "-o", out_str, "--prefix", "release/"],
        repo.path(),
    );

    assert_cli_success(&output, "archive prefix with trailing slash");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("release/README.md"),
        "tar should contain prefix with trailing slash"
    );
}

#[test]
fn archive_accepts_tags() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["tag", "v0.1.0"], repo.path());
    assert_cli_success(&output, "failed to create archive fixture tag");

    let output = run_libra_command(&["archive", "v0.1.0"], repo.path());

    assert_cli_success(&output, "archive tag");
    assert!(is_tar(&output.stdout), "expected tar output from tag");
}

#[test]
fn archive_accepts_short_commit_hashes() {
    let repo = create_archive_test_repo();

    let output = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&output, "failed to resolve HEAD");
    let full_hash = String::from_utf8_lossy(&output.stdout);
    let short_hash = full_hash
        .trim()
        .get(..8)
        .expect("archive fixture commit hash should be at least 8 chars");

    let output = run_libra_command(&["archive", short_hash], repo.path());

    assert_cli_success(&output, "archive short hash");
    assert!(
        is_tar(&output.stdout),
        "expected tar output from short hash"
    );
}

#[test]
fn archive_head_uses_latest_commit_tree() {
    let repo = create_archive_test_repo();
    fs::write(repo.path().join("NEW.txt"), "second commit\n")
        .expect("failed to write second commit fixture");

    let output = run_libra_command(&["add", "NEW.txt"], repo.path());
    assert_cli_success(&output, "failed to add second commit fixture");
    let output = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&output, "failed to create second commit");

    let out = repo.path().join("head.tar");
    let out_str = out.to_str().expect("archive output path should be UTF-8");
    let output = run_libra_command(&["archive", "-o", out_str, "HEAD"], repo.path());

    assert_cli_success(&output, "archive HEAD after second commit");
    let text = String::from_utf8_lossy(&read_bytes(&out)).to_string();
    assert!(
        text.contains("NEW.txt"),
        "archive should contain the latest committed file"
    );
}

#[test]
fn archive_tar_gz_file_output_is_not_truncated() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("out.tar.gz");
    let out_str = out.to_str().expect("archive output path should be UTF-8");

    let output = run_libra_command(&["archive", "-o", out_str, "--format=tar.gz"], repo.path());

    assert_cli_success(&output, "archive tar.gz file");
    let data = read_bytes(&out);
    assert!(is_gzip(&data), "archive output should be gzip");
    assert!(data.len() > 20, "archive output should not be truncated");
}

#[test]
fn test_archive_verbose_lists_paths_on_stderr() {
    let repo = create_archive_test_repo();
    let out = repo.path().join("verbose.tar");
    let out_str = out.to_str().unwrap();

    let output = run_libra_command(&["archive", "-v", "-o", out_str, "HEAD"], repo.path());
    assert_cli_success(&output, "archive -v");

    // `-v` reports each archived path to stderr (mirroring git archive -v); the
    // archive bytes go to the -o file, so stdout stays empty.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("README.md"),
        "verbose should list README.md on stderr: {stderr}"
    );
    assert!(
        stderr.contains("src/main.rs"),
        "verbose should list src/main.rs on stderr: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "with -o, the archive bytes must not leak to stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    // `--prefix` is applied to the reported paths too.
    let output = run_libra_command(
        &["archive", "-v", "-o", out_str, "--prefix", "app/", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&output, "archive -v --prefix");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("app/README.md"),
        "verbose should list the prefixed path on stderr: {stderr}"
    );
}

/// `--compression-level <0-9>` is threaded into the gzip/bzip2/zip encoders:
/// for highly compressible data, level 9 produces a smaller archive than level
/// 0, and an out-of-range level is rejected by the parser.
#[test]
fn archive_compression_level_affects_output() {
    let repo = create_archive_test_repo();
    let p = repo.path();
    // A large, highly compressible committed file so the level is observable.
    fs::write(p.join("big.txt"), "a".repeat(20_000)).unwrap();
    assert_cli_success(&run_libra_command(&["add", "big.txt"], p), "add big.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "big", "--no-verify"], p),
        "commit big.txt",
    );

    let out0 = p.join("l0.tar.gz");
    let out9 = p.join("l9.tar.gz");
    assert_cli_success(
        &run_libra_command(
            &[
                "archive",
                "--format=tar.gz",
                "--compression-level=0",
                "-o",
                out0.to_str().unwrap(),
                "HEAD",
            ],
            p,
        ),
        "archive level 0",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "archive",
                "--format=tar.gz",
                "--compression-level=9",
                "-o",
                out9.to_str().unwrap(),
                "HEAD",
            ],
            p,
        ),
        "archive level 9",
    );
    let s0 = read_bytes(&out0);
    let s9 = read_bytes(&out9);
    assert!(
        is_gzip(&s0) && is_gzip(&s9),
        "both levels produce gzip output"
    );
    assert!(
        s9.len() < s0.len(),
        "level 9 ({}) must be smaller than level 0 ({}) for compressible data",
        s9.len(),
        s0.len()
    );

    // An out-of-range level is rejected by the parser.
    assert!(
        !run_libra_command(
            &[
                "archive",
                "--format=tar.gz",
                "--compression-level=10",
                "HEAD"
            ],
            p
        )
        .status
        .success(),
        "--compression-level=10 must be rejected"
    );

    // zip also honors the level and stays a valid zip.
    let z = run_libra_command(&["archive", "--format=zip", "--compression-level=9"], p);
    assert_cli_success(&z, "zip with --compression-level");
    assert!(is_zip(&z.stdout), "zip output is valid");
}

/// Parse the modification time (octal) from the first tar header in `data`.
/// The ustar/gnu `mtime` field is 12 bytes at offset 136.
fn first_tar_entry_mtime(data: &[u8]) -> u64 {
    assert!(data.len() >= 148, "tar data too small for a header");
    let field = &data[136..148];
    let digits: String = field
        .iter()
        .take_while(|&&b| b != 0 && b != b' ')
        .map(|&b| b as char)
        .collect();
    u64::from_str_radix(digits.trim(), 8).expect("tar mtime is octal")
}

/// Decode `(year, month, day)` from the first zip local file header's MS-DOS
/// mod-date (little-endian u16 at offset 12: bits 0-4 day, 5-8 month, 9-15
/// year-since-1980).
fn first_zip_entry_date(data: &[u8]) -> (u16, u16, u16) {
    assert_eq!(
        &data[0..4],
        b"PK\x03\x04",
        "zip local file header signature"
    );
    let dos_date = u16::from_le_bytes([data[12], data[13]]);
    let day = dos_date & 0x1f;
    let month = (dos_date >> 5) & 0xf;
    let year = ((dos_date >> 9) & 0x7f) + 1980;
    (year, month, day)
}

/// Read the committer Unix timestamp of `HEAD` via `cat-file -p`.
fn head_committer_time(repo: &Path) -> u64 {
    let out = run_libra_command(&["cat-file", "-p", "HEAD"], repo);
    assert_cli_success(&out, "cat-file -p HEAD");
    let text = String::from_utf8_lossy(&out.stdout);
    let committer = text
        .lines()
        .find(|l| l.starts_with("committer "))
        .expect("commit has a committer line");
    // "committer Name <email> <unixts> <tz>"
    let fields: Vec<&str> = committer.split_whitespace().collect();
    fields[fields.len() - 2]
        .parse()
        .expect("committer timestamp is numeric")
}

#[test]
fn archive_default_mtime_uses_commit_committer_time() {
    // Previously the mtime was hard-coded to epoch 0; it must now be exactly the
    // archived commit's committer time, matching Git.
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "archive HEAD");
    assert!(is_tar(&out.stdout), "tar output");
    assert_eq!(
        first_tar_entry_mtime(&out.stdout),
        head_committer_time(repo.path()),
        "default mtime equals the commit's committer time (not epoch 0)"
    );
}

#[test]
fn archive_zip_mtime_flag_sets_entry_date() {
    // `--mtime` also drives the zip entry's MS-DOS mod-date.
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=zip",
            "--mtime=2020-01-02 03:04:05 +0000",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "zip --mtime");
    assert!(is_zip(&out.stdout), "zip output");
    assert_eq!(
        first_zip_entry_date(&out.stdout),
        (2020, 1, 2),
        "--mtime sets the zip entry's mod-date"
    );
}

#[test]
fn archive_mtime_flag_overrides_entry_time() {
    // `--mtime` sets every entry's modification time. 2020-01-02 03:04:05 UTC.
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2020-01-02 03:04:05 +0000",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "archive --mtime");
    assert_eq!(
        first_tar_entry_mtime(&out.stdout),
        1_577_934_245,
        "--mtime sets the tar entry time"
    );
}

#[test]
fn archive_mtime_rejects_invalid_value() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--format=tar", "--mtime=not-a-date", "HEAD"],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "an unparseable --mtime is a usage error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_archive_literal_pathspecs_global() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("x.txt"), "x\n").unwrap();
    fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    let tar = p.join("out.tar");
    let out = run_libra_command(
        &[
            "--literal-pathspecs",
            "archive",
            "--format=tar",
            "-o",
            tar.to_str().unwrap(),
            "HEAD",
            literal_name,
        ],
        p,
    );
    assert_cli_success(&out, "archive literal");
    let entries = parse_tar_entries(fs::File::open(tar).expect("open literal archive"));
    let payload = match entries.as_slice() {
        [header, file] if header.path == std::path::Path::new("pax_global_header") => file,
        [file] => file,
        _ => panic!("expected one archived file, got {entries:?}"),
    };
    assert_eq!(payload.path, PathBuf::from(literal_name));
    assert_eq!(payload.content, b"star\n");
}

/// MX-10 (issues/481, ADR-MX-10): an omitted `--format` is inferred from the
/// `-o` extension, like Git. `out.zip` must be a ZIP; `--format` still wins.
#[test]
fn archive_infers_format_from_output_extension() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();

    let zip = run_libra_command(&["archive", "-o", "out.zip", "HEAD"], root);
    assert!(
        zip.status.success(),
        "archive -o out.zip: {}",
        String::from_utf8_lossy(&zip.stderr)
    );
    let bytes = fs::read(root.join("out.zip")).expect("read out.zip");
    assert_eq!(
        bytes.get(..2),
        Some(&[0x50, 0x4b][..]),
        "out.zip must start with the ZIP magic (PK)"
    );

    let tgz = run_libra_command(&["archive", "-o", "out.tar.gz", "HEAD"], root);
    assert!(tgz.status.success(), "archive -o out.tar.gz");
    let bytes = fs::read(root.join("out.tar.gz")).expect("read out.tar.gz");
    assert_eq!(
        bytes.get(..2),
        Some(&[0x1f, 0x8b][..]),
        "out.tar.gz must be gzip-compressed"
    );

    // An explicit --format still wins over the extension.
    let explicit = run_libra_command(
        &["archive", "--format=tar", "-o", "explicit.zip", "HEAD"],
        root,
    );
    assert!(explicit.status.success(), "--format=tar with a .zip name");
    let bytes = fs::read(root.join("explicit.zip")).expect("read explicit.zip");
    assert_ne!(
        bytes.get(..2),
        Some(&[0x50, 0x4b][..]),
        "the explicit --format=tar must produce a TAR, not a ZIP"
    );
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug)]
struct LogicalTarEntry {
    path: PathBuf,
    link_target: Option<PathBuf>,
    size: u64,
    content: Vec<u8>,
}

fn parse_tar_entries<R: Read>(reader: R) -> Vec<LogicalTarEntry> {
    let mut archive = tar::Archive::new(reader);
    archive
        .entries()
        .expect("failed to read logical tar entries")
        .map(|entry| {
            let mut entry = entry.expect("failed to parse logical tar entry");
            let path = entry
                .path()
                .expect("failed to parse logical tar entry path")
                .into_owned();
            let link_target = entry
                .link_name()
                .expect("failed to parse logical tar link target")
                .map(|target| target.into_owned());
            let size = entry.size();
            let mut content = Vec::new();
            entry
                .read_to_end(&mut content)
                .expect("failed to read logical tar entry content");
            LogicalTarEntry {
                path,
                link_target,
                size,
                content,
            }
        })
        .collect()
}

fn decode_tar_entries(format: &str, data: &[u8]) -> Vec<LogicalTarEntry> {
    match format {
        "tar" => parse_tar_entries(data),
        "tar.gz" => parse_tar_entries(flate2::read::GzDecoder::new(data)),
        "tar.bz2" => parse_tar_entries(bzip2::read::BzDecoder::new(data)),
        other => panic!("unsupported tar test format: {other}"),
    }
}

fn logical_tar_entry<'a>(entries: &'a [LogicalTarEntry], path: &Path) -> &'a LogicalTarEntry {
    entries
        .iter()
        .find(|entry| entry.path == path)
        .unwrap_or_else(|| panic!("missing logical tar entry {}", path.display()))
}

fn system_tar_list(archive: &Path) -> Vec<String> {
    let output = Command::new("tar")
        .arg("-tf")
        .arg(archive)
        .output()
        .expect("system tar is required for archive interoperability tests");
    assert!(
        output.status.success(),
        "system tar -tf failed for {}: {}",
        archive.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("system tar listed non-UTF-8 fixture paths")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn commit_archive_fixture(repo: &Path, paths: &[&str]) {
    for path in paths {
        assert_cli_success(
            &run_libra_command(&["add", path], repo),
            &format!("failed to add archive fixture {path}"),
        );
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "archive fixture", "--no-verify"], repo),
        "failed to commit archive fixture",
    );
}

fn issue1059_long_path() -> String {
    "aaaaaaaaaa/bbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccccccc/dddddddddddddddddddddddddddddddddddddddddddd/file.txt".to_owned()
}

fn issue1059_long_prefix() -> String {
    format!("{}/{}", "p".repeat(55), "q".repeat(55))
}

#[test]
fn archive_issue1059_long_tar_path_roundtrip() {
    let repo = tempdir().expect("failed to create long-path archive repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    let issue_path = issue1059_long_path();
    assert_eq!(issue_path.len(), 116);
    #[cfg(unix)]
    let nested_path = format!(
        "{}/{}",
        (0..6)
            .map(|index| format!("{index:02}-{}", "nested".repeat(8)))
            .collect::<Vec<_>>()
            .join("/"),
        "file.txt"
    );
    #[cfg(unix)]
    {
        assert!(nested_path.len() > 255);
        assert!(nested_path.len() < 4096);
    }

    let issue_content = b"issue 1059 long path\n";
    let fixtures = vec![(issue_path.clone(), issue_content.as_slice())];
    #[cfg(unix)]
    let fixtures = {
        let mut fixtures = fixtures;
        fixtures.push((
            nested_path.clone(),
            b"beyond the ustar prefix range\n".as_slice(),
        ));
        fixtures
    };
    for (path, content) in &fixtures {
        let disk_path = repo.path().join(path);
        fs::create_dir_all(disk_path.parent().expect("long fixture has a parent"))
            .expect("failed to create long fixture directory");
        fs::write(disk_path, content).expect("failed to write long fixture");
    }
    let fixture_paths: Vec<&str> = fixtures.iter().map(|(path, _)| path.as_str()).collect();
    commit_archive_fixture(repo.path(), &fixture_paths);

    let archive = repo.path().join("long-paths.tar");
    let output = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "-o",
            archive
                .to_str()
                .expect("archive output path should be UTF-8"),
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "archive long paths");

    let entries = parse_tar_entries(read_bytes(&archive).as_slice());
    for (path, content) in &fixtures {
        let entry = logical_tar_entry(&entries, Path::new(path));
        assert_eq!(entry.content, *content, "wrong content for {path}");
    }

    let listed = system_tar_list(&archive);
    for (path, _) in &fixtures {
        assert!(
            listed.iter().any(|listed_path| listed_path == path),
            "system tar did not list complete path {path}: {listed:?}"
        );
    }
}

#[test]
fn archive_issue1059_long_prefix_roundtrip() {
    let repo = tempdir().expect("failed to create long-prefix archive repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let path = "short.txt";
    let content = b"long prefix content\n";
    fs::write(repo.path().join(path), content).expect("failed to write prefix fixture");
    commit_archive_fixture(repo.path(), &[path]);

    let prefix = issue1059_long_prefix();
    assert_eq!(prefix.len(), 111);
    let archive = repo.path().join("long-prefix.tar");
    let output = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix",
            &prefix,
            "-o",
            archive
                .to_str()
                .expect("archive output path should be UTF-8"),
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "archive with long prefix");

    let expected_path = Path::new(&prefix).join(path);
    let entries = parse_tar_entries(read_bytes(&archive).as_slice());
    assert_eq!(logical_tar_entry(&entries, &expected_path).content, content);
    let listed = system_tar_list(&archive);
    assert!(
        listed
            .iter()
            .any(|listed_path| Path::new(listed_path) == expected_path),
        "system tar did not preserve long prefix: {listed:?}"
    );
}

#[cfg(unix)]
#[test]
fn archive_issue1059_long_symlink_roundtrip() {
    let repo = tempdir().expect("failed to create long-symlink archive repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    let long_target = format!("{}//./{}/target.txt", "t".repeat(53), "u".repeat(55));
    assert_eq!(long_target.len(), 123);
    std::os::unix::fs::symlink(&long_target, repo.path().join("short-link"))
        .expect("failed to create long-target symlink");
    std::os::unix::fs::symlink("dir//./target", repo.path().join("separator-link"))
        .expect("failed to create separator-heavy symlink");

    let long_link_path = format!("{}/{}/link", "a".repeat(50), "b".repeat(55));
    assert!(long_link_path.len() > 100);
    let long_link_disk_path = repo.path().join(&long_link_path);
    fs::create_dir_all(
        long_link_disk_path
            .parent()
            .expect("long link fixture has a parent"),
    )
    .expect("failed to create long-link directory");
    std::os::unix::fs::symlink("destination.txt", &long_link_disk_path)
        .expect("failed to create long-path symlink");
    let combined_link_path = format!("{long_link_path}-combined");
    std::os::unix::fs::symlink(&long_target, repo.path().join(&combined_link_path))
        .expect("failed to create long-path-and-target symlink");
    commit_archive_fixture(
        repo.path(),
        &[
            "short-link",
            "separator-link",
            &long_link_path,
            &combined_link_path,
        ],
    );

    let archive = repo.path().join("long-symlinks.tar");
    let output = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "-o",
            archive
                .to_str()
                .expect("archive output path should be UTF-8"),
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "archive long symlinks");

    let entries = parse_tar_entries(read_bytes(&archive).as_slice());
    let short_link = logical_tar_entry(&entries, Path::new("short-link"));
    assert_eq!(
        short_link.link_target.as_deref(),
        Some(Path::new(&long_target))
    );
    assert_eq!(short_link.size, 0);
    assert!(short_link.content.is_empty());
    let separator_link = logical_tar_entry(&entries, Path::new("separator-link"));
    assert_eq!(
        separator_link.link_target.as_deref(),
        Some(Path::new("dir//./target"))
    );
    assert_eq!(separator_link.size, 0);
    let long_link = logical_tar_entry(&entries, Path::new(&long_link_path));
    assert_eq!(
        long_link.link_target.as_deref(),
        Some(Path::new("destination.txt"))
    );
    assert_eq!(long_link.size, 0);
    let combined_link = logical_tar_entry(&entries, Path::new(&combined_link_path));
    assert_eq!(
        combined_link.link_target.as_deref(),
        Some(Path::new(&long_target))
    );
    assert_eq!(combined_link.size, 0);

    let extract = repo.path().join("extracted");
    fs::create_dir(&extract).expect("failed to create extraction directory");
    let output = Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&extract)
        .output()
        .expect("system tar is required for symlink interoperability tests");
    assert!(
        output.status.success(),
        "system tar -xf failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_link(extract.join("short-link")).expect("read extracted long target"),
        PathBuf::from(&long_target)
    );
    assert_eq!(
        fs::read_link(extract.join("separator-link")).expect("read separator-heavy target"),
        PathBuf::from("dir//./target")
    );
    assert_eq!(
        fs::read_link(extract.join(&long_link_path)).expect("read extracted long link path"),
        PathBuf::from("destination.txt")
    );
    assert_eq!(
        fs::read_link(extract.join(&combined_link_path)).expect("read combined long link"),
        PathBuf::from(&long_target)
    );
}

#[test]
fn archive_issue1059_compressed_long_paths() {
    let repo = tempdir().expect("failed to create compressed long-path archive repository");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    let path = issue1059_long_path();
    let content = b"compressed long path and prefix\n";
    let disk_path = repo.path().join(&path);
    fs::create_dir_all(disk_path.parent().expect("long fixture has a parent"))
        .expect("failed to create compressed fixture directory");
    fs::write(disk_path, content).expect("failed to write compressed fixture");
    #[cfg(unix)]
    let long_target = format!("{}//./{}/target.txt", "t".repeat(53), "u".repeat(55));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&long_target, repo.path().join("long-link"))
        .expect("failed to create compressed long-target symlink");
    #[cfg(unix)]
    let fixture_paths = vec![path.as_str(), "long-link"];
    #[cfg(not(unix))]
    let fixture_paths = vec![path.as_str()];
    commit_archive_fixture(repo.path(), &fixture_paths);

    let prefix = issue1059_long_prefix();
    let expected_path = Path::new(&prefix).join(&path);
    #[cfg(unix)]
    let expected_link_path = Path::new(&prefix).join("long-link");
    for (format, extension) in [("tar", "tar"), ("tar.gz", "tar.gz"), ("tar.bz2", "tar.bz2")] {
        let archive = repo.path().join(format!("long-path.{extension}"));
        let output = run_libra_command(
            &[
                "archive",
                "--format",
                format,
                "--prefix",
                &prefix,
                "-o",
                archive
                    .to_str()
                    .expect("archive output path should be UTF-8"),
                "HEAD",
            ],
            repo.path(),
        );
        assert_cli_success(&output, &format!("archive long path as {format}"));
        let entries = decode_tar_entries(format, &read_bytes(&archive));
        assert_eq!(
            logical_tar_entry(&entries, &expected_path).content,
            content,
            "wrong {format} content"
        );
        #[cfg(unix)]
        {
            let link = logical_tar_entry(&entries, &expected_link_path);
            assert_eq!(
                link.link_target.as_deref(),
                Some(Path::new(&long_target)),
                "wrong {format} symlink target"
            );
            assert_eq!(link.size, 0);
        }
        let listed = system_tar_list(&archive);
        assert!(
            listed
                .iter()
                .any(|listed_path| Path::new(listed_path) == expected_path),
            "system tar could not list {format} long path: {listed:?}"
        );
    }
}

#[test]
fn archive_directory_virtual_file_list_and_unsupported() {
    let repo = create_archive_test_repo();
    let p = repo.path();

    let list = run_libra_command(&["archive", "--list"], p);
    assert_cli_success(&list, "archive list");
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );

    let output = run_libra_command(
        &[
            "archive",
            "--add-virtual-file=VIRTUAL.txt:hello virtual",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&output, "archive --add-virtual-file");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("VIRTUAL.txt") && text.contains("hello virtual"));

    // The tar stream carries an explicit directory entry for `src/`.
    assert!(is_tar(&output.stdout));
    let mut directory = false;
    for block in output.stdout.as_chunks::<512>().0 {
        if block.iter().all(|byte| *byte == 0) {
            break;
        }
        let name_end = block.iter().position(|byte| *byte == 0).unwrap_or(100);
        let name = &block[..name_end];
        let entry_type = block[156];
        if (name == b"src/" || name == b"src") && entry_type == b'5' {
            directory = true;
        }
    }
    assert!(
        directory,
        "tar must contain an explicit src/ directory entry"
    );

    let unsafe_path =
        run_libra_command(&["archive", "--add-virtual-file=../escape:bad", "HEAD"], p);
    assert!(!unsafe_path.status.success(), "path traversal must fail");

    let remote = run_libra_command(
        &["archive", "--remote=https://example.com/repo.git", "HEAD"],
        p,
    );
    assert_eq!(remote.status.code(), Some(128));
    let (_, report) = parse_cli_error_stderr(&remote.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    let exec = run_libra_command(&["archive", "--exec=git-upload-archive", "HEAD"], p);
    assert_eq!(exec.status.code(), Some(128));
}

#[test]
fn archive_worktree_attributes_uses_uncommitted_attribute_file() {
    let repo = create_archive_test_repo();
    let p = repo.path();
    fs::write(p.join(".gitattributes"), "secret.txt export-ignore\n").unwrap();
    fs::write(p.join("secret.txt"), "secret\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "secret.txt"], p),
        "add attrs",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "attrs", "--no-verify"], p),
        "commit attrs",
    );
    fn tar_names(data: &[u8]) -> Vec<String> {
        let mut names = Vec::new();
        for block in data.as_chunks::<512>().0 {
            if block.iter().all(|byte| *byte == 0) {
                break;
            }
            let end = block.iter().position(|byte| *byte == 0).unwrap_or(100);
            names.push(String::from_utf8_lossy(&block[..end]).into_owned());
        }
        names
    }
    let without = run_libra_command(&["archive", "HEAD"], p);
    assert_cli_success(&without, "archive committed attrs");
    assert!(
        !tar_names(&without.stdout)
            .iter()
            .any(|name| name == "secret.txt"),
        "committed export-ignore excludes secret.txt"
    );
    fs::write(p.join(".gitattributes"), "").unwrap();
    let with = run_libra_command(&["archive", "--worktree-attributes", "HEAD"], p);
    assert_cli_success(&with, "archive --worktree-attributes");
    assert!(
        tar_names(&with.stdout)
            .iter()
            .any(|name| name == "secret.txt"),
        "worktree attributes must override the archived attribute file"
    );
}

// ============================================================================
// Issue #545: Comprehensive Archive Test Suite (AR-01 .. AR-21, 13/13 cards)
// ============================================================================

#[derive(Debug)]
struct RawTarHeader {
    name: Vec<u8>,
    typeflag: u8,
    payload: Vec<u8>,
}

fn parse_octal_field(field: &[u8]) -> u64 {
    let text: String = field
        .iter()
        .take_while(|&&b| b != 0 && b != b' ')
        .map(|&b| b as char)
        .collect();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        0
    } else {
        u64::from_str_radix(trimmed, 8).expect("valid tar octal field")
    }
}

fn parse_raw_tar_headers(data: &[u8]) -> Vec<RawTarHeader> {
    assert_eq!(
        data.len() % 512,
        0,
        "tar stream length {} must be a multiple of 512",
        data.len()
    );
    let mut headers = Vec::new();
    let mut offset = 0;
    while offset + 512 <= data.len() {
        let block = &data[offset..offset + 512];
        if block.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = block[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = block[..name_end].to_vec();
        let size = parse_octal_field(&block[124..136]);
        let typeflag = block[156];
        let data_start = offset + 512;
        let data_end = data_start + size as usize;
        assert!(
            data_end <= data.len(),
            "tar payload truncated at offset {offset} (size={size})"
        );
        let payload = data[data_start..data_end].to_vec();
        headers.push(RawTarHeader {
            name,
            typeflag,
            payload,
        });
        let padded_size = (size as usize).div_ceil(512) * 512;
        offset = data_start + padded_size;
    }
    headers
}

#[derive(Debug)]
struct DetailedTarEntry {
    path_bytes: Vec<u8>,
    entry_type: tar::EntryType,
    mode: u32,
    mtime: u64,
    content: Vec<u8>,
}

fn parse_tar_entries_detailed(data: &[u8]) -> Vec<DetailedTarEntry> {
    let mut archive = tar::Archive::new(data);
    archive
        .entries()
        .expect("read tar entries")
        .filter_map(|entry| {
            let mut entry = entry.expect("parse tar entry");
            let entry_type = entry.header().entry_type();
            if entry_type == tar::EntryType::XGlobalHeader {
                return None;
            }
            let path_bytes = entry.path_bytes().into_owned();
            let mode = entry.header().mode().expect("read tar mode");
            let mtime = entry.header().mtime().expect("read tar mtime");
            let mut content = Vec::new();
            entry
                .read_to_end(&mut content)
                .expect("read tar entry bytes");
            Some(DetailedTarEntry {
                path_bytes,
                entry_type,
                mode,
                mtime,
                content,
            })
        })
        .collect()
}

fn decompress_gz(data: &[u8]) -> Vec<u8> {
    let mut decoder = flate2::read::GzDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("decompress gzip");
    out
}

fn decompress_bz2(data: &[u8]) -> Vec<u8> {
    let mut decoder = bzip2::read::BzDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("decompress bzip2");
    out
}

#[derive(Debug)]
struct DetailedZipEntry {
    name: String,
    is_dir: bool,
    compression: zip::CompressionMethod,
    unix_mode: Option<u32>,
    last_modified: zip::DateTime,
}

fn inspect_zip_entries(data: &[u8]) -> Vec<DetailedZipEntry> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data)).expect("valid ZIP archive");
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).expect("read ZIP entry");
        let name = file.name().expect("valid ZIP entry name").into_owned();
        let is_dir = file.is_dir();
        let compression = file.compression();
        let unix_mode = file.unix_mode();
        let last_modified = file.last_modified();
        let mut content = Vec::new();
        file.read_to_end(&mut content).expect("read ZIP entry data");
        entries.push(DetailedZipEntry {
            name,
            is_dir,
            compression,
            unix_mode,
            last_modified: last_modified.expect("ZIP entry last_modified"),
        });
    }
    entries
}

fn parse_zip_entries(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data)).expect("valid ZIP archive");
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).expect("read ZIP entry");
        let name = file.name().expect("valid ZIP entry name").into_owned();
        let mut content = Vec::new();
        file.read_to_end(&mut content).expect("read ZIP entry data");
        entries.push((name, content));
    }
    entries
}

fn rev_parse(repo: &Path, spec: &str) -> String {
    let out = run_libra_command(&["rev-parse", spec], repo);
    assert_cli_success(&out, &format!("rev-parse {spec}"));
    String::from_utf8(out.stdout)
        .expect("utf8 rev-parse output")
        .trim()
        .to_string()
}

fn create_empty_commit_repo() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("create empty-commit repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let out = run_libra_command(
        &["commit", "--allow-empty", "-m", "empty", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&out, "commit --allow-empty");
    let commit_oid = rev_parse(repo.path(), "HEAD");
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");
    (repo, commit_oid, tree_oid)
}

fn create_empty_subtree_repo(
    include_root_file: bool,
) -> (tempfile::TempDir, String, String, String) {
    let repo = tempdir().expect("create empty-subtree repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    let empty_tree_out = run_libra_command_with_stdin(
        &["hash-object", "-t", "tree", "-w", "--stdin"],
        repo.path(),
        "",
    );
    assert_cli_success(&empty_tree_out, "hash-object empty tree");
    let empty_tree_oid = String::from_utf8(empty_tree_out.stdout)
        .expect("utf8 tree oid")
        .trim()
        .to_string();
    let empty_tree_raw = hex::decode(&empty_tree_oid).expect("hex decode empty tree oid");

    let mut raw_tree = Vec::new();
    if include_root_file {
        let blob_out = run_libra_command_with_stdin(
            &["hash-object", "-t", "blob", "-w", "--stdin"],
            repo.path(),
            "root file\n",
        );
        assert_cli_success(&blob_out, "hash-object root blob");
        let blob_oid = String::from_utf8(blob_out.stdout)
            .expect("utf8 blob oid")
            .trim()
            .to_string();
        let blob_raw = hex::decode(&blob_oid).expect("hex decode blob oid");
        raw_tree.extend_from_slice(b"100644 keep.txt\0");
        raw_tree.extend_from_slice(&blob_raw);
    }
    raw_tree.extend_from_slice(b"40000 sub\0");
    raw_tree.extend_from_slice(&empty_tree_raw);

    let tmp_tree_path = repo.path().join(".raw_tree_fixture");
    fs::write(&tmp_tree_path, &raw_tree).expect("write raw tree file");
    let parent_tree_out = run_libra_command(
        &[
            "hash-object",
            "-t",
            "tree",
            "-w",
            tmp_tree_path.to_str().expect("utf8 tmp tree path"),
        ],
        repo.path(),
    );
    fs::remove_file(&tmp_tree_path).expect("remove temp raw tree file");
    assert_cli_success(&parent_tree_out, "hash-object parent tree with empty sub");
    let parent_tree_oid = String::from_utf8(parent_tree_out.stdout)
        .expect("utf8 parent tree oid")
        .trim()
        .to_string();

    let commit_out = run_libra_command(
        &["commit-tree", &parent_tree_oid, "-m", "with empty sub"],
        repo.path(),
    );
    assert_cli_success(&commit_out, "commit-tree with empty sub");
    let commit_oid = String::from_utf8(commit_out.stdout)
        .expect("utf8 commit oid")
        .trim()
        .to_string();

    let upd = run_libra_command(&["update-ref", "refs/heads/main", &commit_oid], repo.path());
    assert_cli_success(&upd, "update-ref refs/heads/main");

    (repo, commit_oid, parent_tree_oid, empty_tree_oid)
}

fn create_annotated_tag_to_tree(repo: &Path, tag_name: &str, tree_oid: &str) {
    let payload = format!(
        "object {tree_oid}\ntype tree\ntag {tag_name}\ntagger Test User <test@example.com> 1700000000 +0000\n\nannotated tag to tree\n"
    );
    let tag_out = run_libra_command_with_stdin(
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        repo,
        &payload,
    );
    assert_cli_success(&tag_out, "hash-object tag to tree");
    let tag_oid = String::from_utf8(tag_out.stdout)
        .expect("utf8 tag oid")
        .trim()
        .to_string();
    let ref_name = format!("refs/tags/{tag_name}");
    let upd = run_libra_command(&["update-ref", &ref_name, &tag_oid], repo);
    assert_cli_success(&upd, "update-ref tag to tree");
}

#[cfg(unix)]
fn run_libra_os_command(
    args: &[std::ffi::OsString],
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system-config.db");
    fs::create_dir_all(&config_home).expect("create isolated config directory");

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(LIBRA_TEST_ENV, "1");
    for (k, v) in extra_env {
        command.env(k, v);
    }
    // Private HOME must be restored after any dynamic `extra_env` key.
    command.env("HOME", &home).env("USERPROFILE", &home);
    command
        .output()
        .expect("execute libra binary with OsString args")
}

// ── AR-01: tree-ish resolution, default timestamps, and errors ───────────────

#[test]
fn ar01_tree_object_id() {
    let repo = create_archive_test_repo();
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");
    let out = run_libra_command(&["archive", "--format=tar", &tree_oid], repo.path());
    assert_cli_success(&out, "archive bare tree OID");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"README.md" && e.content == b"# Test\n"),
        "bare tree archive must contain README.md"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"src/main.rs" && e.content == b"fn main() {}\n"),
        "bare tree archive must contain src/main.rs"
    );
}

#[test]
fn ar01_rev_path() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD:src"], repo.path());
    assert_cli_success(&out, "archive HEAD:src");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let paths: Vec<Vec<u8>> = entries.iter().map(|e| e.path_bytes.clone()).collect();
    assert_eq!(paths, vec![b"main.rs".to_vec()]);
    assert_eq!(entries[0].content, b"fn main() {}\n");
}

#[test]
fn ar01_annotated_tag_to_commit() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "v1.0", "-m", "annotated release"],
            repo.path(),
        ),
        "create annotated tag",
    );
    let out = run_libra_command(&["archive", "--format=tar", "v1.0"], repo.path());
    assert_cli_success(&out, "archive annotated tag to commit");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(entries.iter().any(|e| e.path_bytes == b"README.md"));
    assert!(entries.iter().any(|e| e.path_bytes == b"src/main.rs"));
}

#[test]
fn ar01_branch_name() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["branch", "release-branch"], repo.path()),
        "create branch",
    );
    let out = run_libra_command(&["archive", "--format=tar", "release-branch"], repo.path());
    assert_cli_success(&out, "archive branch name");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(entries.iter().any(|e| e.path_bytes == b"README.md"));
    assert!(entries.iter().any(|e| e.path_bytes == b"src/main.rs"));
}

#[test]
fn ar01_blob_rejected() {
    let repo = create_archive_test_repo();
    let blob_oid = rev_parse(repo.path(), "HEAD:README.md");
    for target in [blob_oid.as_str(), "HEAD:README.md"] {
        let out = run_libra_command(&["archive", "--format=tar", target], repo.path());
        assert!(!out.status.success(), "blob target '{target}' must fail");
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003");
    }
}

#[test]
fn ar01_unknown_object() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ],
        repo.path(),
    );
    assert!(!out.status.success(), "unknown object must fail");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn ar01_missing_subtree() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--format=tar", "HEAD:no_such_dir"],
        repo.path(),
    );
    assert!(!out.status.success(), "missing subtree must fail");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn ar01_failure_leaves_no_output() {
    let repo = create_archive_test_repo();
    let out_file = repo.path().join("should-not-exist.tar");
    let out = run_libra_command(
        &[
            "archive",
            "-o",
            out_file.to_str().unwrap(),
            "HEAD:missing_subtree",
        ],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "resolution failure must exit non-zero"
    );
    assert!(
        !out_file.exists(),
        "resolution failure must not leave output file behind"
    );
}

#[test]
fn ar11_commit_mtime() {
    let repo = create_archive_test_repo();
    let expected = head_committer_time(repo.path());
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "archive HEAD");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(!entries.is_empty());
    for entry in &entries {
        assert_eq!(
            entry.mtime, expected,
            "commit tar mtime must match committer time"
        );
    }
}

#[test]
fn ar11_tag_to_commit_mtime() {
    let repo = create_archive_test_repo();
    let expected = head_committer_time(repo.path());
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v-mtime", "-m", "annotated"], repo.path()),
        "create annotated tag",
    );
    let out = run_libra_command(&["archive", "--format=tar", "v-mtime"], repo.path());
    assert_cli_success(&out, "archive annotated tag");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(!entries.is_empty());
    for entry in &entries {
        assert_eq!(
            entry.mtime, expected,
            "tag->commit tar mtime must match peeled commit committer time"
        );
    }
}

#[test]
fn ar11_tree_default_now() {
    let repo = create_archive_test_repo();
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");
    let before = chrono::Utc::now().timestamp() as u64;
    let out = run_libra_command(&["archive", "--format=tar", &tree_oid], repo.path());
    let after = chrono::Utc::now().timestamp() as u64;
    assert_cli_success(&out, "archive bare tree");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(!entries.is_empty());
    for entry in &entries {
        assert!(
            entry.mtime >= before && entry.mtime <= after,
            "tree entry mtime {} must lie in [{before}, {after}]",
            entry.mtime
        );
    }
}

#[test]
fn ar11_tag_to_tree_default_now() {
    let repo = create_archive_test_repo();
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");
    create_annotated_tag_to_tree(repo.path(), "tree-tag", &tree_oid);
    let before = chrono::Utc::now().timestamp() as u64;
    let out = run_libra_command(&["archive", "--format=tar", "tree-tag"], repo.path());
    let after = chrono::Utc::now().timestamp() as u64;
    assert_cli_success(&out, "archive tag to tree");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(!entries.is_empty());
    for entry in &entries {
        assert!(
            entry.mtime >= before && entry.mtime <= after,
            "tag->tree entry mtime {} must lie in [{before}, {after}]",
            entry.mtime
        );
    }
}

#[test]
fn ar11_explicit_mtime_precedence() {
    let repo = create_archive_test_repo();
    let explicit = 1_577_934_245u64; // 2020-01-02 03:04:05 +0000
    assert_ne!(head_committer_time(repo.path()), explicit);
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2020-01-02 03:04:05 +0000",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "archive explicit mtime");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(!entries.is_empty());
    for entry in &entries {
        assert_eq!(entry.mtime, explicit);
    }
}

#[test]
fn ar06_pre_1980_zip_epoch() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=zip",
            "--mtime=1975-06-15 12:00:00 +0000",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "archive pre-1980 zip");
    let entries = inspect_zip_entries(&out.stdout);
    assert!(!entries.is_empty());
    for entry in &entries {
        assert_eq!(
            (
                entry.last_modified.year(),
                entry.last_modified.month(),
                entry.last_modified.day()
            ),
            (1980, 1, 1),
            "pre-1980 ZIP mtime must clamp to 1980-01-01"
        );
    }
}

// ── AR-02: Empty resolved archives, writers, and failure boundaries ──────────

#[test]
fn ar02_empty_commit_tar_pax_only() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "empty commit tar");
    let raw = parse_raw_tar_headers(&out.stdout);
    assert_eq!(raw.len(), 1, "expected only pax_global_header, got {raw:?}");
    assert_eq!(raw[0].name, b"pax_global_header");
    assert_eq!(raw[0].typeflag, b'g');
}

#[test]
fn ar02_empty_commit_tar_pax_commit_id() {
    let (repo, commit_oid, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "empty commit tar");
    let raw = parse_raw_tar_headers(&out.stdout);
    assert_eq!(raw.len(), 1);
    let payload = String::from_utf8(raw[0].payload.clone()).expect("utf8 pax payload");
    let expected_kv = format!("comment={commit_oid}\n");
    assert!(
        payload.ends_with(&expected_kv),
        "pax_global_header payload '{payload:?}' must contain '{expected_kv:?}'"
    );
    let declared_len: usize = payload
        .split_whitespace()
        .next()
        .expect("pax record length")
        .parse()
        .expect("numeric pax length");
    assert_eq!(declared_len, payload.len());
}

#[test]
fn ar02_empty_commit_tar_size() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "empty commit tar");
    assert_eq!(out.stdout.len(), 10_240);
}

#[test]
fn ar02_empty_commit_tar_extracts_empty() {
    let (repo, _, _) = create_empty_commit_repo();
    let archive_path = repo.path().join("empty.tar");
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "-o",
            archive_path.to_str().unwrap(),
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "empty commit tar to file");
    let extract_dir = tempdir().expect("extract dir");
    let tar_out = Command::new("tar")
        .arg("-xf")
        .arg(&archive_path)
        .arg("-C")
        .arg(extract_dir.path())
        .output()
        .expect("run system tar -xf");
    assert!(
        tar_out.status.success(),
        "system tar -xf failed: {}",
        String::from_utf8_lossy(&tar_out.stderr)
    );
    let extracted: Vec<_> = fs::read_dir(extract_dir.path())
        .expect("read extract dir")
        .collect();
    assert!(
        extracted.is_empty(),
        "empty commit tar must extract nothing"
    );
}

#[test]
fn ar02_head_colon_empty_tar_zero_blocks() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD:"], repo.path());
    assert_cli_success(&out, "HEAD: empty tar");
    assert_eq!(out.stdout.len(), 10_240);
    assert!(
        out.stdout.iter().all(|&b| b == 0),
        "HEAD: empty tar must be 10240 zero bytes"
    );
}

#[test]
fn ar02_empty_tree_oid_tar_zero_blocks() {
    let (repo, _, tree_oid) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar", &tree_oid], repo.path());
    assert_cli_success(&out, "empty tree OID tar");
    assert_eq!(out.stdout.len(), 10_240);
    assert!(
        out.stdout.iter().all(|&b| b == 0),
        "empty tree OID tar must be 10240 zero bytes"
    );
}

#[test]
fn ar12_empty_commit_tar_prefix() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(
        &["archive", "--format=tar", "--prefix=foo/", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "empty commit tar with prefix");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path_bytes, b"foo/");
    assert_eq!(entries[0].entry_type, tar::EntryType::Directory);
}

#[test]
fn ar12_empty_tree_tar_prefix() {
    let (repo, _, tree_oid) = create_empty_commit_repo();
    let out = run_libra_command(
        &["archive", "--format=tar", "--prefix=foo/", &tree_oid],
        repo.path(),
    );
    assert_cli_success(&out, "empty tree tar with prefix");
    let raw = parse_raw_tar_headers(&out.stdout);
    assert_eq!(
        raw.len(),
        1,
        "bare tree prefix tar must not have pax_global_header"
    );
    assert_eq!(raw[0].name, b"foo/");
    assert_eq!(raw[0].typeflag, b'5');
}

#[test]
fn ar12_tar_prefix_extracts_directory() {
    let (repo, _, _) = create_empty_commit_repo();
    let archive_path = repo.path().join("prefix-empty.tar");
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix=foo/",
            "-o",
            archive_path.to_str().unwrap(),
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "empty commit prefix tar to file");
    let extract_dir = tempdir().expect("extract dir");
    let tar_out = Command::new("tar")
        .arg("-xf")
        .arg(&archive_path)
        .arg("-C")
        .arg(extract_dir.path())
        .output()
        .expect("run system tar -xf");
    assert!(tar_out.status.success());
    let names: Vec<String> = fs::read_dir(extract_dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["foo"]);
    assert!(extract_dir.path().join("foo").is_dir());
    assert!(
        fs::read_dir(extract_dir.path().join("foo"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn ar12_empty_commit_tar_gz() {
    let (repo, commit_oid, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar.gz", "HEAD"], repo.path());
    assert_cli_success(&out, "empty commit tar.gz");
    assert!(is_gzip(&out.stdout));
    let tar_bytes = decompress_gz(&out.stdout);
    assert_eq!(tar_bytes.len(), 10_240);
    let raw = parse_raw_tar_headers(&tar_bytes);
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].name, b"pax_global_header");
    assert!(String::from_utf8_lossy(&raw[0].payload).contains(&commit_oid));
}

#[test]
fn ar12_empty_commit_tar_bz2() {
    let (repo, commit_oid, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar.bz2", "HEAD"], repo.path());
    assert_cli_success(&out, "empty commit tar.bz2");
    assert!(is_bzip2(&out.stdout));
    let tar_bytes = decompress_bz2(&out.stdout);
    assert_eq!(tar_bytes.len(), 10_240);
    let raw = parse_raw_tar_headers(&tar_bytes);
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].name, b"pax_global_header");
    assert!(String::from_utf8_lossy(&raw[0].payload).contains(&commit_oid));
}

#[test]
fn ar12_empty_tree_tar_gz() {
    let (repo, _, tree_oid) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar.gz", &tree_oid], repo.path());
    assert_cli_success(&out, "empty tree tar.gz");
    assert!(is_gzip(&out.stdout));
    let tar_bytes = decompress_gz(&out.stdout);
    assert_eq!(tar_bytes.len(), 10_240);
    assert!(tar_bytes.iter().all(|&b| b == 0));
}

#[test]
fn ar12_empty_tree_tar_bz2() {
    let (repo, _, tree_oid) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=tar.bz2", &tree_oid], repo.path());
    assert_cli_success(&out, "empty tree tar.bz2");
    assert!(is_bzip2(&out.stdout));
    let tar_bytes = decompress_bz2(&out.stdout);
    assert_eq!(tar_bytes.len(), 10_240);
    assert!(tar_bytes.iter().all(|&b| b == 0));
}

#[test]
fn ar13_empty_commit_zip_eocd() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=zip", "HEAD"], repo.path());
    assert_cli_success(&out, "empty commit zip");
    let entries = inspect_zip_entries(&out.stdout);
    assert!(
        entries.is_empty(),
        "empty commit ZIP must have zero entries"
    );
}

#[test]
fn ar13_empty_tree_zip_eocd() {
    let (repo, _, tree_oid) = create_empty_commit_repo();
    let out = run_libra_command(&["archive", "--format=zip", &tree_oid], repo.path());
    assert_cli_success(&out, "empty tree zip");
    let entries = inspect_zip_entries(&out.stdout);
    assert!(entries.is_empty(), "empty tree ZIP must have zero entries");
}

#[test]
fn ar13_empty_commit_zip_prefix() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(
        &["archive", "--format=zip", "--prefix=foo/", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "empty commit prefix zip");
    let entries = inspect_zip_entries(&out.stdout);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "foo/");
    assert!(entries[0].is_dir);
}

#[test]
fn ar13_empty_tree_zip_prefix() {
    let (repo, _, tree_oid) = create_empty_commit_repo();
    let out = run_libra_command(
        &["archive", "--format=zip", "--prefix=foo/", &tree_oid],
        repo.path(),
    );
    assert_cli_success(&out, "empty tree prefix zip");
    let entries = inspect_zip_entries(&out.stdout);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "foo/");
    assert!(entries[0].is_dir);
}

#[test]
fn ar13_zip_prefix_extracts_directory() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(
        &["archive", "--format=zip", "--prefix=foo/", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "empty prefix zip");
    let extract_dir = tempdir().expect("extract dir");
    let mut zip_reader =
        zip::ZipArchive::new(std::io::Cursor::new(&out.stdout)).expect("open prefix zip");
    zip_reader
        .extract(extract_dir.path())
        .expect("extract prefix zip");
    let names: Vec<String> = fs::read_dir(extract_dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["foo"]);
    assert!(extract_dir.path().join("foo").is_dir());
}

#[test]
fn ar14_export_ignore_empty_commit_tar() {
    let repo = tempdir().expect("create export-ignore empty repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join(".gitattributes"), "* export-ignore\n").unwrap();
    fs::write(repo.path().join("only.txt"), "secret\n").unwrap();
    commit_archive_fixture(repo.path(), &[".gitattributes", "only.txt"]);
    let commit_oid = rev_parse(repo.path(), "HEAD");

    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "export-ignore empty commit tar");
    assert_eq!(out.stdout.len(), 10_240);
    let raw = parse_raw_tar_headers(&out.stdout);
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].name, b"pax_global_header");
    assert!(String::from_utf8_lossy(&raw[0].payload).contains(&commit_oid));
}

#[test]
fn ar14_export_ignore_empty_tree_tar() {
    let repo = tempdir().expect("create export-ignore empty tree repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join(".gitattributes"), "* export-ignore\n").unwrap();
    fs::write(repo.path().join("only.txt"), "secret\n").unwrap();
    commit_archive_fixture(repo.path(), &[".gitattributes", "only.txt"]);
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");

    let out = run_libra_command(&["archive", "--format=tar", &tree_oid], repo.path());
    assert_cli_success(&out, "export-ignore empty tree tar");
    assert_eq!(out.stdout.len(), 10_240);
    assert!(out.stdout.iter().all(|&b| b == 0));
}

#[test]
fn ar14_unmatched_pathspec_still_fails() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--format=tar", "HEAD", "does-not-exist"],
        repo.path(),
    );
    assert!(!out.status.success(), "unmatched pathspec must fail");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn ar14_unborn_head_still_fails() {
    let repo = tempdir().expect("unborn repo");
    init_repo_via_cli(repo.path());
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert!(!out.status.success(), "unborn HEAD must fail");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn ar02_empty_subtree_omits_directory_entry() {
    let (repo, commit_oid, _, _) = create_empty_subtree_repo(false);

    // Commit source with empty subtree `sub`: must NOT emit `sub/`, only pax_global_header.
    let commit_out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&commit_out, "commit with empty subtree");
    assert_eq!(commit_out.stdout.len(), 10_240);
    let raw = parse_raw_tar_headers(&commit_out.stdout);
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].name, b"pax_global_header");
    assert!(String::from_utf8_lossy(&raw[0].payload).contains(&commit_oid));

    // Direct `HEAD:sub` empty subtree: 10240 zero bytes.
    let sub_out = run_libra_command(&["archive", "--format=tar", "HEAD:sub"], repo.path());
    assert_cli_success(&sub_out, "HEAD:sub empty subtree");
    assert_eq!(sub_out.stdout.len(), 10_240);
    assert!(sub_out.stdout.iter().all(|&b| b == 0));
}

#[test]
fn ar02_empty_subtree_direct_pathspec_zero_blocks() {
    let (repo, commit_oid, tree_oid, _) = create_empty_subtree_repo(true);

    // Commit + direct pathspec `HEAD -- sub`: matches empty subtree, drops dir queue -> pax-only 10240B.
    let commit_out = run_libra_command(
        &["archive", "--format=tar", "HEAD", "--", "sub"],
        repo.path(),
    );
    assert_cli_success(&commit_out, "HEAD -- sub");
    assert_eq!(commit_out.stdout.len(), 10_240);
    let raw = parse_raw_tar_headers(&commit_out.stdout);
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].name, b"pax_global_header");
    assert!(String::from_utf8_lossy(&raw[0].payload).contains(&commit_oid));

    // Bare tree + direct pathspec `<tree_oid> -- sub`: 10240 zero bytes.
    let tree_out = run_libra_command(
        &["archive", "--format=tar", &tree_oid, "--", "sub"],
        repo.path(),
    );
    assert_cli_success(&tree_out, "tree -- sub");
    assert_eq!(tree_out.stdout.len(), 10_240);
    assert!(tree_out.stdout.iter().all(|&b| b == 0));
}

#[test]
fn ar15_output_file_write_error() {
    let (repo, _, _) = create_empty_commit_repo();
    let dir_target = repo.path().join("existing_dir");
    fs::create_dir(&dir_target).unwrap();
    let out = run_libra_command(
        &["archive", "-o", dir_target.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "writing empty archive to a directory must fail"
    );
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
}

#[test]
fn ar15_empty_archive_write_error_code() {
    let (repo, _, _) = create_empty_commit_repo();
    let missing_out = repo.path().join("missing-parent").join("empty.tar");
    let out = run_libra_command(
        &["archive", "-o", missing_out.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert!(!out.status.success());
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        report.error_code, "LBR-IO-002",
        "empty archive write failure must return IoWriteFailed (LBR-IO-002), not LBR-CLI-003"
    );
    assert_ne!(report.error_code, "LBR-CLI-003");
}

#[test]
fn ar15_empty_source_marker_routing() {
    // Verify both ResolvedEmptyTree and ExportIgnoredAll route cleanly for
    // commit (pax-only) vs bare tree (10240 zero bytes).
    let (empty_repo, empty_commit_oid, empty_tree_oid) = create_empty_commit_repo();
    let c_tar = run_libra_command(&["archive", "--format=tar", "HEAD"], empty_repo.path());
    assert_cli_success(&c_tar, "resolved empty commit");
    let c_raw = parse_raw_tar_headers(&c_tar.stdout);
    assert_eq!(c_raw.len(), 1);
    assert!(String::from_utf8_lossy(&c_raw[0].payload).contains(&empty_commit_oid));

    let t_tar = run_libra_command(
        &["archive", "--format=tar", &empty_tree_oid],
        empty_repo.path(),
    );
    assert_cli_success(&t_tar, "resolved empty tree");
    assert_eq!(t_tar.stdout.len(), 10_240);
    assert!(t_tar.stdout.iter().all(|&b| b == 0));

    let ign_repo = tempdir().unwrap();
    init_repo_via_cli(ign_repo.path());
    configure_identity_via_cli(ign_repo.path());
    fs::write(ign_repo.path().join(".gitattributes"), "* export-ignore\n").unwrap();
    fs::write(ign_repo.path().join("a.txt"), "a\n").unwrap();
    commit_archive_fixture(ign_repo.path(), &[".gitattributes", "a.txt"]);
    let ign_commit = rev_parse(ign_repo.path(), "HEAD");
    let ign_tree = rev_parse(ign_repo.path(), "HEAD^{tree}");

    let ic_tar = run_libra_command(&["archive", "--format=tar", "HEAD"], ign_repo.path());
    assert_cli_success(&ic_tar, "export-ignored commit");
    let ic_raw = parse_raw_tar_headers(&ic_tar.stdout);
    assert_eq!(ic_raw.len(), 1);
    assert!(String::from_utf8_lossy(&ic_raw[0].payload).contains(&ign_commit));

    let it_tar = run_libra_command(&["archive", "--format=tar", &ign_tree], ign_repo.path());
    assert_cli_success(&it_tar, "export-ignored tree");
    assert_eq!(it_tar.stdout.len(), 10_240);
    assert!(it_tar.stdout.iter().all(|&b| b == 0));
}

// ── AR-03: Ordered --prefix / --add-file & non-UTF-8 contract ────────────────

#[test]
fn ar03_first_prefix_add_file() {
    let repo = create_archive_test_repo();
    fs::write(repo.path().join("untracked"), "extra content\n").unwrap();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix=one/",
            "--add-file=untracked",
            "--prefix=two/",
            "--add-file=untracked",
            "--prefix=",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "ordered prefix add-file");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"one/untracked" && e.content == b"extra content\n"),
        "first --add-file must land at one/untracked"
    );
}

#[test]
fn ar03_second_prefix_add_file() {
    let repo = create_archive_test_repo();
    fs::write(repo.path().join("untracked"), "extra content\n").unwrap();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix=one/",
            "--add-file=untracked",
            "--prefix=two/",
            "--add-file=untracked",
            "--prefix=",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "ordered prefix add-file");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"two/untracked" && e.content == b"extra content\n"),
        "second --add-file must land at two/untracked"
    );
}

#[test]
fn ar03_final_empty_prefix_tree() {
    let repo = create_archive_test_repo();
    fs::write(repo.path().join("untracked"), "extra content\n").unwrap();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix=one/",
            "--add-file=untracked",
            "--prefix=two/",
            "--add-file=untracked",
            "--prefix=",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "ordered prefix add-file");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries.iter().any(|e| e.path_bytes == b"README.md"),
        "final empty --prefix= must leave tree entries unprefixed"
    );
    assert!(
        entries.iter().any(|e| e.path_bytes == b"src/main.rs"),
        "final empty --prefix= must leave nested tree entries unprefixed"
    );
    assert!(
        !entries.iter().any(|e| e.path_bytes == b"two/README.md"),
        "tree entries must not inherit overwritten earlier prefix"
    );
}

#[test]
fn ar03_add_file_preserves_nested_relative_path() {
    let repo = create_archive_test_repo();
    fs::create_dir_all(repo.path().join("dir")).unwrap();
    fs::write(repo.path().join("dir/untracked"), "nested bytes\n").unwrap();

    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix=rel/",
            "--add-file=dir/untracked",
            "--prefix=",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "nested relative --add-file");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"rel/dir/untracked" && e.content == b"nested bytes\n"),
        "nested relative path must be preserved under preceding prefix, not truncated to basename"
    );
    assert!(
        !entries.iter().any(|e| e.path_bytes == b"rel/untracked"),
        "must not truncate nested --add-file to basename"
    );
}

#[test]
fn ar03_add_file_rejects_unsafe_path() {
    let repo = create_archive_test_repo();
    let out_file = repo.path().join("should-not-write.tar");
    let abs_file = repo.path().join("abs.txt");
    fs::write(&abs_file, "abs\n").unwrap();

    for bad in [
        abs_file.to_str().unwrap(),
        "../outside.txt",
        "dir/../../escape.txt",
        ".libra/config.db",
    ] {
        let out = run_libra_command(
            &[
                "archive",
                "-o",
                out_file.to_str().unwrap(),
                "--add-file",
                bad,
                "HEAD",
            ],
            repo.path(),
        );
        assert!(!out.status.success(), "unsafe --add-file '{bad}' must fail");
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert!(
            !out_file.exists(),
            "rejected --add-file '{bad}' must not write archive"
        );
    }
}

#[cfg(unix)]
#[test]
fn ar03_argv_projection_preserves_non_utf8() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let repo = create_archive_test_repo();
    let bad_file_name = OsString::from_vec(b"extra-\xff.txt".to_vec());
    let bad_out_name = OsString::from_vec(b"archive-\xfe.tar".to_vec());
    fs::write(repo.path().join(&bad_file_name), b"raw bytes\n").unwrap();

    let args = vec![
        OsString::from("archive"),
        OsString::from("--format=tar"),
        OsString::from("-o"),
        bad_out_name.clone(),
        OsString::from("--add-file"),
        bad_file_name.clone(),
        OsString::from("HEAD"),
    ];
    let out = run_libra_os_command(&args, repo.path(), &[]);
    assert_cli_success(&out, "non-utf8 output and add-file");

    let out_path = repo.path().join(&bad_out_name);
    assert!(out_path.exists(), "non-UTF-8 output archive must exist");
    let entries = parse_tar_entries_detailed(&read_bytes(&out_path));
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"extra-\xff.txt" && e.content == b"raw bytes\n"),
        "tar archive must preserve raw non-UTF-8 --add-file bytes"
    );
}

#[cfg(unix)]
#[test]
fn ar03_non_utf8_prefix_and_add_file_tar() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let repo = create_archive_test_repo();
    let sub_dir = OsString::from_vec(b"dir-\xfa".to_vec());
    let rel_file = OsString::from_vec(b"dir-\xfa/file-\xfb.txt".to_vec());
    fs::create_dir_all(repo.path().join(&sub_dir)).unwrap();
    fs::write(repo.path().join(&rel_file), b"non-utf8 tar\n").unwrap();

    let prefix = OsString::from_vec(b"pre-\xff/".to_vec());
    let args = vec![
        OsString::from("archive"),
        OsString::from("--format=tar"),
        OsString::from("--prefix"),
        prefix,
        OsString::from("--add-file"),
        rel_file,
        OsString::from("HEAD"),
    ];
    let out = run_libra_os_command(&args, repo.path(), &[]);
    assert_cli_success(&out, "non-utf8 prefix and add-file in tar");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"pre-\xff/dir-\xfa/file-\xfb.txt"),
        "tar must preserve non-UTF-8 prefix + nested add-file bytes"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"pre-\xff/README.md"),
        "tar must preserve non-UTF-8 prefix on tree entries"
    );

    // Non-UTF-8 pathspec must explicitly fail closed (ADR-AR-03).
    let bad_pathspec = OsString::from_vec(b"bad-\xff".to_vec());
    let bad_args = vec![
        OsString::from("archive"),
        OsString::from("--format=tar"),
        OsString::from("HEAD"),
        bad_pathspec,
    ];
    let bad_out = run_libra_os_command(&bad_args, repo.path(), &[]);
    assert!(
        !bad_out.status.success(),
        "non-UTF-8 pathspec must fail closed"
    );
    let (_, report) = parse_cli_error_stderr(&bad_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[cfg(unix)]
#[test]
fn ar03_non_utf8_zip_path_rejected() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let repo = create_archive_test_repo();
    let prefix = OsString::from_vec(b"bad-\xff/".to_vec());
    let out_file = repo.path().join("bad-zip.zip");
    let args = vec![
        OsString::from("archive"),
        OsString::from("--format=zip"),
        OsString::from("--prefix"),
        prefix,
        OsString::from("-o"),
        out_file.as_os_str().to_os_string(),
        OsString::from("HEAD"),
    ];
    let out = run_libra_os_command(&args, repo.path(), &[]);
    assert!(!out.status.success(), "non-UTF-8 ZIP path must fail closed");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        !out_file.exists(),
        "failed non-UTF-8 ZIP write must not leave partial output file"
    );
}

#[cfg(unix)]
#[test]
fn ar03_non_utf8_zip_output_path() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let repo = create_archive_test_repo();
    let out_name = OsString::from_vec(b"non-utf8-\xfe.zip".to_vec());
    let args = vec![
        OsString::from("archive"),
        OsString::from("-o"),
        out_name.clone(),
        OsString::from("HEAD"),
    ];
    let out = run_libra_os_command(&args, repo.path(), &[]);
    assert_cli_success(&out, "non-utf8 -o .zip output");

    let out_path = repo.path().join(&out_name);
    assert!(out_path.exists());
    let entries = inspect_zip_entries(&read_bytes(&out_path));
    assert!(entries.iter().any(|e| e.name == "README.md"));
}

// ── AR-04 / AR-16: Virtual files, C-style quoting, prefix order, path safety ─

#[test]
fn ar16_virtual_file_prefix_order() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--prefix=v1/",
            "--add-virtual-file=hello:world",
            "--prefix=v2/",
            "--add-virtual-file=other:data",
            "--prefix=",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "virtual file prefix order");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"v1/hello" && e.content == b"world")
    );
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"v2/other" && e.content == b"data")
    );
    assert!(entries.iter().any(|e| e.path_bytes == b"README.md"));
}

#[test]
fn ar16_virtual_file_ignores_worktree() {
    let repo = create_archive_test_repo();
    fs::write(repo.path().join("hello"), "WORKTREE CONTENT\n").unwrap();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--add-virtual-file=hello:inline-only",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "virtual file ignores worktree");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let entry = entries
        .iter()
        .find(|e| e.path_bytes == b"hello")
        .expect("virtual entry present");
    assert_eq!(entry.content, b"inline-only");
}

#[test]
fn ar16_virtual_file_rejects_absolute_path() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--add-virtual-file=/etc/passwd:nope", "HEAD"],
        repo.path(),
    );
    assert!(!out.status.success());
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar16_virtual_file_rejects_parent_escape() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--add-virtual-file=sub/../../escape:nope",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(!out.status.success());
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar16_public_virtual_name() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--add-virtual-file=hello:world",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "public virtual name");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(entries.iter().any(|e| e.path_bytes == b"hello"));
}

#[test]
fn ar16_public_virtual_content() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--add-virtual-file=hello:world",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "public virtual content");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let entry = entries
        .iter()
        .find(|e| e.path_bytes == b"hello")
        .expect("hello entry");
    assert_eq!(entry.content, b"world");
}

#[test]
fn ar16_public_quoted_colon_path() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            r#"--add-virtual-file="a:b:c":"#,
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "public quoted colon path");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries.iter().any(|e| e.path_bytes == b"a:b:c"),
        "quoted colon path must be preserved verbatim"
    );
}

#[test]
fn ar16_public_quoted_empty_content() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            r#"--add-virtual-file="a:b:c":"#,
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "public quoted empty content");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let entry = entries
        .iter()
        .find(|e| e.path_bytes == b"a:b:c")
        .expect("a:b:c entry");
    assert!(entry.content.is_empty());
}

#[cfg(unix)]
#[test]
fn ar04_non_utf8_virtual_file_tar_and_zip_rejected() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let repo = create_archive_test_repo();
    let spec = OsString::from_vec(b"virt-\xff.txt:raw-v".to_vec());

    // TAR preserves raw non-UTF-8 virtual path bytes.
    let tar_args = vec![
        OsString::from("archive"),
        OsString::from("--format=tar"),
        OsString::from("--add-virtual-file"),
        spec.clone(),
        OsString::from("HEAD"),
    ];
    let tar_out = run_libra_os_command(&tar_args, repo.path(), &[]);
    assert_cli_success(&tar_out, "non-utf8 virtual file tar");
    let entries = parse_tar_entries_detailed(&tar_out.stdout);
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == b"virt-\xff.txt" && e.content == b"raw-v")
    );

    // ZIP fails closed with IoWriteFailed (LBR-IO-002).
    let zip_args = vec![
        OsString::from("archive"),
        OsString::from("--format=zip"),
        OsString::from("--add-virtual-file"),
        spec,
        OsString::from("HEAD"),
    ];
    let zip_out = run_libra_os_command(&zip_args, repo.path(), &[]);
    assert!(!zip_out.status.success());
    let (_, report) = parse_cli_error_stderr(&zip_out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
}

// ── AR-08: --list rejects extra positional parameters ────────────────────────

#[test]
fn ar08_list_extra_parameter_fails() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--list", "blah"], repo.path());
    assert!(!out.status.success(), "--list blah must fail");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar08_list_extra_has_no_stdout() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--list", "blah"], repo.path());
    assert!(!out.status.success());
    assert!(
        out.stdout.is_empty(),
        "failed --list must emit no stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn ar08_list_extra_error_names_parameter() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--list", "blah"], repo.path());
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("blah"),
        "error output must name extra parameter 'blah': {stderr}"
    );
}

// ── AR-18: archive-local --end-of-options & short option matrix ──────────────

#[test]
fn ar18_list_end_of_options() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--list", "--end-of-options"], repo.path());
    assert_cli_success(&out, "--list --end-of-options");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );
}

#[test]
fn ar18_end_of_options_extra_is_positional() {
    let repo = create_archive_test_repo();
    for extra in ["blah", "-0"] {
        let out = run_libra_command(
            &["archive", "--list", "--end-of-options", extra],
            repo.path(),
        );
        assert!(
            !out.status.success(),
            "--list --end-of-options {extra} must reject positional"
        );
        assert!(out.stdout.is_empty());
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert!(report.message.contains(extra), "{}", report.message);
    }
}

#[test]
fn ar18_plain_double_dash_regression() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--list", "--"], repo.path());
    assert_cli_success(&out, "--list --");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );
}

#[test]
fn ar18_short_output_attached() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "-oATTACHED.tar", "HEAD"], repo.path());
    assert_cli_success(&out, "-oATTACHED.tar");
    let path = repo.path().join("ATTACHED.tar");
    assert!(path.exists(), "attached -oFILE must write FILE");
    let entries = parse_tar_entries_detailed(&read_bytes(&path));
    assert!(entries.iter().any(|e| e.path_bytes == b"README.md"));
}

#[test]
fn ar18_short_format_attached() {
    let repo = create_archive_test_repo();
    let out_file = repo.path().join("attached-fmt.out");
    let out = run_libra_command(
        &["archive", "-fzip", "-o", out_file.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "-fzip attached format");
    let entries = inspect_zip_entries(&read_bytes(&out_file));
    assert!(entries.iter().any(|e| e.name == "README.md"));

    // `-ffmt` must fail strictly without creating an archive.
    let bad_file = repo.path().join("bad-fmt.out");
    let bad = run_libra_command(
        &["archive", "-ffmt", "-o", bad_file.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert!(!bad.status.success(), "-ffmt must be rejected strictly");
    let (_, report) = parse_cli_error_stderr(&bad.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(!bad_file.exists(), "rejected -ffmt must not write archive");
}

#[test]
fn ar18_short_boolean_does_not_consume_value() {
    let repo = create_archive_test_repo();

    // `-l blah` and `-l -0` must fail (never swallow next token as value).
    for extra in ["blah", "-0"] {
        let out = run_libra_command(&["archive", "-l", extra], repo.path());
        assert!(!out.status.success(), "-l {extra} must fail");
        assert!(out.stdout.is_empty());
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }

    // `-v HEAD` must treat `HEAD` as treeish, not a value for `-v`.
    let out = run_libra_command(&["archive", "-v", "HEAD"], repo.path());
    assert_cli_success(&out, "-v HEAD");
    assert!(is_tar(&out.stdout));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("README.md"));
}

// ── AR-05 / AR-17: Numeric compression options & ZIP Stored/Deflated ─────────

fn create_repo_with_minus_zero_file() -> tempfile::TempDir {
    let repo = tempdir().expect("create -0 fixture repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(
        repo.path().join("-0"),
        "literal dash zero content\n".repeat(40),
    )
    .unwrap();
    fs::write(
        repo.path().join("normal.txt"),
        "normal content\n".repeat(40),
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--", "-0", "normal.txt"], repo.path()),
        "add -0 and normal.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "dash zero fixture", "--no-verify"],
            repo.path(),
        ),
        "commit dash zero fixture",
    );
    repo
}

#[test]
fn ar17_zip_zero_stored() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=zip", "-0", "HEAD"], repo.path());
    assert_cli_success(&out, "zip -0");
    let entries = inspect_zip_entries(&out.stdout);
    let readme = entries
        .iter()
        .find(|e| e.name == "README.md")
        .expect("README.md in zip");
    assert_eq!(
        readme.compression,
        zip::CompressionMethod::Stored,
        "ZIP level 0 must use Stored"
    );
}

#[test]
fn ar17_zip_one_deflated() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=zip", "-1", "HEAD"], repo.path());
    assert_cli_success(&out, "zip -1");
    let entries = inspect_zip_entries(&out.stdout);
    let readme = entries
        .iter()
        .find(|e| e.name == "README.md")
        .expect("README.md in zip");
    assert_eq!(
        readme.compression,
        zip::CompressionMethod::Deflated,
        "ZIP level 1 must use Deflated"
    );
}

#[test]
fn ar17_zip_nine_deflated() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=zip", "-9", "HEAD"], repo.path());
    assert_cli_success(&out, "zip -9");
    let entries = inspect_zip_entries(&out.stdout);
    let readme = entries
        .iter()
        .find(|e| e.name == "README.md")
        .expect("README.md in zip");
    assert_eq!(
        readme.compression,
        zip::CompressionMethod::Deflated,
        "ZIP level 9 must use Deflated"
    );
}

#[test]
fn ar17_tar_ignores_level() {
    let repo = create_archive_test_repo();
    let out0 = run_libra_command(&["archive", "--format=tar", "-0", "HEAD"], repo.path());
    let out_default = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out0, "tar -0");
    assert_cli_success(&out_default, "tar default");
    assert!(is_tar(&out0.stdout));
    assert_eq!(out0.stdout, out_default.stdout);
}

#[test]
fn ar17_bzip2_zero_maps_one() {
    let repo = create_archive_test_repo();
    let plain = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    let bz0 = run_libra_command(&["archive", "--format=tar.bz2", "-0", "HEAD"], repo.path());
    assert_cli_success(&plain, "plain tar");
    assert_cli_success(&bz0, "tar.bz2 -0");
    assert!(is_bzip2(&bz0.stdout));
    assert_eq!(
        decompress_bz2(&bz0.stdout),
        plain.stdout,
        "decompressed tar.bz2 -0 must match plain tar bytes"
    );
}

#[test]
fn ar05_public_output_value_minus_zero() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--output", "-0", "HEAD"], repo.path());
    assert_cli_success(&out, "--output -0");
    let dest = repo.path().join("-0");
    assert!(dest.exists(), "--output -0 must create file named '-0'");
    let entries = parse_tar_entries_detailed(&read_bytes(&dest));
    assert!(entries.iter().any(|e| e.path_bytes == b"README.md"));
}

#[test]
fn ar05_public_prefix_value_minus_zero() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--format=tar", "--prefix", "-0", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "--prefix -0");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(
        entries.iter().any(|e| e.path_bytes == b"-0/README.md"),
        "--prefix -0 must prepend '-0/' to entries"
    );
}

#[test]
fn ar05_public_double_dash_literal_minus_zero() {
    let repo = create_repo_with_minus_zero_file();
    let out = run_libra_command(
        &["archive", "--format=tar", "HEAD", "--", "-0"],
        repo.path(),
    );
    assert_cli_success(&out, "HEAD -- -0");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let paths: Vec<Vec<u8>> = entries.iter().map(|e| e.path_bytes.clone()).collect();
    assert_eq!(paths, vec![b"-0".to_vec()]);
}

#[test]
fn ar05_public_end_marker_literal_minus_zero() {
    let repo = create_repo_with_minus_zero_file();
    let out = run_libra_command(
        &["archive", "--format=tar", "HEAD", "--end-of-options", "-0"],
        repo.path(),
    );
    assert_cli_success(&out, "HEAD --end-of-options -0");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let paths: Vec<Vec<u8>> = entries.iter().map(|e| e.path_bytes.clone()).collect();
    assert_eq!(paths, vec![b"-0".to_vec()]);
}

#[test]
fn ar05_public_numeric_then_long_last_wins() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=zip",
            "-0",
            "--compression-level=9",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "-0 --compression-level=9");
    let entries = inspect_zip_entries(&out.stdout);
    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(readme.compression, zip::CompressionMethod::Deflated);
}

#[test]
fn ar05_public_long_then_numeric_last_wins() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=zip",
            "--compression-level=9",
            "-0",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "--compression-level=9 -0");
    let entries = inspect_zip_entries(&out.stdout);
    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(readme.compression, zip::CompressionMethod::Stored);
}

#[test]
fn ar05_output_value_preserves_default_zip_method() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--format=zip", "--output", "-0", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "--format=zip --output -0");
    let entries = inspect_zip_entries(&read_bytes(&repo.path().join("-0")));
    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(
        readme.compression,
        zip::CompressionMethod::Deflated,
        "separated --output -0 must not alter default ZIP Deflated compression"
    );
}

#[test]
fn ar05_prefix_value_preserves_default_zip_method() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--format=zip", "--prefix", "-0", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "--format=zip --prefix -0");
    let entries = inspect_zip_entries(&out.stdout);
    let readme = entries.iter().find(|e| e.name == "-0/README.md").unwrap();
    assert_eq!(
        readme.compression,
        zip::CompressionMethod::Deflated,
        "separated --prefix -0 must not alter default ZIP Deflated compression"
    );
}

#[test]
fn ar05_double_dash_path_preserves_default_zip_method() {
    let repo = create_repo_with_minus_zero_file();
    let out = run_libra_command(
        &["archive", "--format=zip", "HEAD", "--", "-0"],
        repo.path(),
    );
    assert_cli_success(&out, "--format=zip HEAD -- -0");
    let entries = inspect_zip_entries(&out.stdout);
    let file = entries.iter().find(|e| e.name == "-0").unwrap();
    assert_eq!(
        file.compression,
        zip::CompressionMethod::Deflated,
        "post-'--' -0 path must not alter default ZIP Deflated compression"
    );
}

#[test]
fn ar05_end_marker_path_preserves_default_zip_method() {
    let repo = create_repo_with_minus_zero_file();
    let out = run_libra_command(
        &["archive", "--format=zip", "HEAD", "--end-of-options", "-0"],
        repo.path(),
    );
    assert_cli_success(&out, "--format=zip HEAD --end-of-options -0");
    let entries = inspect_zip_entries(&out.stdout);
    let file = entries.iter().find(|e| e.name == "-0").unwrap();
    assert_eq!(
        file.compression,
        zip::CompressionMethod::Deflated,
        "post-'--end-of-options' -0 path must not alter default ZIP Deflated compression"
    );
}

#[test]
fn ar05_public_short_format_attached_deep_gate() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "-fzip", "-oOUT.zip", "HEAD"], repo.path());
    assert_cli_success(&out, "-fzip -oOUT.zip HEAD");
    let out_path = repo.path().join("OUT.zip");
    assert!(out_path.exists());
    let entries = inspect_zip_entries(&read_bytes(&out_path));
    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(readme.compression, zip::CompressionMethod::Deflated);
}

#[test]
fn ar05_public_short_output_attached_numeric_gate() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "-oFILE.zip", "-0", "HEAD"], repo.path());
    assert_cli_success(&out, "-oFILE.zip -0 HEAD");
    let out_path = repo.path().join("FILE.zip");
    assert!(out_path.exists());
    let entries = inspect_zip_entries(&read_bytes(&out_path));
    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(readme.compression, zip::CompressionMethod::Stored);
}

// ── AR-06: ISO 8601 basic numeric offsets ────────────────────────────────────

#[test]
fn ar06_basic_negative_offset() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07 22:13:13 -0200",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "basic negative offset");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert_eq!(entries[0].mtime, 1_112_919_193);
}

#[test]
fn ar06_basic_positive_offset() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07 22:13:13 +0530",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "basic positive offset");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert_eq!(entries[0].mtime, 1_112_892_193);
}

#[test]
fn ar06_extended_offset_regression() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07T22:13:13-02:00",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "extended offset regression");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert_eq!(entries[0].mtime, 1_112_919_193);
}

#[test]
fn ar06_t_basic_negative_offset() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07T22:13:13-0200",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "T basic negative offset");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert_eq!(entries[0].mtime, 1_112_919_193);
}

#[test]
fn ar06_t_basic_positive_offset() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07T22:13:13+0530",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "T basic positive offset");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert_eq!(entries[0].mtime, 1_112_892_193);
}

#[test]
fn ar06_invalid_basic_offset() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07T22:13:13-2500",
            "HEAD",
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar06_mtime_applies_to_file_entry() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2005-04-07T22:13:13+0530",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "mtime on file entry");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let file = entries
        .iter()
        .find(|e| e.path_bytes == b"src/main.rs")
        .expect("src/main.rs in tar");
    assert_eq!(file.entry_type, tar::EntryType::Regular);
    assert_eq!(file.mtime, 1_112_892_193);
}

#[test]
fn ar06_log_since_t_basic_offset() {
    let repo = tempdir().expect("create log basic-offset repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    // Old commit: 2020-01-01 00:00:00 +0000 (1577836800)
    fs::write(repo.path().join("a.txt"), "old\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], repo.path()),
        "add old",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "old-commit", "--no-verify"],
            repo.path(),
            &[
                ("GIT_AUTHOR_DATE", "1577836800 +0000"),
                ("GIT_COMMITTER_DATE", "1577836800 +0000"),
            ],
        ),
        "commit old",
    );

    // New commit: 2024-06-01 12:00:00 +0000 (1717243200)
    fs::write(repo.path().join("b.txt"), "new\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b.txt"], repo.path()),
        "add new",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "new-commit", "--no-verify"],
            repo.path(),
            &[
                ("GIT_AUTHOR_DATE", "1717243200 +0000"),
                ("GIT_COMMITTER_DATE", "1717243200 +0000"),
            ],
        ),
        "commit new",
    );

    // 2024-06-01T17:00:00+0530 == 2024-06-01T11:30:00Z (between old and new)
    let out = run_libra_command(
        &["log", "--since=2024-06-01T17:00:00+0530", "--oneline"],
        repo.path(),
    );
    assert_cli_success(&out, "log --since with T basic offset");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("new-commit"),
        "expected new-commit: {stdout}"
    );
    assert!(
        !stdout.contains("old-commit"),
        "old-commit must be filtered out: {stdout}"
    );
}

// ── AR-21: Explicit directory entries architecture & TAR/ZIP output ──────────

#[test]
fn ar21_tar_directory_entries_and_mode() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "tar with directories");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let dir_idx = entries
        .iter()
        .position(|e| e.path_bytes == b"src/")
        .expect("tar must contain explicit src/ directory entry with trailing slash");
    let file_idx = entries
        .iter()
        .position(|e| e.path_bytes == b"src/main.rs")
        .expect("tar must contain src/main.rs");
    assert!(
        dir_idx < file_idx,
        "directory src/ must precede src/main.rs"
    );
    assert_eq!(entries[dir_idx].entry_type, tar::EntryType::Directory);
    assert_eq!(entries[dir_idx].mode & 0o777, 0o755);
}

#[test]
fn ar21_zip_directory_entries_and_mode() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--format=zip", "HEAD"], repo.path());
    assert_cli_success(&out, "zip with directories");
    let entries = inspect_zip_entries(&out.stdout);
    let dir_idx = entries
        .iter()
        .position(|e| e.name == "src/")
        .expect("zip must contain explicit src/ directory entry");
    let file_idx = entries
        .iter()
        .position(|e| e.name == "src/main.rs")
        .expect("zip must contain src/main.rs");
    assert!(
        dir_idx < file_idx,
        "directory src/ must precede src/main.rs"
    );
    assert!(entries[dir_idx].is_dir);
    assert!(entries[dir_idx].name.ends_with('/'));
    let unix_mode = entries[dir_idx]
        .unix_mode
        .expect("zip directory must record Unix mode");
    assert_eq!(unix_mode & 0o777, 0o755);
}

#[test]
fn ar21_mtime_applies_to_tar_directory_entry() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--mtime=2020-01-02T03:04:05+0000",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "tar directory mtime");
    let entries = parse_tar_entries_detailed(&out.stdout);
    let dir = entries
        .iter()
        .find(|e| e.path_bytes == b"src/")
        .expect("src/ directory");
    assert_eq!(dir.mtime, 1_577_934_245);
}

#[test]
fn ar21_mtime_applies_to_zip_directory_entry() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--format=zip",
            "--mtime=2020-01-02T03:04:05+0000",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "zip directory mtime");
    let entries = inspect_zip_entries(&out.stdout);
    let dir = entries.iter().find(|e| e.name == "src/").expect("src/ dir");
    assert_eq!(
        (
            dir.last_modified.year(),
            dir.last_modified.month(),
            dir.last_modified.day(),
            dir.last_modified.hour(),
            dir.last_modified.minute(),
        ),
        (2020, 1, 2, 3, 4)
    );
}

#[test]
fn ar21_default_commit_and_tree_directory_mtime() {
    let repo = create_archive_test_repo();
    let commit_time = head_committer_time(repo.path());
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");

    // Commit source: TAR and ZIP directory entries inherit committer time.
    let c_tar = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&c_tar, "commit tar dir mtime");
    let c_tar_dir = parse_tar_entries_detailed(&c_tar.stdout)
        .into_iter()
        .find(|e| e.path_bytes == b"src/")
        .unwrap();
    assert_eq!(c_tar_dir.mtime, commit_time);

    let c_zip = run_libra_command(&["archive", "--format=zip", "HEAD"], repo.path());
    assert_cli_success(&c_zip, "commit zip dir mtime");
    let c_zip_dir = inspect_zip_entries(&c_zip.stdout)
        .into_iter()
        .find(|e| e.name == "src/")
        .unwrap();
    let expected_dt = chrono::DateTime::<chrono::Utc>::from_timestamp(commit_time as i64, 0)
        .expect("commit timestamp");
    assert_eq!(
        (
            c_zip_dir.last_modified.year(),
            c_zip_dir.last_modified.month(),
            c_zip_dir.last_modified.day(),
        ),
        (
            chrono::Datelike::year(&expected_dt) as u16,
            chrono::Datelike::month(&expected_dt) as u8,
            chrono::Datelike::day(&expected_dt) as u8,
        )
    );

    // Bare tree source: TAR and ZIP directory entries inherit single-sampled now.
    let fixed = "1704164645"; // 2024-01-02 03:04:05 UTC
    let t_tar = run_libra_command_with_env(
        &["archive", "--format=tar", &tree_oid],
        repo.path(),
        &[("LIBRA_TEST_ARCHIVE_NOW_EPOCH", fixed)],
    );
    assert_cli_success(&t_tar, "tree tar dir mtime");
    let t_tar_dir = parse_tar_entries_detailed(&t_tar.stdout)
        .into_iter()
        .find(|e| e.path_bytes == b"src/")
        .unwrap();
    assert_eq!(t_tar_dir.mtime, 1_704_164_645);

    let t_zip = run_libra_command_with_env(
        &["archive", "--format=zip", &tree_oid],
        repo.path(),
        &[("LIBRA_TEST_ARCHIVE_NOW_EPOCH", fixed)],
    );
    assert_cli_success(&t_zip, "tree zip dir mtime");
    let t_zip_dir = inspect_zip_entries(&t_zip.stdout)
        .into_iter()
        .find(|e| e.name == "src/")
        .unwrap();
    assert_eq!(
        (
            t_zip_dir.last_modified.year(),
            t_zip_dir.last_modified.month(),
            t_zip_dir.last_modified.day(),
        ),
        (2024, 1, 2)
    );
}

fn create_partially_ignored_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create partial export-ignore repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::create_dir_all(repo.path().join("keep")).unwrap();
    fs::create_dir_all(repo.path().join("ignored_dir/nested")).unwrap();
    fs::write(
        repo.path().join(".gitattributes"),
        ".gitattributes export-ignore\nignored_dir/** export-ignore\nignored_dir/* export-ignore\n",
    )
    .unwrap();
    fs::write(repo.path().join("keep/a.txt"), "keep\n").unwrap();
    fs::write(
        repo.path().join("ignored_dir/nested/secret.txt"),
        "secret\n",
    )
    .unwrap();
    commit_archive_fixture(
        repo.path(),
        &[
            ".gitattributes",
            "keep/a.txt",
            "ignored_dir/nested/secret.txt",
        ],
    );
    repo
}

#[test]
fn ar21_export_ignored_subtree_omitted_beside_retained_files() {
    let repo = create_partially_ignored_repo();

    let tar_out = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&tar_out, "partial export-ignore tar");
    let tar_paths: Vec<String> = parse_tar_entries_detailed(&tar_out.stdout)
        .into_iter()
        .map(|e| String::from_utf8(e.path_bytes).unwrap())
        .collect();
    assert_eq!(tar_paths, vec!["keep/", "keep/a.txt"]);

    let zip_out = run_libra_command(&["archive", "--format=zip", "HEAD"], repo.path());
    assert_cli_success(&zip_out, "partial export-ignore zip");
    let zip_paths: Vec<String> = inspect_zip_entries(&zip_out.stdout)
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(zip_paths, vec!["keep/", "keep/a.txt"]);
}

// ── AR-07: Verbose directory listing ─────────────────────────────────────────

fn create_glob_verbose_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create glob verbose repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::create_dir_all(repo.path().join("a/bin")).unwrap();
    fs::write(repo.path().join("a/bin/sh"), "#!/bin/sh\n").unwrap();
    fs::write(repo.path().join("a/other.txt"), "other\n").unwrap();
    commit_archive_fixture(repo.path(), &["a/bin/sh", "a/other.txt"]);
    repo
}

#[test]
fn ar07_verbose_glob_includes_directories() {
    let repo = create_glob_verbose_repo();
    let out = run_libra_command(
        &["archive", "-v", "--format=tar", "HEAD", ":(glob)a/bin/sh"],
        repo.path(),
    );
    assert_cli_success(&out, "verbose glob archive");
    let lines: Vec<&str> = std::str::from_utf8(&out.stderr).unwrap().lines().collect();
    assert_eq!(lines, vec!["a/", "a/bin/", "a/bin/sh"]);
}

#[test]
fn ar07_verbose_lists_each_directory_once() {
    let repo = create_glob_verbose_repo();
    let out = run_libra_command(&["archive", "-v", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "verbose full archive");
    let lines: Vec<&str> = std::str::from_utf8(&out.stderr).unwrap().lines().collect();
    assert_eq!(
        lines.iter().filter(|&&l| l == "a/").count(),
        1,
        "shared directory a/ must appear exactly once: {lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|&&l| l == "a/bin/").count(),
        1,
        "a/bin/ must appear exactly once: {lines:?}"
    );
}

#[test]
fn ar07_verbose_prefix_directory() {
    let repo = create_glob_verbose_repo();
    let out = run_libra_command(
        &[
            "archive",
            "-v",
            "--prefix=pre/",
            "--format=tar",
            "HEAD",
            ":(glob)a/bin/sh",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "verbose prefix directory");
    let lines: Vec<&str> = std::str::from_utf8(&out.stderr).unwrap().lines().collect();
    assert!(lines.contains(&"pre/"), "expected pre/: {lines:?}");
    assert!(lines.contains(&"pre/a/"), "expected pre/a/: {lines:?}");
    assert!(
        lines.contains(&"pre/a/bin/"),
        "expected pre/a/bin/: {lines:?}"
    );
}

#[test]
fn ar07_verbose_prefix_file() {
    let repo = create_glob_verbose_repo();
    let out = run_libra_command(
        &[
            "archive",
            "-v",
            "--prefix=pre/",
            "--format=tar",
            "HEAD",
            ":(glob)a/bin/sh",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "verbose prefix file");
    let lines: Vec<&str> = std::str::from_utf8(&out.stderr).unwrap().lines().collect();
    assert_eq!(lines, vec!["pre/", "pre/a/", "pre/a/bin/", "pre/a/bin/sh"]);
}

#[test]
fn ar07_verbose_empty_prefix_directory() {
    let (repo, _, _) = create_empty_commit_repo();
    let out = run_libra_command(
        &["archive", "-v", "--prefix=foo/", "--format=tar", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "verbose empty archive with prefix");
    let lines: Vec<&str> = std::str::from_utf8(&out.stderr).unwrap().lines().collect();
    assert_eq!(lines, vec!["foo/"]);
}

#[test]
fn ar07_glob_archive_contains_directory_entries() {
    let repo = create_glob_verbose_repo();
    let fixed_mtime = "2022-03-04T05:06:07+0000";
    let expected_epoch = 1_646_370_367u64;

    let tar_out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            &format!("--mtime={fixed_mtime}"),
            "HEAD",
            ":(glob)a/bin/sh",
        ],
        repo.path(),
    );
    assert_cli_success(&tar_out, "glob tar dirs");
    let tar_entries = parse_tar_entries_detailed(&tar_out.stdout);
    let tar_names: Vec<String> = tar_entries
        .iter()
        .map(|e| String::from_utf8(e.path_bytes.clone()).unwrap())
        .collect();
    assert_eq!(tar_names, vec!["a/", "a/bin/", "a/bin/sh"]);
    for dir in &tar_entries[..2] {
        assert_eq!(dir.entry_type, tar::EntryType::Directory);
        assert_eq!(dir.mode & 0o777, 0o755);
        assert_eq!(dir.mtime, expected_epoch);
    }

    let zip_out = run_libra_command(
        &[
            "archive",
            "--format=zip",
            &format!("--mtime={fixed_mtime}"),
            "HEAD",
            ":(glob)a/bin/sh",
        ],
        repo.path(),
    );
    assert_cli_success(&zip_out, "glob zip dirs");
    let zip_entries = inspect_zip_entries(&zip_out.stdout);
    let zip_names: Vec<&str> = zip_entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(zip_names, vec!["a/", "a/bin/", "a/bin/sh"]);
    for dir in &zip_entries[..2] {
        assert!(dir.is_dir);
        assert_eq!(dir.unix_mode.unwrap() & 0o777, 0o755);
        assert_eq!(
            (
                dir.last_modified.year(),
                dir.last_modified.month(),
                dir.last_modified.day(),
            ),
            (2022, 3, 4)
        );
    }
}

#[test]
fn ar07_verbose_omits_export_ignored_subtree_directory() {
    let repo = create_partially_ignored_repo();
    let out = run_libra_command(&["archive", "-v", "--format=tar", "HEAD"], repo.path());
    assert_cli_success(&out, "verbose partial export-ignore");
    let lines: Vec<&str> = std::str::from_utf8(&out.stderr).unwrap().lines().collect();
    assert_eq!(lines, vec!["keep/", "keep/a.txt"]);
}

// ── AR-10: Current-repository `--remote=.` & `uploadarchive.allowUnreachable` ─

#[test]
fn ar10_remote_output_infers_zip() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--remote=.", "--output=d4.zip", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "--remote=. --output=d4.zip");
    let entries = inspect_zip_entries(&read_bytes(&repo.path().join("d4.zip")));
    assert!(entries.iter().any(|e| e.name == "README.md"));
}

#[test]
fn ar10_remote_output_matches_local() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["archive", "--output=local.zip", "HEAD"], repo.path()),
        "local zip",
    );
    assert_cli_success(
        &run_libra_command(
            &["archive", "--remote=.", "--output=d4.zip", "HEAD"],
            repo.path(),
        ),
        "remote zip",
    );
    assert_eq!(
        read_bytes(&repo.path().join("d4.zip")),
        read_bytes(&repo.path().join("local.zip")),
        "--remote=. output must match local bytes identically"
    );
}

#[test]
fn ar10_remote_stdout_matches_local() {
    let repo = create_archive_test_repo();
    let local = run_libra_command(&["archive", "HEAD"], repo.path());
    let remote = run_libra_command(&["archive", "--remote=.", "HEAD"], repo.path());
    assert_cli_success(&local, "local stdout");
    assert_cli_success(&remote, "remote stdout");
    assert_eq!(remote.stdout, local.stdout);
}

#[test]
fn ar10_remote_explicit_tar() {
    let repo = create_archive_test_repo();
    let local = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    let remote = run_libra_command(
        &["archive", "--remote=.", "--format=tar", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&local, "local tar");
    assert_cli_success(&remote, "remote tar");
    assert_eq!(remote.stdout, local.stdout);
}

#[test]
fn ar10_nonlocal_remote_rejected() {
    let repo = create_archive_test_repo();
    // HTTP(S) does not support upload-archive in Git either -> Unsupported (128).
    let http = run_libra_command(
        &["archive", "--remote=https://example.com/repo.git", "HEAD"],
        repo.path(),
    );
    assert_eq!(http.status.code(), Some(128));
    let (_, report) = parse_cli_error_stderr(&http.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");

    // Missing/unconfigured local remotes fail closed with exit 128 (`LBR-CLI-003`).
    for remote in ["origin", "../other"] {
        let out = run_libra_command(
            &["archive", &format!("--remote={remote}"), "HEAD"],
            repo.path(),
        );
        assert_eq!(out.status.code(), Some(128));
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003");
    }
}

#[test]
fn ar10_remote_add_file_rejected() {
    let repo = create_archive_test_repo();
    fs::write(repo.path().join("extra.txt"), "x\n").unwrap();
    let out = run_libra_command(
        &["archive", "--remote=.", "--add-file=extra.txt", "HEAD"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar10_remote_add_virtual_file_rejected() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &[
            "archive",
            "--remote=.",
            "--add-virtual-file=v.txt:hello",
            "HEAD",
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar10_remote_requires_value() {
    let repo = create_archive_test_repo();
    let missing = run_libra_command(&["archive", "--remote"], repo.path());
    assert_eq!(missing.status.code(), Some(129));

    let empty = run_libra_command(&["archive", "--remote=", "HEAD"], repo.path());
    assert_eq!(empty.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&empty.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

fn create_unreachable_commit_and_tree(repo: &Path) -> (String, String) {
    let blob_out = run_libra_command_with_stdin(
        &["hash-object", "-t", "blob", "-w", "--stdin"],
        repo,
        "orphan secret\n",
    );
    assert_cli_success(&blob_out, "hash-object orphan blob");
    let blob_oid = String::from_utf8(blob_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    let blob_raw = hex::decode(&blob_oid).unwrap();

    let mut raw_tree = Vec::new();
    raw_tree.extend_from_slice(b"100644 orphan.txt\0");
    raw_tree.extend_from_slice(&blob_raw);
    let tmp_tree = repo.join(".orphan_tree_fixture");
    fs::write(&tmp_tree, &raw_tree).unwrap();
    let tree_out = run_libra_command(
        &[
            "hash-object",
            "-t",
            "tree",
            "-w",
            tmp_tree.to_str().unwrap(),
        ],
        repo,
    );
    fs::remove_file(&tmp_tree).unwrap();
    assert_cli_success(&tree_out, "hash-object orphan tree");
    let orphan_tree = String::from_utf8(tree_out.stdout)
        .unwrap()
        .trim()
        .to_string();

    let commit_out = run_libra_command(&["commit-tree", &orphan_tree, "-m", "orphan commit"], repo);
    assert_cli_success(&commit_out, "commit-tree orphan");
    let orphan_commit = String::from_utf8(commit_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    (orphan_commit, orphan_tree)
}

#[test]
fn ar10_remote_rejects_unreachable_by_default() {
    let repo = create_archive_test_repo();
    let (orphan_commit, orphan_tree) = create_unreachable_commit_and_tree(repo.path());

    for target in [&orphan_commit, &orphan_tree] {
        let out = run_libra_command(&["archive", "--remote=.", target], repo.path());
        assert!(
            !out.status.success(),
            "--remote=. must reject unreachable OID {target} by default"
        );
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003");
    }
}

#[test]
fn ar10_remote_allows_unreachable_when_configured() {
    let repo = create_archive_test_repo();
    let (orphan_commit, orphan_tree) = create_unreachable_commit_and_tree(repo.path());
    assert_cli_success(
        &run_libra_command(
            &["config", "uploadarchive.allowUnreachable", "true"],
            repo.path(),
        ),
        "set uploadarchive.allowUnreachable=true",
    );

    for target in [&orphan_commit, &orphan_tree] {
        let out = run_libra_command(&["archive", "--remote=.", target], repo.path());
        assert_cli_success(&out, "remote allows unreachable when configured");
        let entries = parse_tar_entries_detailed(&out.stdout);
        assert!(entries.iter().any(|e| e.path_bytes == b"orphan.txt"));
    }
}

#[test]
fn ar10_remote_allows_unreachable_case_insensitive() {
    let repo = create_archive_test_repo();
    let (orphan_commit, _) = create_unreachable_commit_and_tree(repo.path());
    assert_cli_success(
        &run_libra_command(
            &["config", "uploadarchive.allowunreachable", "true"],
            repo.path(),
        ),
        "set lowercase uploadarchive.allowunreachable=true",
    );

    let out = run_libra_command(&["archive", "--remote=.", &orphan_commit], repo.path());
    assert_cli_success(&out, "remote allows unreachable with lowercase config key");
    let entries = parse_tar_entries_detailed(&out.stdout);
    assert!(entries.iter().any(|e| e.path_bytes == b"orphan.txt"));
}

#[test]
fn ar10_remote_non_commit_single_sampled_now() {
    let repo = create_archive_test_repo();
    let tree_oid = rev_parse(repo.path(), "HEAD^{tree}");
    // Provide a 2-element timestamp sequence: if `now` were sampled more than
    // once inside a single invocation, later entries or shadow paths would pick
    // up 1700000999 instead of 1700000123.
    let env = [("LIBRA_TEST_ARCHIVE_NOW_EPOCH", "1700000123,1700000999")];

    for target in [tree_oid.as_str(), "HEAD:src"] {
        let local =
            run_libra_command_with_env(&["archive", "--format=tar", target], repo.path(), &env);
        let remote = run_libra_command_with_env(
            &["archive", "--remote=.", "--format=tar", target],
            repo.path(),
            &env,
        );
        assert_cli_success(&local, "local non-commit with injected clock");
        assert_cli_success(&remote, "remote non-commit with injected clock");
        assert_eq!(
            remote.stdout, local.stdout,
            "local and --remote=. non-commit tar bytes must be identical for single-sampled now"
        );
        let entries = parse_tar_entries_detailed(&remote.stdout);
        assert!(!entries.is_empty());
        for entry in &entries {
            assert_eq!(
                entry.mtime, 1_700_000_123,
                "every entry must carry the single-sampled now (1700000123), not a second sample"
            );
        }
    }
}

#[test]
fn ar08_remote_list_extra_parameter_fails() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--remote=.", "--list", "blah"], repo.path());
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn ar18_remote_list_end_of_options() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(
        &["archive", "--remote=.", "--list", "--end-of-options"],
        repo.path(),
    );
    assert_cli_success(&out, "--remote=. --list --end-of-options");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );
}

// ── AR-09: Built-in format list & format alias regressions ───────────────────

#[test]
fn ar09_tar_bz2_alias_regression() {
    let repo = create_archive_test_repo();
    let plain = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    let bz2 = run_libra_command(&["archive", "--format=tar.bz2", "HEAD"], repo.path());
    assert_cli_success(&plain, "plain tar");
    assert_cli_success(&bz2, "--format=tar.bz2");
    assert!(is_bzip2(&bz2.stdout));
    assert_eq!(decompress_bz2(&bz2.stdout), plain.stdout);
}

#[test]
fn ar09_tgz_alias_writes_gzip() {
    let repo = create_archive_test_repo();
    let plain = run_libra_command(&["archive", "--format=tar", "HEAD"], repo.path());
    let tgz = run_libra_command(&["archive", "--format=tgz", "HEAD"], repo.path());
    assert_cli_success(&plain, "plain tar");
    assert_cli_success(&tgz, "--format=tgz");
    assert!(is_gzip(&tgz.stdout));
    assert_eq!(decompress_gz(&tgz.stdout), plain.stdout);
}

// ── AR-19 / AR-20: Local & remote tar filter projection & DB isolation ───────

#[test]
fn ar19_nested_filter_listed() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.tar.foo.command", "cat"], repo.path()),
        "set tar.tar.foo.command",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "archive --list nested filter");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.iter().filter(|&&l| l == "tar.foo").count(), 1);
}

#[test]
fn ar19_top_level_filter_listed() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.command", "cat"], repo.path()),
        "set tar.bar.command",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "archive --list top-level filter");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.iter().filter(|&&l| l == "bar").count(), 1);
}

#[test]
fn ar19_duplicate_filter_listed_once() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "--add", "tar.bar.command", "cat"], repo.path()),
        "add first tar.bar.command",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "--add", "tar.bar.command", "gzip -cn"],
            repo.path(),
        ),
        "add duplicate tar.bar.command",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "archive --list duplicate filter");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.iter().filter(|&&l| l == "bar").count(), 1);
}

#[test]
fn ar19_filter_subsection_case_preserved() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "--add", "tar.Foo.command", "cat"], repo.path()),
        "add tar.Foo.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--add", "tar.foo.command", "cat"], repo.path()),
        "add tar.foo.command",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "archive --list case-preserved filters");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(
        lines.contains(&"Foo"),
        "must preserve uppercase Foo: {lines:?}"
    );
    assert!(
        lines.contains(&"foo"),
        "must preserve lowercase foo: {lines:?}"
    );
}

#[test]
fn ar19_remote_without_command_omitted() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.orphan.remote", "true"], repo.path()),
        "set tar.orphan.remote=true without command",
    );
    let local = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&local, "local --list");
    assert_eq!(
        String::from_utf8_lossy(&local.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );

    let remote = run_libra_command(&["archive", "--remote=.", "--list"], repo.path());
    assert_cli_success(&remote, "remote --list");
    assert_eq!(
        String::from_utf8_lossy(&remote.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );
}

#[test]
fn ar19_invalid_remote_bool_fails() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.bad.command", "cat"], repo.path()),
        "set tar.bad.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.bad.remote", "not-a-bool"], repo.path()),
        "set invalid tar.bad.remote",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert!(!out.status.success(), "invalid tar.*.remote bool must fail");
    assert!(out.stdout.is_empty(), "must produce no partial stdout");
}

#[test]
fn ar19_missing_filter_command_fails() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.empty.command", ""], repo.path()),
        "set empty tar.empty.command",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert!(
        !out.status.success(),
        "empty/missing tar.*.command must fail"
    );
    assert!(out.stdout.is_empty(), "must produce no partial stdout");
}

#[test]
fn ar19_config_read_failure_no_partial_list() {
    let repo = create_archive_test_repo();
    let db_path = repo_storage_db_path(&repo.path().join(".libra"));
    // Corrupt the repository database bytes so strictly read-only config read fails.
    fs::write(&db_path, b"corrupted-not-a-valid-database").expect("corrupt repo db");

    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert!(
        !out.status.success(),
        "corrupt repository config must fail closed"
    );
    assert!(
        out.stdout.is_empty(),
        "config read failure must emit zero partial stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn ar20_remote_enabled_filter_listed() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.command", "cat"], repo.path()),
        "set tar.bar.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.remote", "true"], repo.path()),
        "set tar.bar.remote=true",
    );
    let out = run_libra_command(&["archive", "--remote=.", "--list"], repo.path());
    assert_cli_success(&out, "remote --list");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(
        lines.contains(&"bar"),
        "remote=true filter must be listed: {lines:?}"
    );
}

#[test]
fn ar20_non_remote_filter_omitted() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.tar.foo.command", "cat"], repo.path()),
        "set tar.tar.foo.command",
    );
    let out = run_libra_command(&["archive", "--remote=.", "--list"], repo.path());
    assert_cli_success(&out, "remote --list");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(
        !lines.contains(&"tar.foo"),
        "filter without remote=true must be omitted from remote list: {lines:?}"
    );
}

#[test]
fn ar20_remote_false_filter_omitted() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.command", "cat"], repo.path()),
        "set tar.bar.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.remote", "false"], repo.path()),
        "set tar.bar.remote=false",
    );
    let out = run_libra_command(&["archive", "--remote=.", "--list"], repo.path());
    assert_cli_success(&out, "remote --list");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(
        !lines.contains(&"bar"),
        "remote=false filter must be omitted from remote list: {lines:?}"
    );
}

#[test]
fn ar20_local_list_includes_remote_true_filter() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.command", "cat"], repo.path()),
        "set tar.bar.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.remote", "true"], repo.path()),
        "set tar.bar.remote=true",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "local --list");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(lines.contains(&"bar"));
}

#[test]
fn ar20_local_list_includes_remote_false_filter() {
    let repo = create_archive_test_repo();
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.command", "cat"], repo.path()),
        "set tar.bar.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.bar.remote", "false"], repo.path()),
        "set tar.bar.remote=false",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "local --list");
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert!(lines.contains(&"bar"));
}

#[test]
fn ar20_remote_builtin_list() {
    let repo = create_archive_test_repo();
    let out = run_libra_command(&["archive", "--remote=.", "--list"], repo.path());
    assert_cli_success(&out, "remote --list builtin");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "tar\ntgz\ntar.gz\nzip\n"
    );
}

#[test]
fn ar20_local_list_does_not_execute_filter() {
    let repo = create_archive_test_repo();
    let marker = repo.path().join("filter-executed-local");
    let cmd = format!("touch {}", marker.display());
    assert_cli_success(
        &run_libra_command(&["config", "tar.evil.command", &cmd], repo.path()),
        "set tar.evil.command",
    );
    let out = run_libra_command(&["archive", "--list"], repo.path());
    assert_cli_success(&out, "local --list with sentinel command");
    assert!(
        !marker.exists(),
        "local --list must NEVER execute configured filter command"
    );
}

#[test]
fn ar20_remote_list_does_not_execute_filter() {
    let repo = create_archive_test_repo();
    let marker = repo.path().join("filter-executed-remote");
    let cmd = format!("touch {}", marker.display());
    assert_cli_success(
        &run_libra_command(&["config", "tar.evil.command", &cmd], repo.path()),
        "set tar.evil.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.evil.remote", "true"], repo.path()),
        "set tar.evil.remote=true",
    );
    let out = run_libra_command(&["archive", "--remote=.", "--list"], repo.path());
    assert_cli_success(&out, "remote --list with sentinel command");
    assert!(
        !marker.exists(),
        "remote --list must NEVER execute configured filter command"
    );
}

struct IsolatedConfigScopesFixture {
    _root: tempfile::TempDir,
    repo_dir: PathBuf,
    home_dir: PathBuf,
    xdg_dir: PathBuf,
    global_dir: PathBuf,
    global_db: PathBuf,
    system_dir: PathBuf,
    system_db: PathBuf,
}

impl IsolatedConfigScopesFixture {
    fn new() -> Self {
        let root = tempdir().expect("create isolated config scopes root");
        let repo_dir = root.path().join("repo");
        let home_dir = root.path().join("home");
        let xdg_dir = root.path().join("xdg");
        let global_dir = root.path().join("global");
        let system_dir = root.path().join("system");
        for dir in [&repo_dir, &home_dir, &xdg_dir, &global_dir, &system_dir] {
            fs::create_dir_all(dir).expect("create isolated scope dir");
        }
        let global_db = global_dir.join("config.db");
        let system_db = system_dir.join("config.db");

        let fixture = Self {
            _root: root,
            repo_dir,
            home_dir,
            xdg_dir,
            global_dir,
            global_db,
            system_dir,
            system_db,
        };

        assert_cli_success(&fixture.run(&["init"]), "init isolated repo");
        assert_cli_success(
            &fixture.run(&["config", "tar.localonly.command", "cat"]),
            "seed local filter",
        );
        assert_cli_success(
            &fixture.run(&["config", "--global", "user.name", "GlobalAlice"]),
            "seed global config",
        );
        assert_cli_success(
            &fixture.run(&["config", "--global", "tar.globalonly.command", "cat"]),
            "seed global filter",
        );
        assert_cli_success(
            &fixture.run(&["config", "--system", "user.name", "SystemBob"]),
            "seed system config",
        );
        assert_cli_success(
            &fixture.run(&["config", "--system", "tar.systemonly.command", "cat"]),
            "seed system filter",
        );
        fixture
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(&self.repo_dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("XDG_CONFIG_HOME", &self.xdg_dir)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env(LIBRA_TEST_ENV, "1")
            // Private HOME must be set after the dynamic `LIBRA_TEST_ENV` key.
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir);
        command.output().expect("execute isolated libra binary")
    }

    fn snapshot_scope(
        scope_dir: &Path,
        role: libra::internal::db::DatabaseRole,
    ) -> (
        Vec<libra::storage::SchemaVersionReceipt>,
        Vec<(String, String, bool)>,
    ) {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let store = libra::storage::config_store::open_config_scope_read_only(scope_dir, role)
                .await
                .expect("open isolated config scope read-only");
            let receipts = store
                .list_schema_receipts()
                .await
                .expect("read schema receipts");
            let mut entries: Vec<(String, String, bool)> = store
                .list_all()
                .await
                .expect("read config entries")
                .into_iter()
                .map(|e| (e.key, e.value, e.encrypted))
                .collect();
            entries.sort();
            (receipts, entries)
        })
    }
}

#[test]
fn ar19_global_config_schema_receipt_unchanged() {
    let fixture = IsolatedConfigScopesFixture::new();
    let (receipts_before, _) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.global_dir,
        libra::internal::db::DatabaseRole::GlobalConfig,
    );
    let out = fixture.run(&["archive", "--list"]);
    assert_cli_success(&out, "archive --list isolated global");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("localonly\n"));
    assert!(
        stdout.contains("globalonly\n"),
        "GAW-03 DEFER-AR-14: archive --list must cascade global tar.* filters read-only; stdout={stdout:?}"
    );

    let (receipts_after, _) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.global_dir,
        libra::internal::db::DatabaseRole::GlobalConfig,
    );
    assert_eq!(receipts_after, receipts_before);
}

#[test]
fn ar19_global_config_values_unchanged() {
    let fixture = IsolatedConfigScopesFixture::new();
    let (_, values_before) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.global_dir,
        libra::internal::db::DatabaseRole::GlobalConfig,
    );
    assert_cli_success(&fixture.run(&["archive", "--list"]), "local --list");
    assert_cli_success(
        &fixture.run(&["archive", "--remote=.", "--list"]),
        "remote --list",
    );
    let (_, values_after) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.global_dir,
        libra::internal::db::DatabaseRole::GlobalConfig,
    );
    assert_eq!(values_after, values_before);
}

#[test]
fn ar19_system_config_schema_receipt_unchanged() {
    let fixture = IsolatedConfigScopesFixture::new();
    let (receipts_before, _) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.system_dir,
        libra::internal::db::DatabaseRole::SystemConfig,
    );
    let out = fixture.run(&["archive", "--list"]);
    assert_cli_success(&out, "archive --list isolated system");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("systemonly\n"),
        "GAW-03 DEFER-AR-14: archive --list must cascade system tar.* filters read-only; stdout={stdout:?}"
    );

    let (receipts_after, _) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.system_dir,
        libra::internal::db::DatabaseRole::SystemConfig,
    );
    assert_eq!(receipts_after, receipts_before);
}

#[test]
fn ar19_system_config_values_unchanged() {
    let fixture = IsolatedConfigScopesFixture::new();
    let (_, values_before) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.system_dir,
        libra::internal::db::DatabaseRole::SystemConfig,
    );
    assert_cli_success(&fixture.run(&["archive", "--list"]), "local --list");
    assert_cli_success(
        &fixture.run(&["archive", "--remote=.", "--list"]),
        "remote --list",
    );
    let (_, values_after) = IsolatedConfigScopesFixture::snapshot_scope(
        &fixture.system_dir,
        libra::internal::db::DatabaseRole::SystemConfig,
    );
    assert_eq!(values_after, values_before);
}

// ── Security hardening: FIFO / symlink / atomic output ───────────────────────

#[cfg(unix)]
#[test]
fn archive_security_add_file_rejects_fifo_and_symlink() {
    let repo = create_archive_test_repo();
    let out_file = repo.path().join("blocked.tar");

    // 1. Symlink to a regular file must be rejected fail-closed (`O_NOFOLLOW`).
    fs::write(repo.path().join("real.txt"), "real\n").unwrap();
    std::os::unix::fs::symlink(repo.path().join("real.txt"), repo.path().join("link.txt"))
        .expect("create symlink");
    let sym_out = run_libra_command(
        &[
            "archive",
            "-o",
            out_file.to_str().unwrap(),
            "--add-file=link.txt",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(
        !sym_out.status.success(),
        "--add-file symlink must be rejected"
    );
    let (_, report) = parse_cli_error_stderr(&sym_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(!out_file.exists());

    // 2. FIFO must be rejected immediately without blocking (`O_NONBLOCK` + `S_ISREG`).
    let fifo_path = repo.path().join("pipe.fifo");
    let mkfifo = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo.success());
    let fifo_out = run_libra_command(
        &[
            "archive",
            "-o",
            out_file.to_str().unwrap(),
            "--add-file=pipe.fifo",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(
        !fifo_out.status.success(),
        "--add-file FIFO must be rejected"
    );
    let (_, report) = parse_cli_error_stderr(&fifo_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(!out_file.exists());
}

#[cfg(unix)]
#[test]
fn archive_security_output_rejects_symlink_and_preserves_existing_on_failure() {
    let repo = create_archive_test_repo();

    // 1. Existing symlink target must be refused without clobbering its target.
    let victim = repo.path().join("victim.txt");
    fs::write(&victim, b"precious original bytes").unwrap();
    let sym_out_path = repo.path().join("out-link.tar");
    std::os::unix::fs::symlink(&victim, &sym_out_path).expect("create output symlink");

    let out = run_libra_command(
        &["archive", "-o", sym_out_path.to_str().unwrap(), "HEAD"],
        repo.path(),
    );
    assert!(!out.status.success(), "-o symlink must be rejected");
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert_eq!(
        fs::read(&victim).unwrap(),
        b"precious original bytes",
        "symlink target must remain intact"
    );

    // 2. Existing regular file must NOT be corrupted when archive creation fails.
    let existing = repo.path().join("existing.zip");
    fs::write(&existing, b"keep-me-intact").unwrap();
    let fail = run_libra_command(
        &[
            "archive",
            "-o",
            existing.to_str().unwrap(),
            "HEAD",
            "no-such-path",
        ],
        repo.path(),
    );
    assert!(!fail.status.success());
    assert_eq!(
        fs::read(&existing).unwrap(),
        b"keep-me-intact",
        "existing output file must not be corrupted on failure"
    );
}

#[cfg(unix)]
#[test]
fn archive_security_add_file_rejects_symlinked_parent_directory() {
    let repo = create_archive_test_repo();
    let outside = tempdir().expect("create external secret directory");
    fs::write(outside.path().join("secret.txt"), b"outside secret data\n")
        .expect("write external secret");

    let out_file = repo.path().join("blocked-parent.tar");

    // 1. Top-level symlinked directory pointing outside the repository.
    std::os::unix::fs::symlink(outside.path(), repo.path().join("link"))
        .expect("create top-level directory symlink");
    let top_out = run_libra_command(
        &[
            "archive",
            "-o",
            out_file.to_str().unwrap(),
            "--add-file=link/secret.txt",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(
        !top_out.status.success(),
        "--add-file through symlinked parent directory must fail"
    );
    assert_eq!(top_out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&top_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        !out_file.exists(),
        "rejected --add-file must not write archive"
    );

    // Also verify stdout mode emits zero archive bytes (never leaks secret).
    let stdout_out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--add-file=link/secret.txt",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(!stdout_out.status.success());
    assert!(
        stdout_out.stdout.is_empty(),
        "rejected symlinked parent must emit no archive bytes to stdout"
    );

    // 2. Nested intermediate symlinked directory pointing outside the repository.
    fs::create_dir_all(repo.path().join("sub")).expect("create nested dir");
    std::os::unix::fs::symlink(outside.path(), repo.path().join("sub/escape"))
        .expect("create nested directory symlink");
    let nested_out = run_libra_command(
        &[
            "archive",
            "-o",
            out_file.to_str().unwrap(),
            "--add-file=sub/escape/secret.txt",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(
        !nested_out.status.success(),
        "--add-file through nested symlinked parent directory must fail"
    );
    assert_eq!(nested_out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&nested_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(!out_file.exists());

    // 3. Symlinked directory pointing inside the repository must also fail closed.
    std::os::unix::fs::symlink(repo.path().join("src"), repo.path().join("src-link"))
        .expect("create in-repo directory symlink");
    let in_repo_out = run_libra_command(
        &[
            "archive",
            "-o",
            out_file.to_str().unwrap(),
            "--add-file=src-link/main.rs",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(
        !in_repo_out.status.success(),
        "--add-file through in-repo symlinked parent directory must fail"
    );
    assert_eq!(in_repo_out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&in_repo_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(!out_file.exists());
}

#[test]
fn archive_security_add_file_rejects_case_variant_libra_paths() {
    let repo = create_archive_test_repo();
    let out_file = repo.path().join("case-leak.tar");

    // On case-sensitive filesystems we can also materialize a `.LIBRA` directory;
    // on case-insensitive filesystems `.LIBRA` aliases `.libra` directly. In both
    // cases validation must reject before any open so no repository metadata leaks.
    let probe_upper = repo.path().join(".LIBRA");
    if !probe_upper.exists() {
        fs::create_dir_all(&probe_upper).expect("create .LIBRA probe dir");
        fs::write(probe_upper.join("secret.txt"), "top-secret-meta\n")
            .expect("write .LIBRA probe file");
    }

    for candidate in [
        ".LIBRA/config",
        ".Libra/libra.db",
        ".LIBRA/secret.txt",
        "sub/.LiBrA/secret.txt",
    ] {
        let out = run_libra_command(
            &[
                "archive",
                "-o",
                out_file.to_str().unwrap(),
                &format!("--add-file={candidate}"),
                "HEAD",
            ],
            repo.path(),
        );
        assert!(
            !out.status.success(),
            "--add-file={candidate} must be rejected"
        );
        assert_eq!(out.status.code(), Some(129));
        assert!(out.stdout.is_empty());
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert!(
            !out_file.exists(),
            "rejected --add-file={candidate} must not write archive"
        );
    }

    // Virtual files targeting ASCII case variants of `.libra` are also rejected.
    let virt_out = run_libra_command(
        &[
            "archive",
            "--format=tar",
            "--add-virtual-file=.LIBRA/injected:payload",
            "HEAD",
        ],
        repo.path(),
    );
    assert!(!virt_out.status.success());
    assert_eq!(virt_out.status.code(), Some(129));
    assert!(virt_out.stdout.is_empty());
    let (_, report) = parse_cli_error_stderr(&virt_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn archive_security_output_rejects_repository_storage() {
    let repo = create_archive_test_repo();
    let index_path = repo.path().join(".libra/index");
    let orig_index = fs::read(&index_path).expect("read original .libra/index");

    // 1. Direct path inside `.libra` and ASCII case variant `.LIBRA` must fail closed.
    for target in [".libra/index", ".LIBRA/index", ".libra/new-archive.tar"] {
        let out = run_libra_command(&["archive", "-o", target, "HEAD"], repo.path());
        assert!(!out.status.success(), "-o {target} must be rejected");
        assert_eq!(out.status.code(), Some(129));
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }

    // 2. Symlinked parent directory pointing into `.libra` must also be rejected.
    #[cfg(unix)]
    {
        let sneak = repo.path().join("sneak");
        std::os::unix::fs::symlink(repo.path().join(".libra"), &sneak)
            .expect("create symlink to .libra");
        let out = run_libra_command(&["archive", "-o", "sneak/index", "HEAD"], repo.path());
        assert!(!out.status.success(), "-o sneak/index must be rejected");
        assert_eq!(out.status.code(), Some(129));
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }

    assert_eq!(
        fs::read(&index_path).expect("re-read .libra/index"),
        orig_index,
        ".libra/index must remain byte-for-byte untouched"
    );
}

#[cfg(unix)]
#[test]
fn archive_security_output_preserves_private_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let repo = create_archive_test_repo();
    for expected_mode in [0o600_u32, 0o640_u32] {
        let target = repo.path().join(format!("out-{expected_mode:o}.tar"));
        fs::write(&target, b"existing-private-content").expect("seed target");
        fs::set_permissions(&target, fs::Permissions::from_mode(expected_mode))
            .expect("set initial mode");

        let out = run_libra_command(
            &["archive", "-o", target.to_str().unwrap(), "HEAD"],
            repo.path(),
        );
        assert_cli_success(&out, "overwrite existing private archive file");

        let actual_mode = fs::symlink_metadata(&target)
            .expect("stat output file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            actual_mode, expected_mode,
            "overwriting file with mode {expected_mode:o} must preserve its permissions"
        );
        let entries = parse_tar_entries_detailed(&fs::read(&target).expect("read archive"));
        assert!(!entries.is_empty());
    }
}

#[test]
fn archive_security_rejects_reserved_libra_tree_entries_and_prefix() {
    let repo = create_archive_test_repo();

    // 1. A crafted tree containing a `.libra` (or `.LIBRA`) entry must fail closed.
    let blob_out = run_libra_command_with_stdin(
        &["hash-object", "-t", "blob", "-w", "--stdin"],
        repo.path(),
        "poison\n",
    );
    assert_cli_success(&blob_out, "hash-object poison blob");
    let blob_oid = String::from_utf8(blob_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    let blob_raw = hex::decode(&blob_oid).unwrap();

    for reserved_name in [".libra", ".LIBRA"] {
        let mut raw_tree = Vec::new();
        raw_tree.extend_from_slice(format!("100644 {reserved_name}\0").as_bytes());
        raw_tree.extend_from_slice(&blob_raw);
        let tmp_tree = repo.path().join(".reserved_tree_fixture");
        fs::write(&tmp_tree, &raw_tree).unwrap();
        let tree_out = run_libra_command(
            &[
                "hash-object",
                "-t",
                "tree",
                "-w",
                tmp_tree.to_str().unwrap(),
            ],
            repo.path(),
        );
        fs::remove_file(&tmp_tree).unwrap();
        assert_cli_success(&tree_out, "hash-object reserved tree");
        let bad_tree = String::from_utf8(tree_out.stdout)
            .unwrap()
            .trim()
            .to_string();

        let out = run_libra_command(&["archive", "--format=tar", &bad_tree], repo.path());
        assert!(
            !out.status.success(),
            "archive of tree containing '{reserved_name}' must fail closed"
        );
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002");
    }

    // 2. `--prefix=.libra/` must also be rejected.
    let out = run_libra_command(&["archive", "--prefix=.libra/", "HEAD"], repo.path());
    assert!(!out.status.success(), "--prefix=.libra/ must be rejected");
    assert_eq!(out.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn archive_mtime_overflow_relative_date_returns_usage_error_without_panicking() {
    let repo = create_archive_test_repo();
    for overflow in [
        "9223372036854775807 weeks ago",
        "-9223372036854775808 weeks ago",
        "9223372036854775807 years ago",
    ] {
        let out = run_libra_command(
            &["archive", &format!("--mtime={overflow}"), "HEAD"],
            repo.path(),
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "--mtime='{overflow}' must return CLI usage exit 129 without panicking; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }
}

// ── GAW-03 / PLM-01 AC3: Full archive parity tests ───────────────────────────

#[test]
fn gaw03_tc0146_bare_repo_attr_pathspec_with_info_and_tree_attributes() {
    let root = tempdir().expect("tempdir");
    let work = root.path().join("work");
    let bare = root.path().join("bare.git");
    let outside = root.path().join("outside");
    fs::create_dir_all(&work).expect("mkdir work");
    fs::create_dir_all(&outside).expect("mkdir outside");

    assert_cli_success(&run_libra_command(&["init"], &work), "init work");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test"], &work),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], &work),
        "user.email",
    );
    fs::create_dir_all(work.join("a")).expect("mkdir a");
    fs::create_dir_all(work.join("b")).expect("mkdir b");
    fs::write(work.join("a/a"), "alpha\n").expect("write a/a");
    fs::write(work.join("a/b"), "beta\n").expect("write a/b");
    fs::write(work.join("b/b"), "gamma\n").expect("write b/b");
    fs::write(
        work.join(".gitattributes"),
        "b/b role=keep -skip\na/b skip\n",
    )
    .expect("write .gitattributes");
    assert_cli_success(&run_libra_command(&["add", "."], &work), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &work),
        "commit",
    );

    // Clone into a bare Libra repository (no working tree!).
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --bare",
    );
    fs::create_dir_all(bare.join("info")).expect("mkdir bare/info");
    fs::write(bare.join("info/attributes"), "a files_named_a\n").expect("write info/attributes");

    // TC-0146: run `--git-dir=bare.git archive -v HEAD ':(attr:files_named_a)'`
    // from an unrelated directory outside the bare repo.
    let out = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "archive",
            "-v",
            "HEAD",
            ":(attr:files_named_a)",
        ],
        &outside,
    );
    assert_cli_success(&out, "bare repo :(attr:files_named_a)");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "a/\na/a\n",
        "TC-0146 stderr must list a/ and a/a"
    );
    let entries = parse_tar_entries_detailed(&out.stdout);
    let paths: Vec<String> = entries
        .iter()
        .map(|e| String::from_utf8_lossy(&e.path_bytes).into_owned())
        .collect();
    assert!(paths.iter().any(|p| p == "a/a"), "missing a/a: {paths:?}");
    assert!(
        !paths.iter().any(|p| p == "a/b" || p == "b/b"),
        "must exclude non-matching files: {paths:?}"
    );

    // Also verify `attr=val`, `-attr`, and `!attr` against committed tree `.gitattributes`.
    let val_out = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "archive",
            "-v",
            "HEAD",
            ":(attr:role=keep -skip !files_named_a)",
        ],
        &outside,
    );
    assert_cli_success(&val_out, "bare repo :(attr:role=keep -skip !files_named_a)");
    assert_eq!(String::from_utf8_lossy(&val_out.stderr), "b/\nb/b\n");
}

#[cfg(unix)]
#[test]
fn gaw03_tc0151_tc0152_cascaded_tar_filters_and_custom_command_execution() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = IsolatedConfigScopesFixture::new();
    // Commit a file in fixture.repo_dir so HEAD exists.
    assert_cli_success(
        &fixture.run(&["config", "user.name", "FilterTester"]),
        "user.name",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.email", "filter@example.com"]),
        "user.email",
    );
    fs::write(fixture.repo_dir.join("hello.txt"), "hello custom filter\n").expect("write hello");
    assert_cli_success(&fixture.run(&["add", "hello.txt"]), "add");
    assert_cli_success(
        &fixture.run(&["commit", "-m", "initial", "--no-verify"]),
        "commit",
    );

    // Create a deterministic custom filter script that prepends `CUSTOM(<args>):` to tar stdin.
    let filter_script = fixture._root.path().join("custom-filter.sh");
    fs::write(
        &filter_script,
        "#!/bin/sh\nprintf 'CUSTOM(%s):' \"$*\"\ncat\n",
    )
    .expect("write filter script");
    fs::set_permissions(&filter_script, fs::Permissions::from_mode(0o755)).expect("chmod");

    // Configure global filter (remote-enabled) and local filter (not remote-enabled).
    assert_cli_success(
        &fixture.run(&[
            "config",
            "--global",
            "tar.mywrap.command",
            filter_script.to_str().unwrap(),
        ]),
        "set global tar.mywrap.command",
    );
    assert_cli_success(
        &fixture.run(&["config", "--global", "tar.mywrap.remote", "true"]),
        "set global tar.mywrap.remote=true",
    );
    assert_cli_success(
        &fixture.run(&[
            "config",
            "tar.localwrap.command",
            filter_script.to_str().unwrap(),
        ]),
        "set local tar.localwrap.command",
    );

    // 1. `--list` shows system, global, and local filters; `--remote=. --list` shows only remote=true.
    let local_list = fixture.run(&["archive", "--list"]);
    assert_cli_success(&local_list, "local --list");
    let local_lines: Vec<&str> = std::str::from_utf8(&local_list.stdout)
        .unwrap()
        .lines()
        .collect();
    assert!(local_lines.contains(&"systemonly"));
    assert!(local_lines.contains(&"globalonly"));
    assert!(local_lines.contains(&"mywrap"));
    assert!(local_lines.contains(&"localwrap"));

    let remote_list = fixture.run(&["archive", "--remote=.", "--list"]);
    assert_cli_success(&remote_list, "remote --list");
    let remote_lines: Vec<&str> = std::str::from_utf8(&remote_list.stdout)
        .unwrap()
        .lines()
        .collect();
    assert!(remote_lines.contains(&"mywrap"));
    assert!(!remote_lines.contains(&"localwrap"));

    // 2. Execute `--format=mywrap -5` and verify prefix + valid tar payload after prefix.
    let wrapped = fixture.run(&["archive", "--format=mywrap", "-5", "HEAD"]);
    assert_cli_success(&wrapped, "custom filter --format=mywrap -5");
    assert!(
        wrapped.stdout.starts_with(b"CUSTOM(-5):"),
        "expected CUSTOM(-5): prefix, got {:?}",
        &wrapped.stdout[..wrapped.stdout.len().min(32)]
    );
    let inner_tar = &wrapped.stdout[b"CUSTOM(-5):".len()..];
    let entries = parse_tar_entries_detailed(inner_tar);
    assert!(entries.iter().any(|e| e.path_bytes == b"hello.txt"));

    // 3. Auto-detect custom filter from `-o out.localwrap`.
    let out_file = fixture.repo_dir.join("out.localwrap");
    let auto_out = fixture.run(&["archive", "-o", out_file.to_str().unwrap(), "HEAD"]);
    assert_cli_success(&auto_out, "-o out.localwrap");
    let file_bytes = fs::read(&out_file).expect("read out.localwrap");
    assert!(file_bytes.starts_with(b"CUSTOM():"));

    // 4. Remote execution succeeds for `remote=true` filter and fails closed for non-remote filter.
    let remote_ok = fixture.run(&["archive", "--remote=.", "--format=mywrap", "HEAD"]);
    assert_cli_success(&remote_ok, "--remote=. --format=mywrap");
    assert!(remote_ok.stdout.starts_with(b"CUSTOM():"));

    let remote_denied = fixture.run(&["archive", "--remote=.", "--format=localwrap", "HEAD"]);
    assert_eq!(
        remote_denied.status.code(),
        Some(128),
        "non-remote custom filter must fail under --remote"
    );
}

#[cfg(unix)]
#[test]
fn gaw03_non_dot_remote_local_named_remote_and_exec_pkt_line() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("tempdir");
    let upstream = root.path().join("upstream");
    let client = root.path().join("client");
    fs::create_dir_all(&upstream).expect("mkdir upstream");
    fs::create_dir_all(&client).expect("mkdir client");

    assert_cli_success(&run_libra_command(&["init"], &upstream), "init upstream");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Up"], &upstream),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "up@example.com"], &upstream),
        "user.email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.upfmt.command", "cat"], &upstream),
        "set upstream tar.upfmt.command",
    );
    assert_cli_success(
        &run_libra_command(&["config", "tar.upfmt.remote", "true"], &upstream),
        "set upstream tar.upfmt.remote",
    );
    fs::write(upstream.join("remote_file.txt"), "from upstream\n").expect("write remote_file");
    assert_cli_success(&run_libra_command(&["add", "."], &upstream), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "up commit", "--no-verify"], &upstream),
        "commit",
    );

    assert_cli_success(&run_libra_command(&["init"], &client), "init client");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", upstream.to_str().unwrap()],
            &client,
        ),
        "remote add origin",
    );

    // 1. `--remote=<local-path> --list` projects upstream's remote-enabled filters.
    let list_out = run_libra_command(
        &[
            "archive",
            &format!("--remote={}", upstream.display()),
            "--list",
        ],
        &client,
    );
    assert_cli_success(&list_out, "--remote=<path> --list");
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_str.contains("upfmt\n"),
        "expected upstream remote filter in --list: {list_str}"
    );

    // 2. `--remote=origin -o from-origin.zip HEAD` resolves named remote + infers zip format.
    let zip_out = client.join("from-origin.zip");
    let named = run_libra_command(
        &[
            "archive",
            "--remote=origin",
            "-o",
            zip_out.to_str().unwrap(),
            "HEAD",
        ],
        &client,
    );
    assert_cli_success(&named, "--remote=origin -o from-origin.zip HEAD");
    let zip_entries = parse_zip_entries(&fs::read(&zip_out).expect("read zip"));
    assert!(
        zip_entries
            .iter()
            .any(|(name, body)| name == "remote_file.txt" && body == b"from upstream\n"),
        "expected remote_file.txt in zip: {zip_entries:?}"
    );

    // 3. `--remote=<repo> --exec=<script>` speaks full Git upload-archive pkt-line protocol.
    let fake_exec = root.path().join("fake-upload-archive.sh");
    let spy_log = root.path().join("exec-args.log");
    fs::write(
        &fake_exec,
        format!(
            "#!/bin/sh\n\
             echo \"DIR=$1\" > \"{}\"\n\
             cat >> \"{}\"\n\
             printf '0008ACK\\n0000'\n\
             printf '0011\\002remote note\\n'\n\
             printf '000e\\001PKT_BODY!'\n\
             printf '0000'\n",
            spy_log.display(),
            spy_log.display()
        ),
    )
    .expect("write fake upload-archive");
    fs::set_permissions(&fake_exec, fs::Permissions::from_mode(0o755)).expect("chmod");

    let exec_out = run_libra_command(
        &[
            "archive",
            &format!("--remote={}", upstream.display()),
            &format!("--exec={}", fake_exec.display()),
            "--format=tar",
            "HEAD",
        ],
        &client,
    );
    assert_cli_success(&exec_out, "--remote + --exec pkt-line");
    assert_eq!(exec_out.stdout, b"PKT_BODY!");
    assert!(
        String::from_utf8_lossy(&exec_out.stderr).contains("remote note"),
        "sideband-2 stderr must be forwarded"
    );
    let logged = fs::read_to_string(&spy_log).expect("read spy log");
    assert!(logged.contains("argument --format=tar\n"));
    assert!(logged.contains("argument HEAD\n"));
}

#[test]
fn gaw03_export_subst_and_pax_extended_headers() {
    let repo = create_archive_test_repo();
    let p = repo.path();

    let long_dir = format!("{}/{}", "d".repeat(55), "e".repeat(55));
    fs::create_dir_all(p.join(&long_dir)).expect("mkdir long_dir");
    fs::write(p.join(&long_dir).join("deep.txt"), "deep pax file\n").expect("write deep.txt");
    fs::write(
        p.join("version.txt"),
        "commit=$Format:%H$ short=$Format:%h$ subject=$Format:%s$\n",
    )
    .expect("write version.txt");
    fs::write(p.join(".gitattributes"), "version.txt export-subst\n")
        .expect("write .gitattributes");
    #[cfg(unix)]
    {
        let long_target = "t".repeat(120);
        std::os::unix::fs::symlink(&long_target, p.join("longlink")).expect("create long symlink");
    }

    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "subst and pax", "--no-verify"], p),
        "commit",
    );
    let head_oid = rev_parse(p, "HEAD");
    let tree_oid = rev_parse(p, "HEAD^{tree}");

    // 1. Commit archive expands `$Format:...$` and emits POSIX PAX `'x'` headers.
    let commit_tar = run_libra_command(&["archive", "--format=tar", "HEAD"], p);
    assert_cli_success(&commit_tar, "archive HEAD");
    let raw_headers = parse_raw_tar_headers(&commit_tar.stdout);
    assert!(
        raw_headers.iter().any(|h| h.typeflag == b'g'),
        "commit archive must include pax_global_header"
    );
    assert!(
        raw_headers.iter().any(|h| h.typeflag == b'x'),
        "long path / long link must emit POSIX PAX extended header ('x')"
    );
    let entries = parse_tar_entries_detailed(&commit_tar.stdout);
    let ver = entries
        .iter()
        .find(|e| e.path_bytes == b"version.txt")
        .expect("version.txt in tar");
    assert_eq!(
        String::from_utf8_lossy(&ver.content),
        format!(
            "commit={head_oid} short={} subject=subst and pax\n",
            &head_oid[..7]
        )
    );
    let expected_deep = format!("{long_dir}/deep.txt");
    assert!(
        entries
            .iter()
            .any(|e| e.path_bytes == expected_deep.as_bytes() && e.content == b"deep pax file\n"),
        "long path must round-trip cleanly via PAX 'path'"
    );

    // 2. Bare tree OID archive leaves `$Format:...$` untouched (no commit origin).
    let tree_tar = run_libra_command(&["archive", "--format=tar", &tree_oid], p);
    assert_cli_success(&tree_tar, "archive tree oid");
    let tree_entries = parse_tar_entries_detailed(&tree_tar.stdout);
    let tree_ver = tree_entries
        .iter()
        .find(|e| e.path_bytes == b"version.txt")
        .expect("version.txt in tree tar");
    assert_eq!(
        String::from_utf8_lossy(&tree_ver.content),
        "commit=$Format:%H$ short=$Format:%h$ subject=$Format:%s$\n"
    );
}

#[test]
fn gaw03_tc0129_repack_ad_followed_by_archive_zip() {
    let repo = create_archive_test_repo();
    let p = repo.path();
    let big_payload = "0123456789abcdef".repeat(256); // 4 KiB > 1 KiB threshold
    fs::write(p.join("big.bin"), &big_payload).expect("write big.bin");
    assert_cli_success(&run_libra_command(&["add", "big.bin"], p), "add big.bin");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add big file", "--no-verify"], p),
        "commit big.bin",
    );

    assert_cli_success(&run_libra_command(&["repack", "-A", "-d"], p), "repack -Ad");

    let zip_path = p.join("tc0129.zip");
    let out = run_libra_command(
        &[
            "-c",
            "core.bigFileThreshold=1k",
            "archive",
            "--format=zip",
            "-o",
            zip_path.to_str().unwrap(),
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&out, "TC-0129 repack -Ad + archive --format=zip");
    let entries = parse_zip_entries(&fs::read(&zip_path).expect("read tc0129.zip"));
    assert!(
        entries
            .iter()
            .any(|(name, body)| name == "big.bin" && body == big_payload.as_bytes()),
        "TC-0129 zip must preserve big.bin after repack -Ad"
    );
}

/// GIC-09 AC1 (`TC-0146` / `t5000-tar-tree.sh#81` / `DEFER-AR-15`):
/// `libra --git-dir=bare.git archive -v HEAD ":(attr:files_named_a)"` loads
/// `<git-dir>/info/attributes` without a worktree, refuses symlinked
/// `info/attributes` (no-follow safety), and fails closed on invalid
/// `GIT_ATTR_SOURCE`.
#[test]
fn gic09_tc0146_bare_repo_info_attributes_and_attr_source_guard() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(src.join("a")).expect("mkdir a");
    fs::create_dir_all(src.join("b")).expect("mkdir b");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);

    fs::write(src.join("a/a"), "alpha\n").expect("write a/a");
    fs::write(src.join("b/b"), "beta\n").expect("write b/b");
    assert_cli_success(&run_libra_command(&["add", "."], &src), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &src),
        "commit",
    );

    let bare = root.path().join("bare.git");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                src.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --bare",
    );

    let info_dir = bare.join("info");
    fs::create_dir_all(&info_dir).expect("mkdir bare.git/info");
    fs::write(info_dir.join("attributes"), "a files_named_a\n").expect("write info/attributes");

    let out = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "archive",
            "-v",
            "HEAD",
            ":(attr:files_named_a)",
        ],
        root.path(),
    );
    assert_cli_success(&out, "TC-0146 bare archive :(attr:files_named_a)");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr, "a/\na/a\n",
        "TC-0146 stderr must list a/ and a/a from bare.git/info/attributes"
    );

    // Invalid GIT_ATTR_SOURCE must fail closed with exit 128.
    let bad_attr_source = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(root.path()))
        .current_dir(root.path())
        .env("GIT_ATTR_SOURCE", "no-such-treeish")
        .args(["--git-dir", bare.to_str().unwrap(), "archive", "HEAD"])
        .output()
        .expect("archive with bad GIT_ATTR_SOURCE");
    assert_eq!(
        bad_attr_source.status.code(),
        Some(128),
        "invalid GIT_ATTR_SOURCE must fail archive closed with exit 128"
    );

    // No-follow symlink safety: replacing bare.git/info/attributes with a
    // symlink pointing outside bare.git must NOT be followed.
    #[cfg(unix)]
    {
        let external = root.path().join("external_attrs");
        fs::write(&external, "a files_named_a\n").expect("write external attrs");
        fs::remove_file(info_dir.join("attributes")).expect("remove regular info/attributes");
        std::os::unix::fs::symlink(&external, info_dir.join("attributes"))
            .expect("symlink info/attributes");
        let sym_out = run_libra_command(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "archive",
                "-v",
                "HEAD",
                ":(attr:files_named_a)",
            ],
            root.path(),
        );
        assert!(
            !sym_out.status.success(),
            "symlinked bare.git/info/attributes must not be followed"
        );
    }
}

#[test]
fn archive_dual_layout_reads_local_git_info_attributes_and_isolates_linked_worktree() {
    let root = tempdir().expect("tempdir");
    let main_repo = root.path().join("main");
    fs::create_dir_all(&main_repo).expect("mkdir main");
    init_repo_via_cli(&main_repo);
    configure_identity_via_cli(&main_repo);

    fs::write(main_repo.join("a.txt"), "a\n").expect("write a");
    fs::write(main_repo.join("b.txt"), "b\n").expect("write b");
    fs::write(main_repo.join("c.txt"), "c\n").expect("write c");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt", "c.txt"], &main_repo),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &main_repo),
        "commit",
    );

    fs::create_dir_all(main_repo.join(".libra/info")).expect("mkdir .libra/info");
    fs::write(
        main_repo.join(".libra/info/attributes"),
        "c.txt export-ignore\n",
    )
    .expect("write .libra/info/attributes");
    fs::create_dir_all(main_repo.join(".git/info")).expect("mkdir .git/info");
    fs::write(
        main_repo.join(".git/info/attributes"),
        "b.txt export-ignore\n",
    )
    .expect("write .git/info/attributes");

    let wt = root.path().join("wt");
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "wt", "--path", wt.to_str().unwrap()],
            &main_repo,
        ),
        "worktree add",
    );

    let main_out = run_libra_command(&["archive", "-v", "HEAD"], &main_repo);
    assert_cli_success(&main_out, "archive main dual layout");
    let main_stderr = String::from_utf8_lossy(&main_out.stderr);
    assert!(
        main_stderr.contains("a.txt")
            && !main_stderr.contains("b.txt")
            && !main_stderr.contains("c.txt"),
        "dual-layout main archive must honor both .libra/info/attributes and .git/info/attributes: {main_stderr}"
    );

    let wt_out = run_libra_command(&["archive", "-v", "HEAD"], &wt);
    assert_cli_success(&wt_out, "archive linked worktree");
    let wt_stderr = String::from_utf8_lossy(&wt_out.stderr);
    assert!(
        wt_stderr.contains("a.txt") && wt_stderr.contains("b.txt") && wt_stderr.contains("c.txt"),
        "linked worktree must NOT inherit main's info/attributes: {wt_stderr}"
    );
}

#[test]
fn archive_explicit_git_dir_and_work_tree_flag_anchors_top_pathspec_from_subdir() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(src.join("sub")).expect("mkdir sub");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);

    fs::write(src.join("root.txt"), "root\n").expect("write root.txt");
    fs::write(src.join("sub/nested.txt"), "nested\n").expect("write nested.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &src), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &src),
        "commit",
    );

    let bare = root.path().join("bare.git");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                src.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --bare",
    );

    let ext_wt = root.path().join("ext_wt");
    let ext_sub = ext_wt.join("sub");
    fs::create_dir_all(&ext_sub).expect("mkdir ext_wt/sub");

    let out = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "--work-tree",
            ext_wt.to_str().unwrap(),
            "archive",
            "-v",
            "HEAD",
            ":(top)root.txt",
        ],
        &ext_sub,
    );
    assert_cli_success(&out, "archive with --git-dir --work-tree :(top)root.txt");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr, "root.txt\n",
        "expected :(top)root.txt anchored at --work-tree root: {stderr}"
    );
}
