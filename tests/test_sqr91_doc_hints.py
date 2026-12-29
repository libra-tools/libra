#!/usr/bin/env python3
"""SQR-91 Wave 1 documentation and storage/channel hint consistency checks.

Uses `tests/tools/doc_section_check.py` section extraction + token checks so that
required storage/channel/source-verification facts live inside the intended
sections (sibling sections must not satisfy them), and verifies EN / zh-CN parity
plus the Wave 0/1 evidence tracker and release version surface strings.
"""

import importlib.util
import re
from pathlib import Path
import subprocess
import sys

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
DOC_SECTION_CHECK = REPO_ROOT / "tests" / "tools" / "doc_section_check.py"
TRACKER = REPO_ROOT / "docs" / "development" / "plan" / "sqr-evidence" / "wave-0-1-foundation.md"

# Path-bound source build/install examples (SQR-472 / P2-01): Cargo runs from an empty
# scratch directory against the verified read-only tree, with an external target dir.
BUILD_DEFAULT = (
    "CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path "
    "/path/to/verified-source/Cargo.toml --locked --release --bin libra"
)
BUILD_BETA = (
    "CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path "
    "/path/to/verified-source/Cargo.toml --locked --release --no-default-features "
    "--features storage-sqlite,storage-redb,storage-queue,gui,keyring --bin libra"
)
BUILD_REDB = (
    "CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path "
    "/path/to/verified-source/Cargo.toml --locked --release --no-default-features "
    "--features storage-redb,storage-queue,gui,keyring --bin libra"
)
INSTALL_DEFAULT = "cargo install --path /path/to/verified-source --locked --bin libra"
# Bare cwd-bound forms that must never come back: they silently build an unverified checkout.
STALE_BARE_FORMS = (
    "cargo build --release --locked --bin libra",
    "cargo install --path .",
    "cd libra\n",
    ", available:",
)
# `libra --version` prints exactly two lines (src/cli.rs LONG_VERSION): identity + channel.
VERSION_LINE_STABLE = "channel: stable (default storage: sqlite)"
VERSION_LINE_BETA = "channel: beta (default storage: redb)"
VERSION_LINE_FORBIDDEN = "channel: stable (default storage: redb)"


def _load_doc_section_check():
    spec = importlib.util.spec_from_file_location("doc_section_check", DOC_SECTION_CHECK)
    assert spec is not None and spec.loader is not None, f"cannot load {DOC_SECTION_CHECK}"
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


DSC = _load_doc_section_check()


def _read(relative: str) -> str:
    path = REPO_ROOT / relative
    assert path.is_file(), f"missing file: {relative}"
    return path.read_text(encoding="utf-8")


def _assert_section_tokens(content: str, heading: str, tokens: list[str]) -> str:
    section = DSC.extract_markdown_section(content, heading)
    ok, err = DSC.check_tokens(section, heading, tokens)
    assert ok, err
    return section


def test_doc_section_check_self_test_and_section_isolation() -> None:
    proc = subprocess.run(
        [sys.executable, "-I", str(DOC_SECTION_CHECK), "--self-test"],
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, f"self-test failed: {proc.stderr}\n{proc.stdout}"
    assert "PASS" in proc.stdout

    # Negative control on check_tokens itself and heading-not-found handling.
    sample = "## Present\nalpha\n\n## Sibling\nbeta\n"
    section = DSC.extract_markdown_section(sample, "Present")
    assert section is not None
    ok, _ = DSC.check_tokens(section, "Present", ["beta"])
    assert not ok, "sibling section token must not leak into target section"
    ok, _ = DSC.check_tokens(section, "Present", ["MISSING_SQR91_TOKEN_9F2B"])
    assert not ok
    assert DSC.extract_markdown_section(sample, "Nonexistent Heading") is None


@pytest.mark.parametrize(
    ("relative", "heading", "install_heading", "next_heading", "extra_tokens"),
    [
        (
            "README.md",
            "Storage backends and release channels",
            "Install",
            "Initialize Your First Repository",
            [
                "logical reference-format",
                "SQLite has **not** been removed",
            ],
        ),
        (
            "README.zh-CN.md",
            "存储后端与发布通道",
            "安装",
            "初始化你的第一个仓库",
            [
                "逻辑引用格式",
                "尚未移除",
            ],
        ),
    ],
)
def test_readme_storage_channel_sections_en_zh(
    relative: str,
    heading: str,
    install_heading: str,
    next_heading: str,
    extra_tokens: list[str],
) -> None:
    content = _read(relative)
    shared_tokens = [
        "sqlite",
        "redb",
        "stable",
        "beta",
        "libra.db",
        "storage-format.json",
        "vault.db",
        "storage-sqlite",
        "storage-redb",
        "LIBRA_STORAGE_BACKEND",
        "LBR-CLI-003",
        "libra --version",
        "libra version --build-options",
        "default-ref-storage-format: files",
        "default-hash: sha1",
        "channel: stable (default storage: sqlite)",
        "channel: beta (default storage: redb)",
        "extensions.refstorage",
        "storage-sqlite,storage-redb,storage-queue,gui,keyring",
        "storage-sqlite,gui,keyring",
        "stable-channel",
        "redb-default",
        "--ref-storage-format=redb",
    ]
    _assert_section_tokens(content, heading, shared_tokens + extra_tokens)

    # Install section must carry explicit --bin libra path-bound source build/install and
    # source-candidate verification steps (never a bare cwd-bound `cargo build`/`cargo install --path .`).
    _assert_section_tokens(
        content,
        install_heading,
        [
            "cd /path/to/empty-scratch-dir",
            BUILD_DEFAULT,
            "CARGO_INSTALL_ROOT=/path/to/fresh-empty-root " + INSTALL_DEFAULT,
            "SOURCE_VERIFY",
            "verify-source",
            "--purpose ordinary",
            "RELEASE_ID",
            "--channel beta",
            "revoked/expired" if relative.endswith("README.md") else "撤销",
        ],
    )

    # Sibling-section non-leak check: storage-channel tokens belong to their own section.
    _assert_section_tokens(content, next_heading, [])
    sibling = DSC.extract_markdown_section(content, next_heading)
    ok, _ = DSC.check_tokens(sibling, next_heading, ["default-ref-storage-format"])
    assert not ok, f"{relative}: storage-format probe token leaked into {next_heading}"


@pytest.mark.parametrize(
    ("relative", "channel_heading", "source_heading", "source_sub_heading", "related_heading", "extra_channel_tokens", "extra_source_tokens"),
    [
        (
            "docs/installation.md",
            "Release channels and storage backends",
            "Building from source vs approved binary channels",
            "Source candidate vs approved source verification",
            "Related options",
            [
                "logical",
            ],
            [
                "Pause",
                "revocation",
            ],
        ),
        (
            "docs/installation.zh-CN.md",
            "发布通道与存储后端",
            "源码构建与官方批准二进制通道",
            "源码候选与已批准源码核验",
            "相关选项",
            [
                "逻辑引用格式",
            ],
            [
                "暂停",
                "撤销",
            ],
        ),
    ],
)
def test_installation_docs_channels_and_source_verification(
    relative: str,
    channel_heading: str,
    source_heading: str,
    source_sub_heading: str,
    related_heading: str,
    extra_channel_tokens: list[str],
    extra_source_tokens: list[str],
) -> None:
    content = _read(relative)
    script_heading = "Script installer" if relative.endswith("installation.md") else "脚本安装器"
    _assert_section_tokens(content, script_heading, ["LIBRA_CHANNEL", "-Channel beta", "LIBRA_ALLOW_FALLBACK"])

    _assert_section_tokens(
        content,
        channel_heading,
        [
            "stable",
            "beta",
            "storage-sqlite",
            "storage-redb",
            "storage-queue",
            "keyring",
            "manifest-v1.json",
            "LIBRA_STORAGE_BACKEND",
            "upgrade.channel",
            "libra-migrate",
            "libra --version",
            "libra version --build-options",
            "default-ref-storage-format: files",
            "channel: stable (default storage: sqlite)",
            "channel: beta (default storage: redb)",
            "LBR-CLI-003",
            "stable-channel",
            "redb-default",
            "--ref-storage-format=redb",
        ]
        + extra_channel_tokens,
    )

    # Top-level source section contains child subsection, and subsection carries verify-source contract.
    _assert_section_tokens(
        content,
        source_heading,
        ["source candidate" if relative.endswith("installation.md") else "源码候选", "Cargo.lock", "Intel macOS", "x86_64-apple-darwin"],
    )
    _assert_section_tokens(
        content,
        source_sub_heading,
        [
            "SOURCE_VERIFY",
            "verify-source",
            "--release",
            "--root",
            "--purpose ordinary",
            "--purpose migrate-tool",
            "RELEASE_ID",
            "Cargo.lock",
            "CARGO_INSTALL_ROOT",
            "cd /path/to/empty-scratch-dir",
            BUILD_DEFAULT,
            "CARGO_INSTALL_ROOT=\"/path/to/fresh-empty-root\" " + INSTALL_DEFAULT,
            BUILD_BETA,
            BUILD_REDB,
            "--manifest-path",
            "CARGO_TARGET_DIR",
            "libra-migrate",
        ]
        + extra_source_tokens,
    )

    _assert_section_tokens(
        content,
        related_heading,
        ["--channel", "LIBRA_CHANNEL", "LIBRA_ALLOW_FALLBACK"],
    )

    # Sibling non-leak check: Trust model section token is absent from Release channels section.
    channel_section = DSC.extract_markdown_section(content, channel_heading)
    trust_heading = "Trust model: the signed stable channel" if relative.endswith("installation.md") else "信任模型：签名 stable 通道"
    trust_only_token = "`stable` channel only" if relative.endswith("installation.md") else "`stable` 通道"
    _assert_section_tokens(content, trust_heading, [trust_only_token])
    ok, _ = DSC.check_tokens(channel_section, channel_heading, [trust_only_token])
    assert not ok, f"{relative}: sibling trust-model token must not be satisfied from sibling section"


@pytest.mark.parametrize(
    "relative",
    [
        "README.md",
        "README.zh-CN.md",
        "docs/installation.md",
        "docs/installation.zh-CN.md",
    ],
)
def test_source_build_examples_are_path_bound_and_version_lines_match_cli(relative: str) -> None:
    """SQR-472 / P2-01: source build/install examples bind Cargo to the verified read-only
    source tree (external target dir, empty scratch cwd), and `libra --version` examples
    match the exact two-line output of `src/cli.rs` (no stale `, available:` suffix)."""
    content = _read(relative)
    for stale in STALE_BARE_FORMS:
        assert stale not in content, f"{relative}: stale cwd-bound/stale form {stale!r} must not reappear"
    assert BUILD_DEFAULT in content, f"{relative}: missing path-bound default build example"
    assert INSTALL_DEFAULT in content, f"{relative}: missing path-bound cargo install --path /path/to/verified-source example"
    assert "cd /path/to/empty-scratch-dir" in content, f"{relative}: Cargo must be shown running from an empty scratch directory"
    assert "--locked" in content and "CARGO_TARGET_DIR=/path/to/external-target" in content

    # The documented channel lines are exactly the two-line format produced by src/cli.rs.
    cli = _read("src/cli.rs")
    assert '"{}\\nchannel: {} (default storage: {})"' in cli, "src/cli.rs LONG_VERSION format changed; re-sync the documented --version lines"
    assert VERSION_LINE_STABLE in content and VERSION_LINE_BETA in content
    assert VERSION_LINE_FORBIDDEN not in content, f"{relative}: never claim Redb-default stable as the current release default"
    exact_two_lines = "prints exactly two lines" if relative in ("README.md", "docs/installation.md") else "恰好输出两行"
    assert exact_two_lines in content, f"{relative}: --version must be documented as exactly two lines"


@pytest.mark.parametrize(
    "relative",
    [
        "README.md",
        "README.zh-CN.md",
        "docs/installation.md",
        "docs/installation.zh-CN.md",
        "docs/development/plan/sqr-evidence/wave-0-1-foundation.md",
    ],
)
def test_no_premature_sqlite_removal_or_probe_conflation(relative: str) -> None:
    content = _read(relative)
    forbidden_patterns = [
        r"sqlite (?:has been|is|was)\s+(?:removed|retired|eliminated)\b",
        r"sqlite 已(?:移除|退役|删除)",
        r"default-ref-storage-format:\s*(?:redb|sqlite)\b",
    ]
    for pattern in forbidden_patterns:
        match = re.search(pattern, content, flags=re.IGNORECASE)
        assert match is None, f"{relative}: forbidden stale/conflated claim {match.group(0)!r}"

    # Core baseline channel truth strings must be present verbatim somewhere in each doc.
    assert "channel: stable (default storage: sqlite)" in content
    assert "channel: beta (default storage: redb)" in content
    assert "default-ref-storage-format: files" in content

    if relative in ("README.md", "README.zh-CN.md", "docs/installation.md", "docs/installation.zh-CN.md"):
        # In v0.30.812 Wave 1 docs, never claim bridge Redb-default stable is the current release default.
        assert "channel: stable (default storage: redb)" not in content


def test_wave01_evidence_tracker_cards_gates_and_audit_matrix() -> None:
    content = TRACKER.read_text(encoding="utf-8")

    _assert_section_tokens(
        content,
        "Wave 0/1 Execution and Release-Control Summary",
        [
            "SQR-92",
            "SQR-470",
            "SQR-471",
            "SQR-472",
            "SQR-01",
            "SQR-02",
            "SQR-75",
            "SQR-04",
            "SQR-29",
            "SQR-67",
            "SQR-443",
            "SQR-481",
            "SQR-106",
            "SQR-180",
            "storage-sqlite,storage-redb,storage-queue",
            "storage-redb,storage-queue",
            "storage-sqlite",
            "immutable-release",
            "PENDING / NO-GO",
        ],
    )

    _assert_section_tokens(
        content,
        "SQR-448 Downstream Cutover Readiness and Authorization Registry",
        [
            "code-first",
            "Wave 0",
            "Wave 1",
            "Wave 7",
            "green CI",
            "dual-engine equivalence",
            "migration fidelity",
            "zero silent skip",
            "single-use permits",
            "Candidate vs approved source check",
            "SQR-349",
            "SQR-50",
            "SQR-51",
            "SQR-49",
            "libra-core",
            "libra-ai",
            "libra-protocol",
            "libra-cloud",
            "libra-gui",
            "libra-migrate",
            "30 complete days",
            "DEP-SQR-06",
            "tests/check_sqr448_window.py",
            "tests/fixtures/sqr448_window.json",
            "SOURCE_VERIFY",
        ],
    )

    sqr91_section = _assert_section_tokens(
        content,
        "SQR-91 Storage-Hint and CLI/Docs Audit Matrix",
        [
            "src/",
            "crates/",
            "README.md",
            "README.zh-CN.md",
            "docs/installation.md",
            "docs/installation.zh-CN.md",
            "docs/commands/version.md",
            "docs/commands/init.md",
            "docs/commands/clone.md",
            "COMPATIBILITY.md",
            "src/command/switch.rs",
            "src/command/service.rs",
            "src/command/config.rs",
            "src/cli.rs",
            "src/command/version.rs",
            "crates/libra-core/src/storage/backend.rs",
            "default-ref-storage-format: files",
            "extensions.refstorage",
            "LIBRA_STORAGE_BACKEND",
            "LBR-IO-001",
            "LBR-CLI-003",
            "vault.db",
        ],
    )

    # Footer-only token must NOT leak backwards into SQR-91 or sibling sections.
    footer_token = "DOC_SECTION_FOOTER_ANCHOR_XYZ"
    assert footer_token in content
    ok, _ = DSC.check_tokens(sqr91_section, "SQR-91", [footer_token])
    assert not ok, "footer token must not leak into SQR-91 section"
    sqr448_section = DSC.extract_markdown_section(
        content, "SQR-448 Downstream Cutover Readiness and Authorization Registry"
    )
    ok, _ = DSC.check_tokens(sqr448_section, "SQR-448", [footer_token])
    assert not ok, "footer token must not leak into SQR-448 section"


def test_release_version_surface_strings_and_root_defaults_intact() -> None:
    cargo = _read("Cargo.toml")
    install_sh = _read("install.sh")
    install_ps1 = _read("install.ps1")

    version_match = re.search(r'^version = "([^"]+)"$', cargo, flags=re.MULTILINE)
    assert version_match is not None, "Cargo.toml package version missing"
    cargo_version = version_match.group(1)

    sh_match = re.search(r'^DEFAULT_VERSION="([^"]+)"$', install_sh, flags=re.MULTILINE)
    ps1_match = re.search(r'^\$DefaultVersion\s*=\s*"([^"]+)"$', install_ps1, flags=re.MULTILINE)
    assert sh_match is not None and ps1_match is not None
    assert sh_match.group(1) == f"v{cargo_version}"
    assert ps1_match.group(1) == f"v{cargo_version}"
    assert len(cargo_version.split(".")) == 3

    # Wave 1 must not flip Cargo default storage backend (PR #1475 removed `gui`)
    # or the v0.30.50 historical README notice.
    assert 'default = ["storage-sqlite"]' in cargo
    readme = _read("README.md")
    assert "This is not a stable-release announcement" in readme

    # version.rs build-options contract stays intact (file itself is never edited here).
    version_rs = _read("src/command/version.rs")
    assert "default-hash: sha1" in version_rs
    assert "default-ref-storage-format: files" in version_rs
