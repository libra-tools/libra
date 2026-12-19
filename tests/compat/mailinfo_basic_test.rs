//! Minimal `mailinfo` plumbing contracts for plan-20260708 P2-02.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::Value;
use tempfile::tempdir;

const MAIL: &str = "From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH v2 1/1] fix greeting\n\
Content-Type: text/plain; charset=UTF-8\n\
Content-Transfer-Encoding: 8bit\n\
\n\
Explain why.\n\
\n\
Second paragraph.\n\
---\n\
\x20file.txt | 2 +-\n\
\x201 file changed, 1 insertion(+), 1 deletion(-)\n\
\n\
diff --git a/file.txt b/file.txt\n\
index 3367afd..3e75765 100644\n\
--- a/file.txt\n\
+++ b/file.txt\n\
@@ -1 +1 @@\n\
-old\n\
+new\n\
-- \n\
libra 0.18.84\n";

fn run_mailinfo(cwd: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env("LIBRA_TEST", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn libra mailinfo");
    child
        .stdin
        .take()
        .expect("mailinfo stdin")
        .write_all(stdin)
        .expect("write mailinfo stdin");
    child.wait_with_output().expect("wait for libra mailinfo")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "mailinfo failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure(output: &Output, needle: &str) {
    assert!(!output.status.success(), "mailinfo unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "stderr must contain {needle:?}:\n{stderr}"
    );
}

#[test]
fn extracts_git_shaped_metadata_message_and_patch_outside_a_repo() {
    let temp = tempdir().expect("create tempdir");
    let message = temp.path().join("message");
    let patch = temp.path().join("patch");
    let output = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        MAIL.as_bytes(),
    );
    assert_success(&output);

    assert_eq!(
        String::from_utf8(output.stdout).expect("metadata is utf8"),
        "Author: Alice Example\nEmail: alice@example.com\nSubject: fix greeting\nDate: Tue, 14 Jul 2026 10:00:00 +0800\n"
    );
    assert_eq!(
        fs::read_to_string(message).expect("read message output"),
        "Explain why.\n\nSecond paragraph.\n"
    );
    let patch = fs::read_to_string(patch).expect("read patch output");
    assert!(patch.starts_with("---\n file.txt | 2 +-\n"), "{patch}");
    assert!(
        patch.contains("diff --git a/file.txt b/file.txt"),
        "{patch}"
    );
    assert!(patch.ends_with("-- \nlibra 0.18.84\n"), "{patch}");
}

#[test]
fn decodes_folded_headers_quoted_printable_and_in_body_author() {
    let temp = tempdir().expect("create tempdir");
    let mail = MAIL
        .replace(
            "From: Alice Example <alice@example.com>",
            "From: Envelope Author <envelope@example.com>",
        )
        .replace(
            "Subject: [PATCH v2 1/1] fix greeting",
            "Subject: =?UTF-8?Q?[PATCH]_fix=3A?=\n =?UTF-8?Q?_caf=C3=A9?=",
        )
        .replace(
            "Content-Transfer-Encoding: 8bit\n\nExplain why.",
            "Content-Transfer-Encoding: quoted-printable\n\nFrom: Body Author <body@example.com>\n\nExplain=20why.",
        );
    let output = run_mailinfo(temp.path(), &["mailinfo", "msg", "patch"], mail.as_bytes());
    assert_success(&output);

    let stdout = String::from_utf8(output.stdout).expect("metadata is utf8");
    assert!(stdout.contains("Author: Body Author\nEmail: body@example.com\n"));
    assert!(stdout.contains("Subject: fix: café\n"), "{stdout}");
    assert!(
        fs::read_to_string(temp.path().join("msg"))
            .expect("read decoded message")
            .starts_with("Explain why.\n")
    );
}

#[test]
fn json_and_quiet_modes_keep_file_outputs_and_shape_stdout() {
    let temp = tempdir().expect("create tempdir");
    let json = run_mailinfo(
        temp.path(),
        &["--json=compact", "mailinfo", "json.msg", "json.patch"],
        MAIL.as_bytes(),
    );
    assert_success(&json);
    let value: Value = serde_json::from_slice(&json.stdout).expect("parse JSON output");
    assert_eq!(value["command"], "mailinfo");
    assert_eq!(value["data"]["author"], "Alice Example");
    assert_eq!(value["data"]["email"], "alice@example.com");
    assert_eq!(value["data"]["subject"], "fix greeting");
    assert_eq!(value["data"]["message_path"], "json.msg");
    assert!(value["data"]["patch_bytes"].as_u64().is_some());

    let quiet = run_mailinfo(
        temp.path(),
        &["--quiet", "mailinfo", "quiet.msg", "quiet.patch"],
        MAIL.as_bytes(),
    );
    assert_success(&quiet);
    assert!(quiet.stdout.is_empty());
    assert!(temp.path().join("quiet.msg").is_file());
    assert!(temp.path().join("quiet.patch").is_file());
}

#[test]
fn aliased_output_paths_fail_before_overwriting_either_file() {
    let temp = tempdir().expect("create tempdir");
    let target = temp.path().join("out");
    fs::write(&target, "preserve\n").expect("seed output");
    let output = run_mailinfo(temp.path(), &["mailinfo", "out", "./out"], MAIL.as_bytes());
    assert_failure(&output, "must be different files");
    assert_eq!(
        fs::read_to_string(target).expect("read preserved output"),
        "preserve\n"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_parent_aliases_cannot_hide_the_same_output() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("create tempdir");
    let real = temp.path().join("real");
    fs::create_dir(&real).expect("create real output directory");
    symlink(&real, temp.path().join("alias")).expect("create parent symlink");
    fs::write(real.join("out"), "preserve\n").expect("seed output");

    let output = run_mailinfo(
        temp.path(),
        &["mailinfo", "real/out", "alias/out"],
        MAIL.as_bytes(),
    );
    assert_failure(&output, "must be different files");
    assert_eq!(
        fs::read_to_string(real.join("out")).expect("read preserved output"),
        "preserve\n"
    );
}

#[test]
fn invalid_mail_and_invalid_second_destination_preserve_existing_outputs() {
    let temp = tempdir().expect("create tempdir");
    let message = temp.path().join("message");
    let patch = temp.path().join("patch");
    fs::write(&message, "old message\n").expect("seed message");
    fs::write(&patch, "old patch\n").expect("seed patch");

    let invalid = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        b"not a mail",
    );
    assert_failure(&invalid, "invalid mail patch 'stdin'");
    assert_eq!(
        fs::read_to_string(&message).expect("read message"),
        "old message\n"
    );
    assert_eq!(
        fs::read_to_string(&patch).expect("read patch"),
        "old patch\n"
    );

    fs::create_dir(temp.path().join("directory")).expect("create directory output");
    let bad_patch = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "directory"],
        MAIL.as_bytes(),
    );
    assert_failure(&bad_patch, "patch output 'directory' is a directory");
    assert_eq!(
        fs::read_to_string(message).expect("read message"),
        "old message\n"
    );

    let missing_parent = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "missing/patch"],
        MAIL.as_bytes(),
    );
    assert_failure(&missing_parent, "cannot access parent directory 'missing'");
    assert_eq!(
        fs::read_to_string(temp.path().join("message")).expect("read message"),
        "old message\n"
    );
}

#[test]
fn unsupported_multipart_and_non_utf8_input_fail_closed() {
    let temp = tempdir().expect("create tempdir");
    // PD-09 ④: well-formed multipart is now SUPPORTED; a mail that
    // declares a boundary but carries no parts for it still fails
    // closed rather than silently parsing garbage.
    let multipart = MAIL.replace(
        "Content-Type: text/plain; charset=UTF-8",
        "Content-Type: multipart/mixed; boundary=x",
    );
    assert_failure(
        &run_mailinfo(temp.path(), &["mailinfo", "a", "b"], multipart.as_bytes()),
        "multipart mail has no parts for its declared boundary",
    );
    assert!(!temp.path().join("a").exists());
    assert!(!temp.path().join("b").exists());

    assert_failure(
        &run_mailinfo(temp.path(), &["mailinfo", "a", "b"], &[0xff, 0xfe]),
        "not valid UTF-8",
    );
    assert!(!temp.path().join("a").exists());
    assert!(!temp.path().join("b").exists());
}

#[test]
fn help_documents_the_minimal_stdin_contract() {
    let temp = tempdir().expect("create tempdir");
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mailinfo", "--help"])
        .current_dir(temp.path())
        .output()
        .expect("run mailinfo help");
    assert_success(&output);
    let stdout = String::from_utf8(output.stdout).expect("help is utf8");
    let expected_usage = if cfg!(windows) {
        "Usage: libra.exe mailinfo [OPTIONS] <MSG> <PATCH>"
    } else {
        "Usage: libra mailinfo [OPTIONS] <MSG> <PATCH>"
    };
    assert!(stdout.contains(expected_usage), "{stdout}");
    assert!(stdout.contains("EXAMPLES:"), "{stdout}");
    assert!(
        stdout.contains("beginning at the `---` separator"),
        "{stdout}"
    );
}

fn latin1_mail(subject: &str, body: &str) -> String {
    format!(
        "From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: {subject}\n\
Content-Type: text/plain; charset=ISO-8859-1\n\
Content-Transfer-Encoding: quoted-printable\n\
\n\
{body}\n\
\n\
---\n\
 file.txt | 1 +\n\
 1 file changed, 1 insertion(+)\n\
\n\
diff --git a/file.txt b/file.txt\n\
new file mode 100644\n\
index 0000000..e69de29\n\
--- /dev/null\n\
+++ b/file.txt\n\
@@ -0,0 +1 @@\n\
+hello\n"
    )
}

/// I672-01 AC1/AC2: ISO-8859-1 quoted-printable body is accepted and transcoded.
#[test]
fn mailinfo_accepts_latin1_body() {
    let temp = tempdir().expect("tempdir");
    let message = temp.path().join("message");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        latin1_mail("[PATCH] latin1", "caf=E9 body").as_bytes(),
    );
    assert_success(&out);
    assert!(
        fs::read_to_string(&message)
            .expect("read message")
            .contains("café body"),
        "AC2 latin1 body transcoded to UTF-8"
    );
}

/// I672-01 AC5/AC6: ISO-8859-1 RFC 2047 Subject is accepted and transcoded.
#[test]
fn mailinfo_accepts_latin1_subject() {
    let temp = tempdir().expect("tempdir");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        latin1_mail("=?ISO-8859-1?Q?caf=E9?=", "plain body").as_bytes(),
    );
    assert_success(&out);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Subject: café\n"),
        "AC6 subject transcoded"
    );
}

/// I672-01 AC11/AC12: a NUL in the decoded Subject is rejected with Git's text.
#[test]
fn mailinfo_rejects_nul_in_subject() {
    let temp = tempdir().expect("tempdir");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        latin1_mail("=?ISO-8859-1?Q?caf=E9=00?=", "plain body").as_bytes(),
    );
    assert_failure(&out, "a NUL byte in 'Subject' is not allowed");
    assert_eq!(out.status.code(), Some(129), "NUL Subject exit code");
}

/// I672-01 AC15/AC17: UTF-8 and us-ascii baselines keep their exact output.
#[test]
fn mailinfo_utf8_and_us_ascii_baselines_unchanged() {
    for charset in ["UTF-8", "us-ascii"] {
        let temp = tempdir().expect("tempdir");
        let message = temp.path().join("message");
        let mail = latin1_mail("[PATCH] baseline", "plain body")
            .replace("charset=ISO-8859-1", &format!("charset={charset}"));
        let out = run_mailinfo(
            temp.path(),
            &["mailinfo", "message", "patch"],
            mail.as_bytes(),
        );
        assert_success(&out);
        assert_eq!(
            fs::read_to_string(&message).expect("read message"),
            "plain body\n",
            "{charset} baseline"
        );
    }
}

/// SAA-02 AC1/AC2: general ICONV/WHATWG charsets decode to UTF-8 across QP,
/// base64, raw 8-bit bodies, and RFC 2047 headers; truly unknown charsets fail closed.
#[test]
fn mailinfo_accepts_general_iconv_charsets_and_rejects_unknown() {
    // 1. Shift_JIS QP body ("あ" = 0x82 0xA0) + RFC 2047 Shift_JIS Subject.
    let temp = tempdir().expect("tempdir");
    let message = temp.path().join("message");
    let mail = latin1_mail("=?Shift_JIS?Q?=82=A0?=", "sjis =82=A0 body")
        .replace("charset=ISO-8859-1", "charset=Shift_JIS");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        mail.as_bytes(),
    );
    assert_success(&out);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Subject: あ\n"),
        "Shift_JIS Subject transcoded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        fs::read_to_string(&message).expect("read message"),
        "sjis あ body\n"
    );

    // 2. GB18030 QP body ("中文" = 0xD6 0xD0 0xCE 0xC4) + RFC 2047 B-encoded Subject.
    // base64([0xD6, 0xD0, 0xCE, 0xC4]) = "1tDOxA=="
    let temp = tempdir().expect("tempdir");
    let message = temp.path().join("message");
    let mail = latin1_mail("=?GB18030?B?1tDOxA==?=", "gb =D6=D0=CE=C4 body")
        .replace("charset=ISO-8859-1", "charset=GB18030");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        mail.as_bytes(),
    );
    assert_success(&out);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Subject: 中文\n"),
        "GB18030 Subject transcoded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        fs::read_to_string(&message).expect("read message"),
        "gb 中文 body\n"
    );

    // 3. windows-1252 (0x80 -> €), ISO-8859-2 (0xB1 -> ą), KOI8-R (0xF0 -> П), EUC-JP (0xA4 0xA2 -> あ).
    for (charset, qp, expected) in [
        ("windows-1252", "price =8010", "price €10\n"),
        ("ISO-8859-2", "pl =B1", "pl ą\n"),
        ("KOI8-R", "ru =F0", "ru П\n"),
        ("EUC-JP", "jp =A4=A2", "jp あ\n"),
    ] {
        let temp = tempdir().expect("tempdir");
        let message = temp.path().join("message");
        let mail = latin1_mail("[PATCH] charset", qp)
            .replace("charset=ISO-8859-1", &format!("charset={charset}"));
        let out = run_mailinfo(
            temp.path(),
            &["mailinfo", "message", "patch"],
            mail.as_bytes(),
        );
        assert_success(&out);
        assert_eq!(
            fs::read_to_string(&message).expect("read message"),
            expected,
            "{charset} body decoded"
        );
    }

    // 4. Raw 8-bit non-UTF-8 body bytes (ISO-8859-1 and Shift_JIS) without transfer encoding.
    let temp = tempdir().expect("tempdir");
    let message = temp.path().join("message");
    let mut raw_sjis = Vec::new();
    raw_sjis.extend_from_slice(
        b"From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH] raw 8bit sjis\n\
Content-Type: text/plain; charset=Shift_JIS\n\
Content-Transfer-Encoding: 8bit\n\
\n\
raw ",
    );
    raw_sjis.extend_from_slice(&[0x82, 0xA0]); // あ in Shift_JIS
    raw_sjis.extend_from_slice(
        b"\n\n---\n file.txt | 1 +\n 1 file changed, 1 insertion(+)\n\n\
diff --git a/file.txt b/file.txt\nnew file mode 100644\nindex 0000000..e69de29\n\
--- /dev/null\n+++ b/file.txt\n@@ -0,0 +1 @@\n+hello\n",
    );
    let out = run_mailinfo(temp.path(), &["mailinfo", "message", "patch"], &raw_sjis);
    assert_success(&out);
    assert_eq!(
        fs::read_to_string(&message).expect("read raw 8bit message"),
        "raw あ\n"
    );

    // 5. Truly unknown charset stays fail-closed with exit 129.
    let temp = tempdir().expect("tempdir");
    let mail = latin1_mail("[PATCH] unknown", "plain body")
        .replace("charset=ISO-8859-1", "charset=x-unknown-charset");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        mail.as_bytes(),
    );
    assert_failure(&out, "unsupported text charset 'x-unknown-charset'");
    assert_eq!(out.status.code(), Some(129), "unknown charset exit code");
}

/// SAA-02 AC3/AC4: NUL in body or Subject fails with Git diagnostics across non-Latin-1 charsets too.
#[test]
fn mailinfo_rejects_nul_in_non_latin1_charsets() {
    let temp = tempdir().expect("tempdir");
    let body_nul = latin1_mail("[PATCH] sjis nul", "=82=A0=00 tail")
        .replace("charset=ISO-8859-1", "charset=Shift_JIS");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        body_nul.as_bytes(),
    );
    assert_failure(&out, "a NUL byte in commit log message not allowed");
    assert_eq!(out.status.code(), Some(129));

    let subj_nul = latin1_mail("=?Shift_JIS?Q?=82=A0=00?=", "plain body")
        .replace("charset=ISO-8859-1", "charset=Shift_JIS");
    let out = run_mailinfo(
        temp.path(),
        &["mailinfo", "message", "patch"],
        subj_nul.as_bytes(),
    );
    assert_failure(&out, "a NUL byte in 'Subject' is not allowed");
    assert_eq!(out.status.code(), Some(129));
}

/// LG-25 (M-INTEROP I4): two-argument `mailinfo <msg> <patch>` matches Git's
/// metadata and file outputs; single-argument invocation exits 129 (usage).
#[test]
fn two_argument_form_and_single_argument_usage() {
    let temp = tempdir().expect("create tempdir");
    let ok = run_mailinfo(temp.path(), &["mailinfo", "msg", "patch"], MAIL.as_bytes());
    assert_success(&ok);
    assert_eq!(
        String::from_utf8(ok.stdout).expect("utf8 metadata"),
        "Author: Alice Example\nEmail: alice@example.com\nSubject: fix greeting\nDate: Tue, 14 Jul 2026 10:00:00 +0800\n"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("msg")).expect("read msg"),
        "Explain why.\n\nSecond paragraph.\n"
    );
    assert!(
        fs::read_to_string(temp.path().join("patch"))
            .expect("read patch")
            .contains("diff --git a/file.txt b/file.txt")
    );

    let single = run_mailinfo(temp.path(), &["mailinfo", "patch-only"], MAIL.as_bytes());
    assert_eq!(
        single.status.code(),
        Some(129),
        "single-argument mailinfo must exit 129 (usage error), stderr:\n{}",
        String::from_utf8_lossy(&single.stderr)
    );
    assert!(
        !temp.path().join("patch-only").exists(),
        "failed single-argument invocation must not create output file"
    );
}

// ===========================================================================
// AM-11: `mailinfo` `--quoted-cr=strip` & `mailinfo.quotedCr` cascade
// ===========================================================================

struct IsolatedMailinfoEnv {
    _root: tempfile::TempDir,
    root: std::path::PathBuf,
    home: std::path::PathBuf,
    xdg: std::path::PathBuf,
    global_db: std::path::PathBuf,
    system_db: std::path::PathBuf,
}

impl IsolatedMailinfoEnv {
    fn new() -> Self {
        let root_dir = tempdir().expect("create isolated mailinfo tempdir");
        let root = root_dir.path().to_path_buf();
        let home = root.join("home");
        let xdg = home.join(".config");
        let global_db = home.join(".libra").join("config.db");
        let system_db = home.join(".libra").join("system-config.db");
        fs::create_dir_all(&xdg).expect("create isolated xdg dir");
        Self {
            _root: root_dir,
            root,
            home,
            xdg,
            global_db,
            system_db,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("LIBRA_TEST", "1")
            .env("LANG", "C")
            .env("LC_ALL", "C");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        if let Some(backend) = std::env::var_os("LIBRA_STORAGE_BACKEND") {
            command.env("LIBRA_STORAGE_BACKEND", backend);
        }
        command
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> Output {
        let out = self.command(cwd, args).output().expect("spawn libra");
        assert_success(&out);
        out
    }

    fn run_mailinfo(&self, cwd: &Path, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = self
            .command(cwd, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn isolated mailinfo");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin)
            .expect("write mailinfo stdin");
        child.wait_with_output().expect("wait isolated mailinfo")
    }

    fn init_repo(&self, name: &str) -> std::path::PathBuf {
        let repo = self.root.join(name);
        fs::create_dir_all(&repo).expect("create repo dir");
        self.ok(&repo, &["init", "--vault", "false"]);
        repo
    }
}

const QP_CRLF_MAIL: &str = concat!(
    "From 0123456789 Mon Sep 17 00:00:00 2001\n",
    "From: Alice Example <alice@example.com>\n",
    "Date: Tue, 14 Jul 2026 10:00:00 +0800\n",
    "Subject: [PATCH] qp crlf\n",
    "Content-Type: text/plain; charset=UTF-8\n",
    "Content-Transfer-Encoding: quoted-printable\n",
    "\n",
    "First line=0D\n",
    "Second line=0D\n",
    "---=0D\n",
    "diff --git a/file.txt b/file.txt=0D\n",
    "--- a/file.txt=0D\n",
    "+++ b/file.txt=0D\n",
    "@@ -1 +1 @@=0D\n",
    "-old=0D\n",
    "+new=0D\n",
);

fn b64_encode_bytes(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_mail(decoded_body: &[u8]) -> String {
    format!(
        "From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH] base64 crlf\n\
Content-Type: text/plain; charset=UTF-8\n\
Content-Transfer-Encoding: base64\n\
\n\
{}\n",
        b64_encode_bytes(decoded_body)
    )
}

#[test]
fn am11_quoted_cr_mailinfo_local() {
    let env = IsolatedMailinfoEnv::new();
    let repo = env.init_repo("repo");
    env.ok(&repo, &["config", "set", "mailinfo.quotedCr", "strip"]);
    let out = env.run_mailinfo(
        &repo,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(repo.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );
    let patch = fs::read_to_string(repo.join("patch")).unwrap();
    assert!(
        !patch.contains('\r'),
        "patch should have CR stripped: {patch:?}"
    );
    assert!(patch.contains("-old\n+new\n"), "{patch:?}");
}

#[test]
fn am11_quoted_cr_mailinfo_outside_repo() {
    let env = IsolatedMailinfoEnv::new();
    let outside = env.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    env.ok(
        &outside,
        &["config", "set", "--global", "mailinfo.quotedCr", "strip"],
    );
    let out = env.run_mailinfo(
        &outside,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(outside.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );
    let patch = fs::read_to_string(outside.join("patch")).unwrap();
    assert!(!patch.contains('\r'), "{patch:?}");
}

#[test]
fn am11_quoted_cr_decoded_line_end() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let out = env.run_mailinfo(
        &dir,
        &["mailinfo", "--quoted-cr=strip", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(dir.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("patch")).unwrap(),
        "---\ndiff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-old\n+new\n"
    );
}

#[test]
fn am11_quoted_cr_embedded_preserved() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let mail = concat!(
        "From 0123456789 Mon Sep 17 00:00:00 2001\n",
        "From: Alice Example <alice@example.com>\n",
        "Date: Tue, 14 Jul 2026 10:00:00 +0800\n",
        "Subject: [PATCH] embedded cr\n",
        "Content-Type: text/plain; charset=UTF-8\n",
        "Content-Transfer-Encoding: quoted-printable\n",
        "\n",
        "mid=0Dcr=0D\n",
        "---=0D\n",
        "diff --git a/file.txt b/file.txt=0D\n",
        "--- a/file.txt=0D\n",
        "+++ b/file.txt=0D\n",
        "@@ -1 +1 @@=0D\n",
        "-old=0D\n",
        "+in=0Dline=0D\n",
    );
    let out = env.run_mailinfo(
        &dir,
        &["mailinfo", "--quoted-cr=strip", "msg", "patch"],
        mail.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(fs::read(dir.join("msg")).unwrap(), b"mid\rcr\n");
    let patch = fs::read_to_string(dir.join("patch")).unwrap();
    assert!(
        patch.contains("+in\rline\n"),
        "embedded CR must stay: {patch:?}"
    );
    assert!(
        !patch.contains("\r\n"),
        "line-ending CRLF must be stripped: {patch:?}"
    );
}

#[test]
fn am11_quoted_cr_raw_input_regression() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let raw_crlf = MAIL.replace('\n', "\r\n");
    let out_default = env.run_mailinfo(&dir, &["mailinfo", "msg1", "patch1"], raw_crlf.as_bytes());
    assert_success(&out_default);
    let out_strip = env.run_mailinfo(
        &dir,
        &["mailinfo", "--quoted-cr=strip", "msg2", "patch2"],
        raw_crlf.as_bytes(),
    );
    assert_success(&out_strip);
    assert_eq!(
        fs::read_to_string(dir.join("msg1")).unwrap(),
        "Explain why.\n\nSecond paragraph.\n"
    );
    assert_eq!(
        fs::read(dir.join("msg1")).unwrap(),
        fs::read(dir.join("msg2")).unwrap()
    );
    assert_eq!(
        fs::read(dir.join("patch1")).unwrap(),
        fs::read(dir.join("patch2")).unwrap()
    );
}

#[test]
fn am11_quoted_cr_local_precedence() {
    // Local=strip overrides invalid global/system.
    let env = IsolatedMailinfoEnv::new();
    let repo = env.init_repo("repo");
    env.ok(
        &repo,
        &["config", "set", "--system", "mailinfo.quotedCr", "bogus"],
    );
    env.ok(
        &repo,
        &["config", "set", "--global", "mailinfo.quotedCr", "bogus"],
    );
    env.ok(&repo, &["config", "set", "mailinfo.quotedCr", "strip"]);
    let out = env.run_mailinfo(
        &repo,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(repo.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );

    // Local=bogus overrides valid global/system and fails closed.
    let env2 = IsolatedMailinfoEnv::new();
    let repo2 = env2.init_repo("repo2");
    env2.ok(
        &repo2,
        &["config", "set", "--system", "mailinfo.quotedCr", "strip"],
    );
    env2.ok(
        &repo2,
        &["config", "set", "--global", "mailinfo.quotedCr", "strip"],
    );
    env2.ok(&repo2, &["config", "set", "mailinfo.quotedCr", "bogus"]);
    let out2 = env2.run_mailinfo(
        &repo2,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_failure(&out2, "mailinfo.quotedCr");
}

#[test]
fn am11_quoted_cr_outside_system() {
    let env = IsolatedMailinfoEnv::new();
    let outside = env.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    env.ok(
        &outside,
        &["config", "set", "--system", "mailinfo.quotedCr", "strip"],
    );
    assert!(!env.global_db.exists(), "global DB should not exist");
    let out = env.run_mailinfo(
        &outside,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(outside.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );
}

#[test]
fn am11_quoted_cr_lf_preserved() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let out = env.run_mailinfo(
        &dir,
        &["mailinfo", "--quoted-cr=strip", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    let msg = fs::read(dir.join("msg")).unwrap();
    assert_eq!(msg, b"First line\nSecond line\n");
    assert_eq!(msg.iter().filter(|&&b| b == b'\n').count(), 2);
}

#[test]
fn am11_quoted_cr_base64_line_end() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let body = b"First line\r\nSecond line\r\n---\r\ndiff --git a/file.txt b/file.txt\r\n--- a/file.txt\r\n+++ b/file.txt\r\n@@ -1 +1 @@\r\n-old\r\n+new\r\n";
    let mail = base64_mail(body);
    let out = env.run_mailinfo(
        &dir,
        &["mailinfo", "--quoted-cr=strip", "msg", "patch"],
        mail.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(dir.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("patch")).unwrap(),
        "---\ndiff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-old\n+new\n"
    );
}

#[test]
fn am11_quoted_cr_base64_embedded_preserved() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let body = b"foo\rbar\r\n---\r\ndiff --git a/file.txt b/file.txt\r\n--- a/file.txt\r\n+++ b/file.txt\r\n@@ -1 +1 @@\r\n-old\r\n+a\rb\r\n";
    let mail = base64_mail(body);
    let out = env.run_mailinfo(
        &dir,
        &["mailinfo", "--quoted-cr=strip", "msg", "patch"],
        mail.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(fs::read(dir.join("msg")).unwrap(), b"foo\rbar\n");
    let patch = fs::read_to_string(dir.join("patch")).unwrap();
    assert!(
        patch.contains("+a\rb\n"),
        "base64 embedded CR must stay: {patch:?}"
    );
    assert!(
        !patch.contains("\r\n"),
        "base64 line-ending CRLF must be stripped: {patch:?}"
    );
}

#[test]
fn am11_quoted_cr_global_overrides_system() {
    // 1. Global=strip overrides System=bogus.
    let env = IsolatedMailinfoEnv::new();
    let outside = env.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    env.ok(
        &outside,
        &["config", "set", "--system", "mailinfo.quotedCr", "bogus"],
    );
    env.ok(
        &outside,
        &["config", "set", "--global", "mailinfo.quotedCr", "strip"],
    );
    let out = env.run_mailinfo(
        &outside,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(outside.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );

    // 2. Global=bogus overrides System=strip and fails closed.
    let env2 = IsolatedMailinfoEnv::new();
    let outside2 = env2.root.join("outside2");
    fs::create_dir_all(&outside2).unwrap();
    env2.ok(
        &outside2,
        &["config", "set", "--system", "mailinfo.quotedCr", "strip"],
    );
    env2.ok(
        &outside2,
        &["config", "set", "--global", "mailinfo.quotedCr", "bogus"],
    );
    let out2 = env2.run_mailinfo(
        &outside2,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_failure(&out2, "mailinfo.quotedCr");
}

#[test]
fn am11_quoted_cr_global_missing_falls_back_to_system() {
    let env = IsolatedMailinfoEnv::new();
    let outside = env.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    env.ok(
        &outside,
        &["config", "set", "--system", "mailinfo.quotedCr", "strip"],
    );
    // Create global DB with an unrelated key (no mailinfo.quotedCr).
    env.ok(
        &outside,
        &["config", "set", "--global", "user.name", "Global User"],
    );
    assert!(env.global_db.exists(), "global DB must exist");
    let out = env.run_mailinfo(
        &outside,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&out);
    assert_eq!(
        fs::read(outside.join("msg")).unwrap(),
        b"First line\nSecond line\n"
    );
}

#[test]
fn am11_quoted_cr_default_qp_preserves_cr() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();

    // Default human mode: preserves decoded CRLF verbatim and emits no extra stderr warning.
    let out = env.run_mailinfo(&dir, &["mailinfo", "msg", "patch"], QP_CRLF_MAIL.as_bytes());
    assert_success(&out);
    assert!(
        out.stderr.is_empty(),
        "default mode must not warn on stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(dir.join("msg")).unwrap(),
        b"First line\r\nSecond line\r\n"
    );
    let patch = fs::read(dir.join("patch")).unwrap();
    assert!(
        patch.windows(2).any(|w| w == b"\r\n"),
        "default qp patch must retain decoded CRLF: {:?}",
        String::from_utf8_lossy(&patch)
    );

    // `--quiet` stdout empty and stderr empty.
    let quiet = env.run_mailinfo(
        &dir,
        &["--quiet", "mailinfo", "q.msg", "q.patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&quiet);
    assert!(quiet.stdout.is_empty());
    assert!(quiet.stderr.is_empty());

    // `--machine` single-line JSON unchanged and stderr empty.
    let machine = env.run_mailinfo(
        &dir,
        &["--machine", "mailinfo", "m.msg", "m.patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_success(&machine);
    assert!(machine.stderr.is_empty());
    let stdout = String::from_utf8(machine.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "machine stdout:\n{stdout}");
    let json: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "mailinfo");
}

#[test]
fn am11_quoted_cr_default_base64_preserves_cr() {
    let env = IsolatedMailinfoEnv::new();
    let dir = env.root.join("work");
    fs::create_dir_all(&dir).unwrap();
    let body = b"First line\r\nSecond line\r\n---\r\ndiff --git a/file.txt b/file.txt\r\n--- a/file.txt\r\n+++ b/file.txt\r\n@@ -1 +1 @@\r\n-old\r\n+new\r\n";
    let mail = base64_mail(body);

    let out = env.run_mailinfo(&dir, &["mailinfo", "msg", "patch"], mail.as_bytes());
    assert_success(&out);
    assert!(
        out.stderr.is_empty(),
        "default mode must not warn on stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(dir.join("msg")).unwrap(),
        b"First line\r\nSecond line\r\n"
    );
    let patch = fs::read(dir.join("patch")).unwrap();
    assert!(
        patch.windows(2).any(|w| w == b"\r\n"),
        "default base64 patch must retain decoded CRLF: {:?}",
        String::from_utf8_lossy(&patch)
    );

    let quiet = env.run_mailinfo(
        &dir,
        &["--quiet", "mailinfo", "q.msg", "q.patch"],
        mail.as_bytes(),
    );
    assert_success(&quiet);
    assert!(quiet.stdout.is_empty());
    assert!(quiet.stderr.is_empty());

    let machine = env.run_mailinfo(
        &dir,
        &["--machine", "mailinfo", "m.msg", "m.patch"],
        mail.as_bytes(),
    );
    assert_success(&machine);
    assert!(machine.stderr.is_empty());
    let stdout = String::from_utf8(machine.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "machine stdout:\n{stdout}");
    let json: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "mailinfo");
}

#[test]
fn am11_quoted_cr_mailinfo_invalid_config_no_write() {
    let orig_msg = b"ORIGINAL MSG BYTES\x00\r\n";
    let orig_patch = b"ORIGINAL PATCH BYTES\x00\r\n";

    // 1. Invalid local config inside repo preserves <msg> and <patch> byte-for-byte.
    let env = IsolatedMailinfoEnv::new();
    let repo = env.init_repo("repo");
    env.ok(&repo, &["config", "set", "mailinfo.quotedCr", "bogus"]);
    fs::write(repo.join("msg"), orig_msg).unwrap();
    fs::write(repo.join("patch"), orig_patch).unwrap();
    let out = env.run_mailinfo(
        &repo,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_failure(&out, "mailinfo.quotedCr");
    assert_eq!(fs::read(repo.join("msg")).unwrap(), orig_msg);
    assert_eq!(fs::read(repo.join("patch")).unwrap(), orig_patch);

    // 2. Invalid global config outside repo preserves <msg> and <patch> byte-for-byte.
    let env2 = IsolatedMailinfoEnv::new();
    let outside = env2.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    env2.ok(
        &outside,
        &[
            "config",
            "set",
            "--global",
            "mailinfo.quotedCr",
            "invalid-mode",
        ],
    );
    fs::write(outside.join("msg"), orig_msg).unwrap();
    fs::write(outside.join("patch"), orig_patch).unwrap();
    let out2 = env2.run_mailinfo(
        &outside,
        &["mailinfo", "msg", "patch"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert_failure(&out2, "mailinfo.quotedCr");
    assert_eq!(fs::read(outside.join("msg")).unwrap(), orig_msg);
    assert_eq!(fs::read(outside.join("patch")).unwrap(), orig_patch);
}

/// SAA-01 AC3: `mailinfo --quoted-cr=nowarn|warn|strip` and `mailinfo.quotedCr`
/// warn on stderr under `warn` without mutating CRLF bytes, stay silent under
/// `nowarn`, and strip trailing CR under `strip`.
#[test]
fn saa01_mailinfo_quoted_cr_nowarn_warn_and_strip() {
    // 1. CLI `--quoted-cr=warn`: emits `warning: quoted CRLF detected` on stderr
    //    and preserves CRLF bytes untouched.
    let env = IsolatedMailinfoEnv::new();
    let repo = env.init_repo("repo");
    let warn_out = env.run_mailinfo(
        &repo,
        &["mailinfo", "--quoted-cr=warn", "msg-warn", "patch-warn"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert!(
        warn_out.status.success(),
        "mailinfo --quoted-cr=warn should succeed: {}",
        String::from_utf8_lossy(&warn_out.stderr)
    );
    let warn_stderr = String::from_utf8_lossy(&warn_out.stderr);
    assert!(
        warn_stderr.contains("warning: quoted CRLF detected"),
        "expected quoted CRLF warning on stderr, got: {warn_stderr:?}"
    );
    assert!(
        fs::read(repo.join("msg-warn"))
            .unwrap()
            .windows(2)
            .any(|w| w == b"\r\n"),
        "warn mode must not mutate decoded CRLF bytes"
    );

    // 2. CLI `--quoted-cr=nowarn`: silent stderr and preserves CRLF bytes.
    let nowarn_out = env.run_mailinfo(
        &repo,
        &[
            "mailinfo",
            "--quoted-cr=nowarn",
            "msg-nowarn",
            "patch-nowarn",
        ],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert!(nowarn_out.status.success());
    assert!(
        nowarn_out.stderr.is_empty(),
        "nowarn mode must keep stderr empty: {}",
        String::from_utf8_lossy(&nowarn_out.stderr)
    );
    assert!(
        fs::read(repo.join("msg-nowarn"))
            .unwrap()
            .windows(2)
            .any(|w| w == b"\r\n"),
        "nowarn mode must preserve decoded CRLF bytes"
    );

    // 3. Config `mailinfo.quotedCr=warn` also warns without CLI flag.
    env.ok(&repo, &["config", "set", "mailinfo.quotedCr", "warn"]);
    let cfg_warn = env.run_mailinfo(
        &repo,
        &["mailinfo", "msg-cfg", "patch-cfg"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert!(cfg_warn.status.success());
    assert!(
        String::from_utf8_lossy(&cfg_warn.stderr).contains("warning: quoted CRLF detected"),
        "mailinfo.quotedCr=warn must emit warning"
    );

    // 4. Config `mailinfo.quotedCr=nowarn` suppresses warning.
    env.ok(&repo, &["config", "set", "mailinfo.quotedCr", "nowarn"]);
    let cfg_nowarn = env.run_mailinfo(
        &repo,
        &["mailinfo", "msg-cfg2", "patch-cfg2"],
        QP_CRLF_MAIL.as_bytes(),
    );
    assert!(cfg_nowarn.status.success());
    assert!(cfg_nowarn.stderr.is_empty());
}
