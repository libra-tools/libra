#!/usr/bin/env python3
"""GC-14 orchestrator and test-runner preflight guard (SQR-470 / SQR-471).

Runs before any candidate binary or release action is started and fails closed
(exit != 0) when a precondition is not proven.  It never mutates the source
tree, the host HOME, or a read-only clone; the only write it performs is an
optional permit consumption in the explicitly supplied permit ledger.

Checks (default mode -- every supplied check must pass)
-----------------------------------------------------
* ``--isolation`` (always on unless ``--skip-isolation``): HOME / TMPDIR /
  CARGO_TARGET_DIR are dedicated, absolute, outside the source tree and the
  host user's real home, carry the controller's isolation marker, no Libra
  configuration override points at the host, and the environment carries no
  release/upload credential or backend override. Skipping the target check,
  reporting host writability only, or overriding paths that differ from the
  effective environment makes the run diagnostic-only.
* ``--ro-repo`` + ``--ro-manifest``: every file recorded in the SHA-256
  manifest is unchanged and (strict by default) no file was added or removed;
  the manifest itself must list only safe relative paths (no empty, absolute,
  ``..`` or duplicate entries -- in JSON both duplicate object keys and
  duplicate list paths -- no symlinks) so leading dotfiles such as
  ``.libra/config.db`` are preserved.  ``--require-ro-readonly`` additionally
  proves the clone is not writable by the current identity: not the clone
  root, not any directory below it and not any monitored file (exact writable
  paths are reported).  This check is mandatory in the default acceptance mode
  (``--diagnostic-no-ro`` opts out and marks the report ``diagnostic_only``;
  permits are then never consumed).
* ``--scan-path`` (repeatable): no unapproved ``unwrap()`` / ``expect(`` in
  production Rust sources and no secret-like strings in any text file under
  the scanned paths (the task's write set).
* ``--permit-ledger`` + ``--permit-id`` (+ ``--permit-version``,
  ``--permit-target-sha``, ``--permit-action-kind``, ``--permit-channel``,
  ``--permit-scope`` and, when consuming, ``--permit-expect-head``; every one
  of them is required as soon as any permit argument is given): the permit
  exists, is unconsumed and binds exactly ``(version, target_sha,
  action_kind, channel, scope)`` and the ledger ends at the controller-recorded
  head; with ``--consume-permit`` it is consumed exactly once after every
  other check passed, and a failed consumption never returns 0.

``--workflow-cases`` mode runs the SQR-470/SQR-471 control cases against the
real workflow files (``--workflows-dir``, default ``.github/workflows``) and
against synthetic fixtures created under the isolated TMPDIR:

    --isolation --audit-launchers --stable-post --beta-post --reject-permit
    --trigger-once --script-puts --takeover --first-roster --objects
    (no group flag = run every group)

``--workflow-cases --isolation`` also applies the static workflow checks to
the real ``release.yml`` / ``base.yml``: no job may both hold ``id-token: write``
and run ``cargo test``, only the read-only ``windows-regression-test`` job may
run tests at all (both Windows feature recipes are required), compilation
lives in the unprivileged ``build-candidates`` job (read-only permissions, no
release environment, approved feature recipes only -- never ``test-upgrade``,
``--all-features`` or an unresolved ``$var`` / ``${{ }}`` recipe, which are
rejected in every job), the privileged ``build-and-upload`` job needs both,
holds ``id-token: write`` plus its release environment and never compiles or
tests, and every documented release job must still exist.

``--audit-launchers`` on its own (without ``--workflow-cases``) is the
standalone launcher audit: it delegates to ``tests/gc14_launcher_audit.py``
(``audit_launchers(scan_root)``) and fails closed (exit 4) when that module is
missing.  It scans ``--launcher-scan`` (default ``tests``) for Rust
``Command::new(`` / ``gc14::`` launch sites (at least one is required) and
inspects every ``env_clear()`` site inside its own enclosing function (or
``+-30`` lines) for a private ``HOME`` or a delegation to
``Gc14TestEnv::apply_isolated_env`` / ``gc14::``.  Findings fail the run
(exit 3) unless ``--diagnostic-launchers`` is given.

Exit codes: 0 = all checks passed, 2 = usage error, 3 = a check failed
(fail closed), 4 = input/ledger error.
"""

from __future__ import annotations

import argparse
import hashlib
import itertools
import json
import os
import pwd
import re
import shutil
import stat
import sys
import tempfile
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Set, Tuple

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import release_recipe_contract as contract

EXIT_OK, EXIT_USAGE, EXIT_FAILED, EXIT_INPUT = 0, 2, 3, 4
HOME_MARKER = ".gc14-isolated-home"
SYSTEM_TEMP_ROOTS = ("/tmp", "/private/tmp", "/var/tmp", "/var/folders", "/dev/shm")
DEFAULT_FORBIDDEN_ENV = (
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "HOMEBREW_TAP_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "LIBRA_D1_API_TOKEN",
    "LIBRA_STORAGE_ACCESS_KEY",
    "LIBRA_STORAGE_SECRET_KEY",
    "LIBRA_STORAGE_ENDPOINT",
    "LIBRA_D1_DATABASE_ID",
    "LIBRA_BACKEND_CHECKOUT",
    "LIBRA_BACKEND_CF_SHA",
    "LIBRA_PROTECTED_REPO_STORAGE",
    "LIBRA_RELEASE_API_BASE",
    "LIBRA_OFFICIAL_RELEASE_BUILD",
)
LIBRA_PATH_ENV = (
    "LIBRA_CONFIG_GLOBAL_DB",
    "LIBRA_CONFIG_SYSTEM_DB",
    "LIBRA_CONFIG_DIR",
    "LIBRA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
)
RELEASE_JOBS = (
    "windows-regression-test",
    "build-candidates",
    "build-and-upload",
    "upload-install-scripts",
    "update-homebrew-tap",
    "verify-homebrew-formula",
    "request-stable-manifest",
    "request-beta-manifest",
)
# GC-14 / SQR-470 ER-05 job roles in release.yml.
TEST_JOB = "windows-regression-test"  # the only job allowed to run cargo test
BUILD_JOB = "build-candidates"  # unprivileged compilation + candidate artifacts
UPLOAD_JOB = "build-and-upload"  # privileged upload identity, zero compilation
# The Windows regression test must run BOTH pinned-workdir recipes exactly as
# the workflow spells them: pure SQLite, and Redb + queue (no SQLite).
WINDOWS_REGRESSION_RECIPES = (
    frozenset({"storage-sqlite"}),
    frozenset({"storage-redb", "storage-queue"}),
)
# The only features a release recipe may enable; anything else (including
# test-upgrade and --all-features) is rejected.
APPROVED_RELEASE_FEATURES = contract.CHANNELS["beta"]
# Every permit argument is required as soon as any of them is given.
PERMIT_REQUIRED_ARGS = ("permit_ledger", "permit_id", "permit_version", "permit_target_sha", "permit_action_kind", "permit_channel", "permit_scope")
PERMIT_ALL_ARGS = PERMIT_REQUIRED_ARGS + ("permit_expect_head", "permit_evidence")
SYSTEM_TEMP_ROOT_RE = re.compile(r"^(?:/tmp|/private/tmp|/var/tmp|/var/folders|/dev/shm)(?:/|$)")
LAUNCHER_SITE_RE = re.compile(r"Command::new\(|gc14::")
PRIVATE_HOME_RE = re.compile(r'\.env\(\s*"HOME"\s*,')
SYSTEM_HOME_RE = re.compile(r'\.env\(\s*"HOME"\s*,\s*"(?:/tmp|/private/tmp|/var/tmp|/var/folders|/dev/shm)(?:/|"|$)')
LAUNCHER_DELEGATION_RE = re.compile(r"apply_isolated_env|gc14::")
LAUNCHER_WINDOW = 30
# Findings GC-14 already recorded against the current workflows are closed in
# release.yml itself; there is no exemption list, every finding is a failure.
UNWRAP_RE = re.compile(r"\.unwrap\(\)|\.expect\(")
SECRET_PATTERNS = (
    ("github_pat", re.compile(r"github_pat_[A-Za-z0-9_]{20,}")),
    ("ghp_token", re.compile(r"\bghp_[A-Za-z0-9]{36}\b")),
    ("aws_access_key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("private_key", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH |PGP )?PRIVATE KEY-----")),
    ("sk_token", re.compile(r"\bsk-[A-Za-z0-9]{32,}\b")),
    ("slack_token", re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b")),
    ("assigned_secret", re.compile(r"\b(?:HOMEBREW_TAP_TOKEN|LIBRA_D1_API_TOKEN|LIBRA_STORAGE_SECRET_KEY)\s*=\s*['\"][^'\"$]{8,}['\"]")),
)
RUST_TEST_PATH_RE = re.compile(r"(^|/)(tests?|benches?)/|_test\.rs$|^test_[^/]*\.rs$")


class CheckFailed(Exception):
    pass


def is_within(path: Path, root: Path) -> bool:
    """Resolve links and compare existing ancestors even for a prospective path."""
    path = real(str(path))
    root = real(str(root))
    if path == root or root in path.parents:
        return True
    try:
        identity = root.stat()
    except FileNotFoundError:
        return False
    for ancestor in (path, *path.parents):
        try:
            if os.path.samestat(ancestor.stat(), identity):
                return True
        except (FileNotFoundError, NotADirectoryError):
            continue
    return False


def real(path: str) -> Path:
    return Path(os.path.realpath(path))


def host_home() -> Path:
    return Path(pwd.getpwuid(os.getuid()).pw_dir)


# --------------------------------------------------------------------------- #
# 1. Isolation
# --------------------------------------------------------------------------- #


def override_checks(args: argparse.Namespace, env: Dict[str, str]):
    for var in ("HOME", "TMPDIR", "CARGO_TARGET_DIR"):
        override = getattr(args, var.lower())
        if override is not None:
            effective = env.get(var)
            matches = bool(override and effective and os.path.isabs(effective) and real(override) == real(effective))
            flag = "--" + var.lower().replace("_", "-")
            if effective and not os.path.isabs(effective):
                yield var, False, f"{flag}: effective {var} {effective!r} is relative (must be absolute)"
                continue
            yield var, matches, f"{flag} {'matches' if matches else 'does not match'} effective {var}"


def check_isolation(args: argparse.Namespace, env: Dict[str, str]) -> List[Dict[str, Any]]:
    results: List[Dict[str, Any]] = []

    def record(name: str, ok: bool, detail: str) -> None:
        results.append({"check": name, "ok": ok, "detail": detail})

    for var, matches, detail in override_checks(args, env):
        record(f"{var.lower()}_matches_effective_env", matches, detail)
    host = host_home()
    repo = real(args.repo_root)
    home = env.get("HOME", "")
    tmpdir = env.get("TMPDIR", "")
    target_dir = env.get("CARGO_TARGET_DIR", "")

    if not home:
        record("home_set", False, "HOME is not set; a dedicated HOME is required")
    elif not os.path.isabs(home):
        record("home_set", False, f"HOME {home!r} is not absolute")
    else:
        home_path = real(home)
        record("home_exists", home_path.is_dir(), f"HOME {home_path} is{' ' if home_path.is_dir() else ' not '}a directory")
        record("home_not_host", home_path != host and not is_within(home_path, host), f"HOME {home_path} vs host home {host}")
        record("home_not_system", str(home_path) != "/" and not any(str(home_path) == p or str(home_path).startswith(p + "/") for p in SYSTEM_TEMP_ROOTS), f"HOME {home_path} is not a system temp root")
        record("home_not_repo", not is_within(home_path, repo), f"HOME {home_path} is outside the source tree {repo}")
        record("repo_not_home", not is_within(repo, home_path), f"source tree {repo} is outside HOME")
        marker = home_path / args.home_marker
        record("home_marker", marker.is_file(), f"marker {marker} {'present' if marker.is_file() else 'missing'} (dedicated HOME must carry it)")
        libra_home = home_path / ".libra"
        if libra_home.is_symlink():
            record("home_libra_not_symlink", False, f"{libra_home} is a symlink (could redirect to host storage)")
        else:
            record("home_libra_not_symlink", True, f"{libra_home} is not a symlink")
        if args.host_home_mode == "require-unwritable":
            host_libra = host / ".libra"
            # A missing store is not isolated if this identity can create it.
            writable = os.access(host_libra if host_libra.exists() else host, os.W_OK)
            record("host_libra_unwritable", not writable, f"host {host_libra} writable by this identity: {writable}")
    for var in LIBRA_PATH_ENV:
        value = env.get(var)
        if not value:
            continue
        inside = os.path.isabs(value) and is_within(real(value), real(home)) if home else False
        record(f"env_{var}_inside_home", inside, f"{var}={value} {'is' if inside else 'is NOT'} inside the isolated HOME")
    if not tmpdir:
        record("tmpdir_set", False, "TMPDIR is not set; a dedicated TMPDIR is required")
    elif not os.path.isabs(tmpdir):
        record("tmpdir_set", False, f"TMPDIR {tmpdir!r} is not absolute")
    else:
        tmp_path = real(tmpdir)
        record("tmpdir_exists", tmp_path.is_dir(), f"TMPDIR {tmp_path} is{' ' if tmp_path.is_dir() else ' not '}a directory")
        record("tmpdir_not_system", not any(str(tmp_path).startswith(p) or (Path(p).exists() and is_within(tmp_path, real(p))) for p in SYSTEM_TEMP_ROOTS), f"TMPDIR {tmp_path} is not under {SYSTEM_TEMP_ROOTS}")
        record("tmpdir_not_host", not is_within(tmp_path, host), f"TMPDIR {tmp_path} is outside the host home {host}")
        record("tmpdir_not_repo", not is_within(tmp_path, repo), f"TMPDIR {tmp_path} is outside the source tree {repo}")
    if args.skip_cargo_target_dir and (not target_dir or os.path.isabs(target_dir)):
        record("cargo_target_dir", True, "skipped by --skip-cargo-target-dir")
    elif not target_dir:
        record("cargo_target_dir", False, "CARGO_TARGET_DIR is not set; candidate builds must not share an in-tree target dir")
    elif not os.path.isabs(target_dir):
        record("cargo_target_dir", False, f"CARGO_TARGET_DIR {target_dir!r} is not absolute")
    else:
        tgt = real(target_dir)
        record("cargo_target_dir", (tgt.is_dir() or os.access(str(tgt.parent), os.W_OK)) and not is_within(tgt, repo) and not is_within(tgt, host), f"CARGO_TARGET_DIR {tgt} dedicated and outside source tree / host home")
    forbidden = sorted(set(args.forbid_env) | set(DEFAULT_FORBIDDEN_ENV))
    present = [var for var in forbidden if env.get(var)]
    record("env_no_credentials", not present, f"forbidden env present: {present}" if present else "no release/upload credentials or backend overrides in the environment")
    return results


# --------------------------------------------------------------------------- #
# 2. Read-only clone manifest
# --------------------------------------------------------------------------- #


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def strip_dot_prefix(rel: str) -> str:
    """Strip a literal leading ``./`` (any depth) without touching dotfiles.

    ``str.lstrip("./")`` would also eat ``.libra/config.db`` down to
    ``libra/config.db``; only the exact two-character prefix is removed here.
    """
    while rel.startswith("./"):
        rel = rel[2:]
    return rel


def validate_manifest_path(rel: str) -> str:
    """Reject manifest paths that could escape the read-only clone."""
    if not rel:
        raise ValueError("manifest contains an empty path")
    if rel.startswith("/") or rel.startswith("\\") or re.match(r"^[A-Za-z]:[\\/]", rel):
        raise ValueError(f"manifest path is absolute: {rel!r}")
    if "\\" in rel:
        raise ValueError(f"manifest path uses a backslash separator: {rel!r}")
    parts = rel.split("/")
    if ".." in parts:
        raise ValueError(f"manifest path escapes the clone with '..': {rel!r}")
    if any(part in ("", ".") for part in parts):
        raise ValueError(f"manifest path has an empty or '.' component: {rel!r}")
    return rel


def _reject_duplicate_keys(pairs: List[Tuple[str, Any]]) -> Dict[str, Any]:
    """``object_pairs_hook``: a JSON object with a repeated key is rejected, never collapsed."""
    obj: Dict[str, Any] = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"JSON manifest object repeats the key {key!r}")
        obj[key] = value
    return obj


def parse_manifest(path: Path) -> Dict[str, str]:
    text = path.read_text(encoding="utf-8")
    entries: Dict[str, str] = {}

    def add(raw: str, digest: str) -> None:
        rel = validate_manifest_path(strip_dot_prefix(raw.strip()))
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", digest.strip()):
            raise ValueError(f"manifest digest for {rel!r} is not sha256 hex")
        if rel in entries and entries[rel] != digest.lower():
            raise ValueError(f"manifest lists {rel!r} twice with different digests")
        if rel in entries:
            raise ValueError(f"manifest lists {rel!r} more than once")
        entries[rel] = digest.lower()

    stripped = text.strip()
    if stripped.startswith("{") or stripped.startswith("["):
        data = json.loads(stripped, object_pairs_hook=_reject_duplicate_keys)
        items = data.get("files", data) if isinstance(data, dict) else data
        if isinstance(items, list):
            # List entries are validated one by one; a dict pre-build would
            # silently overwrite a repeated path.
            for item in items:
                if not isinstance(item, dict) or "path" not in item or "sha256" not in item:
                    raise ValueError(f"manifest item must have 'path' and 'sha256': {item!r}")
                add(str(item["path"]), str(item["sha256"]))
            return entries
        if not isinstance(items, dict):
            raise ValueError("JSON manifest must be an object or a list of {path, sha256} items")
        for rel, digest in items.items():
            add(str(rel), str(digest))
        return entries
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        match = re.match(r"^([0-9a-fA-F]{64})\s+\*?(.+)$", line)
        if not match:
            raise ValueError(f"manifest line is not `<sha256>  <path>`: {line!r}")
        add(match.group(2), match.group(1))
    return entries


def check_ro_manifest(args: argparse.Namespace) -> List[Dict[str, Any]]:
    results = []
    repo = real(args.ro_repo)
    if not repo.is_dir():
        raise ValueError(f"--ro-repo {args.ro_repo!r} is not a directory")
    manifest = parse_manifest(Path(args.ro_manifest))
    if not manifest:
        raise ValueError("read-only manifest is empty; an empty monitor set is not a pass")
    unsafe = []
    for rel in sorted(manifest):
        # A symlink (at the entry or in any directory below the clone root)
        # could redirect the digest read outside the read-only clone, so it is
        # never trusted; the resolved entry must stay inside the clone.
        path = repo / rel
        below = [repo.joinpath(*rel.split("/")[: i + 1]) for i in range(len(rel.split("/")))]
        if any(p.is_symlink() for p in below):
            unsafe.append(rel)
            continue
        if path.exists():
            try:
                real(str(path)).relative_to(repo)
            except ValueError:
                unsafe.append(rel)
    mismatches, missing = [], []
    for rel, digest in sorted(manifest.items()):
        if rel in unsafe:
            continue
        path = repo / rel
        if not path.is_file():
            missing.append(rel)
        elif sha256_file(path) != digest:
            mismatches.append(rel)
    results.append({"check": "ro_manifest_entries", "ok": not mismatches and not missing, "detail": {"files": len(manifest), "missing": missing, "modified": mismatches}})
    results.append({"check": "ro_manifest_paths", "ok": not unsafe, "detail": {"files": len(manifest), "symlink_or_outside": unsafe}})
    if args.strict_ro_listing:
        present: Set[str] = set()
        links: List[str] = []
        for p in repo.rglob("*"):
            if p.is_symlink():
                links.append(str(p.relative_to(repo)))
            elif p.is_file():
                present.add(str(p.relative_to(repo)))
        present -= set(args.ro_ignore)
        results.append({"check": "ro_no_symlinks", "ok": not links, "detail": {"symlinks": sorted(links)}})
        listed = set(manifest)
        results.append({"check": "ro_listing_exact", "ok": present == listed, "detail": {"added": sorted(present - listed), "removed": sorted(listed - present)}})
    if args.require_ro_readonly:
        immutable_flag = getattr(stat, "UF_IMMUTABLE", 0)

        def protected(path: Path) -> bool:
            """Effectively read-only for this identity: not writable, or immutable."""
            try:
                st = os.stat(str(path))
            except OSError:
                return True  # absent paths are reported by the manifest checks above
            immutable = bool(getattr(st, "st_flags", 0) & immutable_flag)
            return immutable or not os.access(str(path), os.W_OK)

        # The clone root, EVERY directory below it and EVERY monitored file
        # (including config DBs such as .libra/config.db) must be read-only;
        # a single writable path lets the baseline be rewritten in place.
        dirs: List[str] = []
        for current, names, _files in os.walk(str(repo)):
            names.sort()
            for name in names:
                child = Path(current) / name
                if not child.is_symlink():
                    dirs.append(str(child.relative_to(repo)))
        writable = sorted(d for d in dirs if not protected(repo / d))
        if not protected(repo):
            writable.insert(0, ".")
        writable_files = sorted(rel for rel in manifest if (repo / rel).is_file() and not protected(repo / rel))
        results.append(
            {
                "check": "ro_not_writable",
                "ok": not writable and not writable_files,
                "detail": {
                    "writable_directories": writable,
                    "writable_files": writable_files,
                    "directories_checked": len(dirs),
                    "files_checked": len(manifest),
                    "root_mode": oct(repo.stat().st_mode),
                },
            }
        )
    return results


# --------------------------------------------------------------------------- #
# 3. Source scan (unwrap / secrets)
# --------------------------------------------------------------------------- #


def load_allowlist(path: Optional[str]) -> Tuple[Set[str], Set[Tuple[str, int]]]:
    files: Set[str] = set()
    lines: Set[Tuple[str, int]] = set()
    if not path:
        return files, lines
    for raw in Path(path).read_text(encoding="utf-8").splitlines():
        item = raw.split("#", 1)[0].strip()
        if not item:
            continue
        if ":" in item and item.rsplit(":", 1)[1].isdigit():
            name, line = item.rsplit(":", 1)
            lines.add((strip_dot_prefix(name.strip()), int(line)))
        else:
            files.add(strip_dot_prefix(item))
    return files, lines


def iter_text_files(root: Path) -> Iterable[Path]:
    for path in sorted(root.rglob("*")):
        if any(part in (".libra", ".git", "target", "node_modules", "__pycache__") for part in path.parts):
            continue
        if not path.is_file() or path.is_symlink() or path.stat().st_size > 4 * 1024 * 1024:
            continue
        try:
            chunk = path.read_bytes()[: 64 * 1024]
        except OSError:
            continue
        if b"\x00" in chunk:
            continue
        yield path


def scan_path(root: Path, allow_files: Set[str], allow_lines: Set[Tuple[str, int]]) -> List[str]:
    findings: List[str] = []
    for path in iter_text_files(root):
        rel = str(path.relative_to(root))
        try:
            lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            continue
        is_rust = path.suffix == ".rs"
        is_test = bool(RUST_TEST_PATH_RE.search(rel)) or rel.startswith("tests/") or "/tests/" in rel
        for index, line in enumerate(lines, 1):
            for name, pattern in SECRET_PATTERNS:
                if pattern.search(line):
                    findings.append(f"{rel}:{index}: secret-like {name}")
            if is_rust and not is_test and UNWRAP_RE.search(line):
                context = " ".join(lines[max(0, index - 3) : index + 1])
                if "// INVARIANT:" in context or (rel, index) in allow_lines or rel in allow_files:
                    continue
                findings.append(f"{rel}:{index}: unapproved unwrap()/expect()")
    return findings


def check_source_scan(args: argparse.Namespace) -> List[Dict[str, Any]]:
    allow_files, allow_lines = load_allowlist(args.unwrap_allowlist)
    results = []
    for scan in args.scan_path:
        root = Path(scan)
        if not root.exists():
            results.append({"check": f"scan:{scan}", "ok": False, "detail": "path missing"})
            continue
        findings = scan_path(root, allow_files, allow_lines)
        results.append({"check": f"scan:{scan}", "ok": not findings, "detail": findings[:50]})
    return results


# --------------------------------------------------------------------------- #
# 4. Permit integration
# --------------------------------------------------------------------------- #


def _permit_call(argv: List[str]) -> Tuple[int, str]:
    """Run a ledger subcommand in-process with its output captured."""
    import contextlib
    import io

    import gc14_release_permits as permits

    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = permits.run(argv)
    return code, (err.getvalue() or out.getvalue()).strip()


def _permit_argv(args: argparse.Namespace, command: str, *extra: str) -> List[str]:
    argv = [command, "--ledger", args.permit_ledger, "--permit-id", args.permit_id, "--version", args.permit_version, "--target-sha", args.permit_target_sha, "--action-kind", args.permit_action_kind]
    if args.permit_channel:
        argv += ["--channel", args.permit_channel]
    if args.permit_scope:
        argv += ["--scope", args.permit_scope]
    # SQR-470 P1-10: both verify and consume are pinned to the controller-
    # recorded ledger head, so a ledger rewritten between the two calls fails.
    if args.permit_expect_head:
        argv += ["--expect-head", args.permit_expect_head]
    return argv + list(extra)


def run_permit(args: argparse.Namespace, consume: bool) -> Dict[str, Any]:
    code, output = _permit_call(_permit_argv(args, "verify"))
    if code != EXIT_OK:
        return {"check": "permit", "ok": False, "detail": f"permit {args.permit_id} not consumable (ledger exit {code}): {output}"}
    if not consume:
        return {"check": "permit", "ok": True, "detail": f"permit {args.permit_id} verified, not consumed"}
    extra = ["--consumer", args.permit_consumer]
    if args.permit_evidence:
        extra += ["--evidence", args.permit_evidence]
    code, output = _permit_call(_permit_argv(args, "consume", *extra))
    return {"check": "permit_consume", "ok": code == EXIT_OK, "detail": f"consume exit {code}" + (f": {output}" if code != EXIT_OK else "")}


# --------------------------------------------------------------------------- #
# 5. Workflow model (minimal GitHub Actions parsing; no third-party deps)
# --------------------------------------------------------------------------- #

SHELL_VALUE_RE = re.compile(r"\$\{\{[^}]*\}\}|\$\{\w+\}|\$\w+")
QUOTED_LITERAL_RE = re.compile(r"\"((?:[^\"\\]|\\.)*)\"|'((?:[^'\\]|\\.)*)'")
MAX_RECIPE_VARIANTS = 16


def _literal_values(rhs: str) -> List[str]:
    """The literal strings of an assignment's right-hand side (quoted first)."""
    rhs = rhs.strip()
    quoted = [a or b for a, b in QUOTED_LITERAL_RE.findall(rhs)]
    if quoted:
        return quoted
    return [token for token in re.split(r"[\s,]+", rhs) if token]


def _assignment_values(lines: List[str], name: str) -> Optional[List[str]]:
    """Literal values assigned to shell variable ``name`` somewhere in ``lines``.

    Understands bash ``name=value``, PowerShell ``$name = value`` /
    ``$env:name = value``, ``foreach ($name in @(...))`` and ``for name in a b``.
    Returns ``None`` when the variable has no literal assignment (unresolved).
    """
    escaped = re.escape(name)
    patterns = (
        re.compile(r"^\s*(?:\$env:)?\$?" + escaped + r"\s*=(?!=)\s*(.+)$"),
        re.compile(r"\bforeach\s*\(\s*\$" + escaped + r"\s+in\s+@?\((.*)\)\s*\)"),
        re.compile(r"\bfor\s+" + escaped + r"\s+in\s+(.+?)(?:\s*;|\s*$)"),
    )
    values: List[str] = []
    for line in lines:
        if line.strip().startswith("#"):
            continue
        for pattern in patterns:
            match = pattern.search(line)
            if match:
                values.extend(_literal_values(match.group(1)))
    return values or None


def _resolve_feature_value(value: str, lines: List[str], depth: int = 0) -> Optional[List[str]]:
    """Expand ``$var`` / ``${var}`` in a feature value from its literal assignments.

    ``${{ ... }}`` expressions and variables without a literal assignment in the
    same job are unresolved (``None``), never silently accepted.
    """
    tokens = SHELL_VALUE_RE.findall(value)
    if not tokens:
        return [value]
    if depth >= 3 or any(token.startswith("${{") for token in tokens):
        return None
    choices: List[List[str]] = []
    for token in tokens:
        name = token[2:-1] if token.startswith("${") else token[1:]
        values = _assignment_values(lines, name)
        if values is None:
            return None
        choices.append(values)
    combinations = 1
    for values in choices:
        combinations *= len(values)
    if combinations > MAX_RECIPE_VARIANTS:
        return None
    parts = SHELL_VALUE_RE.split(value)
    results: List[str] = []
    for combo in itertools.product(*choices):
        rebuilt = parts[0]
        for index, chosen in enumerate(combo):
            rebuilt += chosen + parts[index + 1]
        # The expansion itself may reference another variable.
        resolved = _resolve_feature_value(rebuilt, lines, depth + 1)
        if resolved is None:
            return None
        results.extend(resolved)
    return results


class Workflow:
    """Line-oriented view of a GitHub workflow: jobs, ``needs``, permissions, steps."""

    def __init__(self, text: str) -> None:
        self.text = text
        self.jobs = contract.jobs(text)
        self.steps = {job: contract.steps(lines) for job, lines in self.jobs.items()}
        self.commands = {
            job: [cmd for step in steps for cmd in contract.cargo_commands(step.run)]
            for job, steps in self.steps.items()
        }

    def body(self, job: str) -> str:
        return "\n".join(self.jobs.get(job, []))

    def needs(self, job: str) -> List[str]:
        lines = self.jobs.get(job, [])
        for index, line in enumerate(lines):
            match = re.match(r"^    needs:\s*(.*)$", line)
            if not match:
                continue
            inline = match.group(1).split("#", 1)[0].strip()
            if inline.startswith("["):
                return [v.strip().strip("'\"") for v in inline.strip("[]").split(",") if v.strip()]
            if inline:
                return [inline.strip("'\"")]
            deps = []
            for follow in lines[index + 1 :]:
                item = re.match(r"^\s+-\s+([A-Za-z0-9_-]+)\s*$", follow)
                if not item:
                    break
                deps.append(item.group(1))
            return deps
        return []

    def permissions(self, job: str) -> Optional[Dict[str, str]]:
        """The job's explicit ``permissions:`` block, or ``None`` when it has none.

        Only the block at job level (4-space indent) counts; prose in a
        comment never grants or revokes anything.
        """
        lines = self.jobs.get(job, [])
        for index, line in enumerate(lines):
            match = re.match(r"^    permissions:\s*(\{\}\s*)?$", line)
            if not match:
                continue
            block: Dict[str, str] = {}
            if match.group(1):
                return block
            for follow in lines[index + 1 :]:
                entry = re.match(r"^      ([A-Za-z-]+):\s*([A-Za-z-]+)(?:\s+#.*)?\s*$", follow)
                if not entry:
                    break
                block[entry.group(1)] = entry.group(2)
            return block
        return None

    def has_id_token_write(self, job: str) -> bool:
        block = self.permissions(job)
        if block is not None:
            return block.get("id-token") == "write"
        return bool(re.search(r"^\s+id-token:\s*write\b", self.body(job), re.M))

    def has_environment(self, job: str) -> bool:
        return bool(re.search(r"^    environment:", self.body(job), re.M))

    def has_checkout(self, job: str) -> bool:
        return bool(re.search(r"uses:\s*actions/checkout@", self.body(job)))

    def has_cargo_test(self, job: str) -> bool:
        return any(sub in ("test", "nextest") for sub, _ in self.commands.get(job, []))

    def has_cargo_build(self, job: str) -> bool:
        return any(sub in ("build", "check", "bench", "install", "run", "rustc")
                   for sub, _ in self.commands.get(job, []))

    def cargo_commands(self, job: str) -> List[str]:
        return [" ".join(["cargo", sub, *args]) for sub, args in self.commands.get(job, [])]

    def feature_recipes(self, job: str) -> List[Dict[str, Any]]:
        recipes = []
        for step in self.steps.get(job, []):
            for sub, args in contract.cargo_commands(step.run):
                command = " ".join(["cargo", sub, *args])
                flags = contract.option_values(args, "--features", "-F")
                all_features = "--all-features" in args
                if not flags and all_features:
                    recipes.append({"command": command, "features": set(), "unresolved": False, "all_features": True})
                for raw in flags:
                    variants = _resolve_feature_value(raw, step.run.splitlines()) if not raw.startswith("${{") else None
                    for value in variants or [raw]:
                        features = set(re.findall(r"[^,\s]+", value))
                        recipes.append({"command": command, "features": features, "unresolved": variants is None,
                                        "all_features": all_features or "all-features" in features})
        return recipes

    def build_features(self, job: str) -> Set[str]:
        feats: Set[str] = set()
        for recipe in self.feature_recipes(job):
            feats.update(recipe["features"])
        return feats

    def topo_order(self) -> List[str]:
        order, seen = [], set()

        def visit(job: str, stack: Tuple[str, ...]) -> None:
            if job in stack:
                raise CheckFailed(f"workflow dependency cycle: {' -> '.join(stack + (job,))}")
            if job in seen:
                return
            for dep in self.needs(job):
                if dep in self.jobs:
                    visit(dep, stack + (job,))
            seen.add(job)
            order.append(job)

        for job in self.jobs:
            visit(job, ())
        return order


def load_workflows(directory: Path) -> Dict[str, Workflow]:
    out = {}
    for name in ("base.yml", "release.yml"):
        path = directory / name
        if path.exists():
            out[name] = Workflow(path.read_text(encoding="utf-8"))
    if not out:
        raise CheckFailed(f"no workflows found in {directory}")
    return out


def _read_only_permissions(workflow: Workflow, job: str) -> List[str]:
    """A job that compiles or tests must hold only ``contents: read``."""
    failures: List[str] = []
    block = workflow.permissions(job)
    if block is None:
        failures.append(f"release.yml job {job} has no explicit permissions block (a read-only job must spell out contents: read)")
    elif block != {"contents": "read"}:
        failures.append(f"release.yml job {job} must hold read-only permissions (contents: read only), found {block}")
    if workflow.has_id_token_write(job):
        failures.append(f"release.yml job {job} holds id-token: write (only {UPLOAD_JOB} may)")
    if workflow.has_environment(job):
        failures.append(f"release.yml job {job} declares a release environment (only the privileged jobs may)")
    return failures


def _feature_violations(workflow: Workflow, job: str) -> List[str]:
    """Feature-recipe violations of a job (checked for every release.yml job)."""
    failures: List[str] = []
    for recipe in workflow.feature_recipes(job):
        where = f"release.yml job {job} recipe {recipe['command']!r}"
        features = recipe["features"]
        if recipe["unresolved"]:
            failures.append(f"{where} is an unresolved ${{var}}/${{{{ }}}} feature expression; every recipe must be literal")
        if recipe["all_features"]:
            failures.append(f"{where} builds with --all-features")
        if "test-upgrade" in features:
            failures.append(f"{where} builds with test-upgrade")
        if job == BUILD_JOB:
            unapproved = sorted(features - APPROVED_RELEASE_FEATURES)
            if unapproved:
                failures.append(f"{where} uses release features outside the approved set {sorted(APPROVED_RELEASE_FEATURES)}: {unapproved}")
            if not recipe["all_features"] and not recipe["unresolved"] and not features:
                failures.append(f"{where} enables no features (an empty release recipe is not a proven recipe)")
            if not re.search(r"(?<![\w-])--no-default-features\b", recipe["command"]):
                failures.append(f"{where} does not pass --no-default-features (default features are an unapproved recipe)")
    return failures

VERIFY_CANDIDATES = r"""
set -euo pipefail
fail() { echo "::error::$*"; exit 1; }
verify_dir() {
  local dir="$1"
  local payloads f expected actual want got
  [ -d "$dir" ] || fail "$dir is missing; the release-candidate artifact was not downloaded"
  payloads="$(find "$dir" -maxdepth 1 -type f ! -name '*.sha256' ! -name '*.size' | sort)"
  [ -n "$payloads" ] || fail "$dir holds no release object"
  for f in $payloads; do
    [ -s "$f" ] || fail "$f is empty"
    [ -f "$f.sha256" ] || fail "$f.sha256 sidecar is missing"
    [ -f "$f.size" ] || fail "$f.size sidecar is missing"
    expected="$(tr -d '[:space:]' < "$f.sha256")"
    [[ "$expected" =~ ^[0-9a-f]{64}$ ]] || fail "$f.sha256 is not a sha256 digest"
    actual="$(sha256sum "$f" | awk '{print $1}')"
    [ "$actual" = "$expected" ] || fail "$f sha256 $actual != sidecar $expected"
    want="$(tr -d '[:space:]' < "$f.size")"
    [[ "$want" =~ ^[0-9]+$ ]] || fail "$f.size is not a byte size"
    got="$(wc -c < "$f" | tr -d '[:space:]')"
    [ "$got" = "$want" ] || fail "$f size $got != sidecar $want"
    echo "verified $f ($got bytes, sha256 $actual)"
  done
}
verify_dir build-stable
verify_dir build-beta
"""

VERIFY_SUFFIXLESS = r"""
set -euo pipefail
for dir in build-stable build-beta; do
  cmp "$dir/libra-windows-amd64" "$dir/libra-windows-amd64.exe" \
    || { echo "::error::$dir: libra-windows-amd64 and libra-windows-amd64.exe are not byte-identical"; exit 1; }
  cmp "$dir/libra-windows-amd64.sha256" "$dir/libra-windows-amd64.exe.sha256" \
    || { echo "::error::$dir: the .exe sha256 sidecar differs from the suffixless digest"; exit 1; }
done
echo "verified suffixless Windows objects"
"""

WINDOWS_TEST = r"""
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$env:RUSTFLAGS = "-C link-args=/STACK:0x1000000"
$env:RUST_MIN_STACK = "16777216"
$testName = "utils::util::test::windows_pinned_workdir_nested_repo_pointer_respects_bounds_and_reparse_points"
foreach ($features in @("storage-sqlite", "storage-redb,storage-queue")) {
  Write-Output "Running Windows regression test ($features): $testName"
  $out = (& cargo test --locked --target x86_64-pc-windows-msvc --no-default-features --features $features -p libra-core --lib $testName -- --exact --nocapture)
  $out | ForEach-Object { Write-Output $_ }
  if ($LASTEXITCODE -ne 0) { throw "Windows regression test ($features) failed with exit code $LASTEXITCODE" }
  if (-not (($out -join "`n") -match 'test result: ok\. 1 passed; 0 failed;')) {
    throw "Expected 1 passed Windows regression test ($features)"
  }
}
"""


def _check_test_job(release: Workflow) -> List[str]:
    """``windows-regression-test``: read-only, on Windows, BOTH recipes."""
    job = TEST_JOB
    failures = _read_only_permissions(release, job)
    mapping = contract.fields(release.jobs[job], 4)
    if not re.fullmatch(r"windows-[\w-]+", mapping.get("runs-on", "")):
        failures.append(f"release.yml job {job} must run on a Windows runner")
    name = "Run Windows pinned-workdir regression test"
    step = contract.required_step(release.steps[job], name)
    if not contract.active(mapping) or not step or not step.run:
        return failures + [f"release.yml job {job} requires an active job and step {name}"]

    lines = contract.statements(step.run, windows=True)
    expected = contract.statements(WINDOWS_TEST, windows=True)
    # The complete sequence fixes the depth of every command and both guards.
    # Only the two literal recipe values may vary in order or quoting.
    index = next(i for i, line in enumerate(expected) if line.startswith("foreach "))
    if len(lines) > index:
        loop = re.fullmatch(r"""foreach\s*\(\$features\s+in\s+@\(\s*(["'])([\w,-]+)\1\s*,\s*(["'])([\w,-]+)\3\s*\)\)\s*\{""", lines[index])
        if loop:
            recipes = [value.split(",") for value in (loop[2], loop[4])]
            if (all(len(value) == len(set(value)) for value in recipes)
                    and set(map(frozenset, recipes)) == set(WINDOWS_REGRESSION_RECIPES)):
                lines[index] = expected[index]
    if step.keys.get("shell") != "pwsh" or lines != expected:
        for required in WINDOWS_REGRESSION_RECIPES:
            failures.append(f"release.yml job {job} does not run the {sorted(required)} test recipe "
                            "unconditionally with fail-fast setup and exactly one passing regression test")
    return failures


def _check_build_job(release: Workflow) -> List[str]:
    """``build-candidates``: unprivileged compilation, approved recipes, artifacts."""
    job = BUILD_JOB
    failures = _read_only_permissions(release, job)
    if TEST_JOB not in release.needs(job):
        failures.append(f"release.yml job {job} must need {TEST_JOB}")
    if release.has_cargo_test(job):
        failures.append(f"release.yml job {job} runs cargo tests (only {TEST_JOB} may)")
    if not release.has_cargo_build(job):
        failures.append(f"release.yml job {job} runs no cargo build")
    return failures


def _check_upload_job(release: Workflow) -> List[str]:
    """``build-and-upload``: privileged, trusted, never compiles or tests."""
    job = UPLOAD_JOB
    failures: List[str] = []
    needs = release.needs(job)
    for dep in (TEST_JOB, BUILD_JOB):
        if dep not in needs:
            failures.append(f"release.yml job {job} must need {dep} (found {needs})")
    if not release.has_id_token_write(job):
        failures.append(f"release.yml job {job} must hold id-token: write to mint the upload token")
    if not release.has_environment(job):
        failures.append(f"release.yml job {job} must run in its per-leg release environment")
    body = release.body(job)
    if release.has_checkout(job):
        failures.append(f"release.yml job {job} must not check out source (it only re-verifies and uploads candidates)")
    if release.has_cargo_build(job):
        failures.append(f"release.yml job {job} runs a cargo build (compilation must live in {BUILD_JOB})")
    if release.has_cargo_test(job):
        failures.append(f"release.yml job {job} runs cargo tests (test execution must live in {TEST_JOB})")
    if not contract.active(contract.fields(release.jobs[job], 4)):
        failures.append(f"release.yml job {job} must not be gated or tolerate errors")
    steps = release.steps[job]
    for channel in contract.CHANNELS:
        if not contract.artifact_ok(steps, channel, "download"):
            failures.append(f"release.yml job {job} does not download the {channel} release candidate")

    # Consume the entire closed Bash grammar, including the nested loop,
    # failure exits and the exact top-level calls after both function bodies.
    for name, condition, script in (
        ("Verify release candidates", "", VERIFY_CANDIDATES),
        ("Verify Windows suffixless object", contract.WINDOWS, VERIFY_SUFFIXLESS),
    ):
        step = contract.required_step(steps, name, condition)
        if not step or step.keys.get("shell") != "bash":
            failures.append(f"release.yml job {job} requires active bash step {name}")
            continue
        actual = contract.statements(step.run)
        expected = contract.statements(script)
        if actual != expected:
            index = next((i for i, pair in enumerate(zip(actual, expected)) if pair[0] != pair[1]),
                         min(len(actual), len(expected)))
            statement = expected[index] if index < len(expected) else "end of script"
            why = "verify the Windows copies"
            if script == VERIFY_CANDIDATES:
                why = "verify the byte-size sidecars" if "got" in statement or "want" in statement else "verify the sha256 sidecars"
            failures.append(f"release.yml job {job} does not {why} unconditionally in {name}, "
                            f"expected statement {index + 1}: {statement}")
    for needle, why in (
        ("/api/internal/release/upload-credential", "exchange OIDC at the credential broker"),
        ("If-None-Match", "upload with immutable If-None-Match"),
        ("x-amz-checksum-sha256", "upload with the signed x-amz-checksum-sha256 header"),
        ("homebrew-sha256-", "publish the stable digest artifact"),
        ("beta-sha256-", "publish the beta digest artifact"),
    ):
        if needle not in body:
            failures.append(f"release.yml job {job} does not {why} ({needle!r} missing)")
    return failures


def static_workflow_checks(workflows: Dict[str, Workflow]) -> List[str]:
    """SQR-470 / ER-05 static isolation checks against the real workflow files.

    Returns every failure (empty list = clean).  There is no exemption list:
    * no job in either workflow may both hold ``id-token: write`` and run
      ``cargo test``;
    * only the read-only ``windows-regression-test`` job may run tests at all;
    * compilation lives in the unprivileged ``build-candidates`` job;
    * the privileged ``build-and-upload`` job never checks out, compiles or
      tests and re-verifies the candidate artifacts it uploads;
    * no recipe anywhere uses ``test-upgrade``, ``--all-features`` or an
      unresolved feature expression; release builds use approved features only;
    * every documented release job still exists.
    """
    failures: List[str] = []
    base = workflows.get("base.yml")
    release = workflows.get("release.yml")
    if base is None or release is None:
        return ["base.yml or release.yml missing"]
    failures.extend(contract.audit_release_workflow(release.text))
    dependencies = {
        TEST_JOB: [],
        BUILD_JOB: [TEST_JOB],
        UPLOAD_JOB: [TEST_JOB, BUILD_JOB],
        "upload-install-scripts": [UPLOAD_JOB],
        "update-homebrew-tap": [UPLOAD_JOB],
        "verify-homebrew-formula": ["update-homebrew-tap"],
        "request-stable-manifest": [UPLOAD_JOB],
        "request-beta-manifest": [UPLOAD_JOB],
    }
    for job, required in dependencies.items():
        actual = release.needs(job)
        if sorted(actual) != sorted(required):
            failures.append(f"release.yml job {job} must need exactly {required}, found {actual}")
    for job in base.jobs:
        if base.has_id_token_write(job):
            failures.append(f"base.yml job {job} holds id-token: write (test identity must not)")
    for job in release.jobs:
        if release.has_id_token_write(job) and release.has_cargo_test(job):
            failures.append(f"release.yml job {job} both holds id-token: write and runs cargo tests (move cargo test into a read-only job)")
        if release.has_cargo_test(job) and job != TEST_JOB:
            failures.append(f"release.yml job {job} runs cargo tests; only the read-only {TEST_JOB} job may")
        if release.has_cargo_test(job) and release.has_environment(job):
            failures.append(f"release.yml job {job} runs cargo tests inside a release environment")
        failures.extend(_feature_violations(release, job))
    for job in RELEASE_JOBS:
        if job not in release.jobs:
            continue
        if job == TEST_JOB:
            failures.extend(_check_test_job(release))
        elif job == BUILD_JOB:
            failures.extend(_check_build_job(release))
        elif job == UPLOAD_JOB:
            failures.extend(_check_upload_job(release))
    missing = [job for job in RELEASE_JOBS if job not in release.jobs]
    if missing:
        failures.append(f"release.yml is missing jobs {missing}")
    if "Reject test-upgrade feature in release build" not in release.text:
        failures.append("release.yml lost its test-upgrade release guard step")
    for job in ("request-stable-manifest", "request-beta-manifest"):
        if job in release.jobs:
            if release.needs(job) and any(dep in ("request-stable-manifest", "request-beta-manifest") for dep in release.needs(job)):
                failures.append(f"release.yml job {job} depends on another manifest job (back edge)")
    try:
        release.topo_order()
    except CheckFailed as exc:
        failures.append(str(exc))
    return failures


RUST_RAW_OPEN_RE = re.compile(r'\br#*"')
RUST_STRING_RE = re.compile(r'"(?:[^"\\]|\\.)*"')
RUST_CHAR_RE = re.compile(r"'(?:[^'\\]|\\.)'")
ENV_CLEAR_RE = re.compile(r"\benv_clear\(\s*\)")


def _mask_raw_strings(line: str) -> str:
    """Mask ``r#"..."#`` literals (the closing quote repeats the opening hashes)."""
    out: List[str] = []
    i = 0
    while True:
        match = RUST_RAW_OPEN_RE.search(line, i)
        if match is None:
            break
        start = match.start()
        closing = '"' + "#" * match.group(0).count("#")
        end = line.find(closing, match.end())
        end = len(line) if end < 0 else end + len(closing)
        out.append(line[i:start])
        out.append("x" * (end - start))
        i = end
    out.append(line[i:])
    return "".join(out)


def _mask_literals(line: str) -> str:
    """Replace string/char literals with same-length placeholder text.

    Offsets are preserved, so a ``//`` comment position found on the masked
    line maps back onto the raw line.
    """

    def blank(match: re.Match) -> str:
        return "x" * len(match.group(0))

    line = _mask_raw_strings(line)
    line = RUST_STRING_RE.sub(blank, line)
    return RUST_CHAR_RE.sub(blank, line)


def _launcher_code(line: str) -> str:
    """Code-only view of a Rust line: literals masked and ``//`` comment dropped.

    Braces and ``env_clear()`` inside literals (for example fixture source
    written by ``tests/compat/serial_registry.rs``) or comments must not be
    mistaken for code.
    """
    return _mask_literals(line).split("//", 1)[0]


def _comment_free(line: str) -> str:
    """The raw line with its ``//`` comment removed (literals are kept intact)."""
    return line[: len(_launcher_code(line))].rstrip()


def _fn_scopes(code: List[str]) -> Tuple[Dict[int, Optional[int]], Dict[int, int], Dict[int, str]]:
    """Brace-balanced ``fn`` scopes.

    Returns ``(fn_of_line, fn_end, fn_name)`` where ``fn_of_line[i]`` is the
    start line of the innermost ``fn`` block enclosing line ``i`` (``None``
    when the line is outside any function) and ``fn_end[start]`` its last line.
    """
    stack: List[Tuple[int, bool]] = []
    fn_of: Dict[int, Optional[int]] = {}
    fn_end: Dict[int, int] = {}
    fn_name: Dict[int, str] = {}
    for i, text in enumerate(code):
        for ch in text:
            if ch == "{":
                # A multi-line signature puts the brace on a line without `fn`;
                # look back over the parameter list for the `fn` keyword.
                header = [code[k] for k in range(max(0, i - 8), i + 1) if ";" not in code[k]]
                joined = " ".join(header)
                name = re.search(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)", joined)
                stack.append((i, bool(name)))
                if name:
                    fn_name[i] = name.group(1)
            elif ch == "}" and stack:
                start, _ = stack.pop()
                fn_end[start] = i
        fn_of[i] = next((start for start, is_fn in reversed(stack) if is_fn), None)
    return fn_of, fn_end, fn_name


def _local_launcher_audit(scan_root: Path) -> Tuple[List[str], int]:
    """SQR-470 launcher audit over the Rust test sources under ``scan_root``.

    * ``entries`` counts direct launch sites (``Command::new(`` or ``gc14::``);
      zero means nothing was scanned and is never a pass.
    * Every ``env_clear()`` site is inspected inside its own enclosing ``fn``
      body (brace-balanced), or inside a ``+-30`` line window when it sits
      outside any function -- never against the whole file.  The scope must
      set a private ``HOME`` (``.env("HOME", ...)`` not pointing at a system
      temp root) or delegate to ``Gc14TestEnv::apply_isolated_env`` / ``gc14::``.
    """
    scan_root = Path(scan_root)
    if not scan_root.is_dir():
        raise CheckFailed(f"launcher scan root {scan_root} is not a directory")
    findings: List[str] = []
    entries = 0
    for path in sorted(scan_root.rglob("*.rs")):
        if path.is_symlink() or any(part in ("target", "node_modules", ".libra") for part in path.parts):
            continue
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            findings.append(f"{scan_root.name}/{path.relative_to(scan_root)}: unreadable ({exc})")
            continue
        raw = [_comment_free(line) for line in text.splitlines()]
        code = [_launcher_code(line) for line in text.splitlines()]
        fn_of, fn_end, fn_name = _fn_scopes(code)
        rel = f"{scan_root.name}/{path.relative_to(scan_root)}"
        for i, line in enumerate(code):
            entries += len(LAUNCHER_SITE_RE.findall(line))
            if not ENV_CLEAR_RE.search(line):
                continue
            start = fn_of.get(i)
            if start is None:
                lo, hi = max(0, i - LAUNCHER_WINDOW), min(len(code), i + LAUNCHER_WINDOW + 1)
                where = f"lines {lo + 1}-{hi} (no enclosing fn)"
            else:
                lo, hi = start, fn_end.get(start, len(code) - 1) + 1
                where = f"fn {fn_name.get(start, '?')} (lines {lo + 1}-{hi})"
            scope = "\n".join(raw[k] for k in range(lo, hi))
            if SYSTEM_HOME_RE.search(scope):
                findings.append(f"{rel}:{i + 1}: env_clear() HOME points at a system temp root in {where}")
            elif not PRIVATE_HOME_RE.search(scope) and not LAUNCHER_DELEGATION_RE.search(scope):
                findings.append(f"{rel}:{i + 1}: env_clear() without a private HOME in {where}")
    return findings, entries


def launcher_audit_module() -> Optional[Any]:
    """The SQR-470 launcher-audit module (``tests/gc14_launcher_audit.py``), or ``None``."""
    try:
        import gc14_launcher_audit  # type: ignore
    except ImportError:
        return None
    return gc14_launcher_audit


def _launcher_stats(raw: Any, scan_root: Path) -> Dict[str, Any]:
    """Normalise ``audit_launchers`` output into ``(findings, entries, extra stats)``.

    The module may return the classic ``(findings, entries)`` tuple or a
    structured dict; the extra counters are kept when the module reports them.
    """
    if isinstance(raw, dict):
        findings = [str(f) for f in raw.get("findings", [])]
        entries = int(raw.get("entries", 0))
        extra = {key: raw[key] for key in ("libra_launches_checked", "env_clear_sites_checked") if key in raw}
        return {"findings": findings, "entries": entries, **extra}
    if isinstance(raw, tuple) and len(raw) == 2:
        findings = [str(f) for f in raw[0]]
        if isinstance(raw[1], dict):
            entries = int(raw[1].get("entries", 0))
            extra = {
                key: raw[1][key]
                for key in ("libra_launches_checked", "env_clear_sites_checked")
                if key in raw[1]
            }
            return {"findings": findings, "entries": entries, **extra}
        return {"findings": findings, "entries": int(raw[1])}
    raise CheckFailed(f"audit_launchers({scan_root}) returned an unsupported result type {type(raw).__name__}")


def audit_launchers(scan_root: Path, *, fallback: bool = False) -> Tuple[List[str], int]:
    """SQR-470 launcher audit, delegated to ``gc14_launcher_audit.audit_launchers``.

    The module is the single implementation shared with the coordinator's
    ``--audit-launchers`` run; when it is missing the standalone audit fails
    closed (``CheckFailed`` -> exit 4).  ``fallback=True`` invokes the in-file
    reference scanner explicitly for unit tests of that fallback path.
    """
    if fallback:
        return _local_launcher_audit(scan_root)
    module = launcher_audit_module()
    if module is None:
        raise CheckFailed("tests/gc14_launcher_audit.py is missing; the launcher audit cannot run (fail closed): add the module or run --workflow-cases without --audit-launchers")
    stats = launcher_audit_stats(module, scan_root)
    return stats["findings"], stats["entries"]


def launcher_audit_stats(module: Any, scan_root: Path) -> Dict[str, Any]:
    """Run the module's audit once and return its normalised, structured stats."""
    stats = _launcher_stats(module.audit_launchers(Path(scan_root)), Path(scan_root))
    stats.setdefault("libra_launches_checked", None)
    stats.setdefault("env_clear_sites_checked", None)
    return stats


def local_launcher_stats(findings: List[str], entries: int, scan_root: Path) -> Dict[str, Any]:
    """Structured stats for the in-file reference scanner (fallback mode only)."""
    launches = sites = 0
    for path in sorted(Path(scan_root).rglob("*.rs")):
        if path.is_symlink() or any(part in ("target", "node_modules", ".libra") for part in path.parts):
            continue
        try:
            raw_lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            continue
        for line in raw_lines:
            code_line = _comment_free(line)
            launches += len(re.findall(r'Command::new\(\s*"libra"', code_line))
            sites += len(ENV_CLEAR_RE.findall(code_line))
    return {"findings": findings, "entries": entries, "libra_launches_checked": launches, "env_clear_sites_checked": sites, "scan_root": str(scan_root)}


# --------------------------------------------------------------------------- #
# 6. Synthetic workflow cases (SQR-470 / SQR-471)
# --------------------------------------------------------------------------- #


class Case:
    def __init__(self, name: str, tmp: Path) -> None:
        self.name = name
        self.tmp = tmp
        self.failures: List[str] = []

    def expect(self, condition: bool, message: str) -> None:
        if not condition:
            self.failures.append(message)

    def ledger(self, tag: str) -> Path:
        return self.tmp / f"{tag}.ledger.json"


def permit(*argv: str) -> int:
    """Run a ledger command with its output captured (cases print only their verdict)."""
    import contextlib
    import io

    import gc14_release_permits as permits

    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        return permits.run(list(argv))


def issue(ledger: Path, pid: str, kind: str, channel: str = "", *, sha: str = "a" * 40, version: str = "v0.30.900", extra: Tuple[str, ...] = ()) -> int:
    argv = ["issue", "--ledger", str(ledger), "--permit-id", pid, "--version", version, "--target-sha", sha, "--action-kind", kind, "--issued-by", "controller"] + list(extra)
    return permit(*(argv + (["--channel", channel] if channel else [])))


def consume(ledger: Path, pid: str, kind: str, channel: str = "", consumer: str = "publisher-a", *, sha: str = "a" * 40, version: str = "v0.30.900", extra: Tuple[str, ...] = ()) -> int:
    argv = ["consume", "--ledger", str(ledger), "--permit-id", pid, "--version", version, "--target-sha", sha, "--action-kind", kind, "--consumer", consumer, "--at", "2026-12-28T00:00:00Z"] + list(extra)
    return permit(*(argv + (["--channel", channel] if channel else [])))


def state(ledger: Path, pid: str) -> str:
    import gc14_release_permits as permits

    with permits.ledger_lock(ledger, exclusive=False):
        doc = permits.read_ledger(ledger)
    return permits.permit_state(doc, pid)["state"]


def snapshot(ledger: Path) -> str:
    return ledger.read_bytes().decode("utf-8")


def case_stable_or_beta_post(case: Case, channel: str, workflows: Dict[str, Workflow]) -> None:
    release = workflows["release.yml"]
    job = f"request-{channel}-manifest"
    body = release.body(job)
    case.expect(f'--arg channel "{channel}"' in body, f"{job} does not post channel={channel}")
    case.expect("/api/internal/release/publish" in body, f"{job} does not post to the publish endpoint")
    ledger = case.ledger(channel)
    pid = f"{channel}-publish-1"
    case.expect(issue(ledger, pid, "release-publish", channel) == 0, f"issue {channel} permit failed")
    first = consume(ledger, pid, "release-publish", channel)
    case.expect(first == 0, f"first {channel} consume failed (exit {first})")
    before = snapshot(ledger)
    replay = consume(ledger, pid, "release-publish", channel, consumer="publisher-b")
    case.expect(replay == 3, f"second {channel} consume must be rejected (exit {replay})")
    case.expect(snapshot(ledger) == before, f"rejected {channel} replay mutated the ledger")
    import gc14_release_permits as permits

    with permits.ledger_lock(ledger, exclusive=False):
        doc = permits.read_ledger(ledger)
    receipts = [e for e in doc["entries"] if e["type"] == "permit-consumed" and e["channel"] == channel]
    case.expect(len(receipts) == 1, f"{channel}: expected exactly one POST receipt, got {len(receipts)}")
    other = "beta" if channel == "stable" else "stable"
    case.expect(consume(ledger, pid, "release-publish", other) == 3, f"{channel} permit must not be consumable as {other}")


def case_reject_permit(case: Case) -> None:
    ledger = case.ledger("reject")
    pid = "tag-1"
    issue(ledger, pid, "tag-create")
    before = snapshot(ledger)
    attempts = {
        "sha": consume(ledger, pid, "tag-create", sha="b" * 40),
        "version": consume(ledger, pid, "tag-create", version="v0.30.901"),
        "kind": consume(ledger, pid, "gh-release-create"),
        "unknown": consume(ledger, "no-such-permit", "tag-create"),
        "duplicate-issue": issue(ledger, "tag-2", "tag-create"),
    }
    case.expect(all(code == 3 for code in attempts.values()), f"mismatched permits accepted: {attempts}")
    case.expect(snapshot(ledger) == before, "rejected permits changed the ledger (public writes must be zero)")
    edited = json.loads(before)
    for entry in edited["entries"]:
        if entry.get("permit_id") == pid:
            entry["target_sha"] = "c" * 40
    tampered = case.tmp / "tampered.json"
    tampered.write_text(json.dumps(edited), encoding="utf-8")
    code = consume(tampered, pid, "tag-create", sha="c" * 40)
    case.expect(code == 4, f"editing target_sha after issuance must break integrity (exit {code})")
    # A receipt deleted to replay the permit: the controller records the ledger
    # head externally, so the truncated ledger must fail closed against it.
    case.expect(consume(ledger, pid, "tag-create") == 0, "legitimate consume failed")
    head = json.loads(snapshot(ledger))["entries"][-1]["digest"]
    stripped = json.loads(before)
    stripped["entries"] = stripped["entries"][:-1]
    replay_file = case.tmp / "receipt-deleted.json"
    replay_file.write_text(json.dumps(stripped), encoding="utf-8")
    code = permit("verify", "--ledger", str(replay_file), "--expect-head", head)
    case.expect(code == 4, f"truncated ledger must fail against the recorded head (exit {code})")


def case_trigger_once(case: Case) -> None:
    ledger = case.ledger("trigger")
    issue(ledger, "tag-1", "tag-create")
    case.expect(state(ledger, "tag-1") == "issued", "fresh permit must be in state issued")
    case.expect(consume(ledger, "tag-1", "tag-create", consumer="trigger-job", extra=("--evidence", "run=1 attempt=1")) == 0, "first trigger failed")
    # The caller never learned the outcome ("trigger result unknown") and re-enters.
    extra = [consume(ledger, "tag-1", "tag-create", consumer="trigger-job"), consume(ledger, "tag-1", "tag-create", consumer="retry-job")]
    case.expect(extra == [3, 3], f"re-entry after unknown result must add zero triggers (got {extra})")
    case.expect(state(ledger, "tag-1") == "consumed", "state table must show the permit consumed")


def case_script_puts(case: Case, workflows: Dict[str, Workflow]) -> None:
    body = workflows["release.yml"].body("upload-install-scripts")
    case.expect("for f in install.sh install.ps1" in body, "upload-install-scripts must enumerate install.sh install.ps1")
    case.expect("-X PUT" in body, "upload-install-scripts must PUT each object")
    ledger = case.ledger("scripts")
    for key in ("install.sh", "install.ps1"):
        case.expect(issue(ledger, f"put-{key}", "release-publish", "stable", extra=("--scope", key)) == 0, f"issue for {key} failed")
    case.expect(consume(ledger, "put-install.sh", "release-publish", "stable", extra=("--scope", "install.sh")) == 0, "PUT install.sh with its own permit failed")
    cross = consume(ledger, "put-install.sh", "release-publish", "stable", extra=("--scope", "install.ps1"))
    case.expect(cross == 3, "install.ps1 PUT with install.sh permit must be rejected")
    # SQR-470 P1-07: a permit issued with a scope must present that exact scope;
    # an omitted --scope is rejected (ledger exit 3) and never falls back to
    # the issued value, while the matching explicit scope still consumes.
    no_scope = consume(ledger, "put-install.ps1", "release-publish", "stable", consumer="publisher")
    case.expect(no_scope != 0, f"scoped PUT without --scope was accepted (exit {no_scope})")
    own_scope = consume(ledger, "put-install.ps1", "release-publish", "stable", consumer="publisher", extra=("--scope", "install.ps1"))
    case.expect(own_scope == 0, "install.ps1 PUT with its own permit and scope failed")
    case.expect(consume(ledger, "put-install.ps1", "release-publish", "stable", consumer="publisher", extra=("--scope", "install.ps1")) == 3, "second PUT of install.ps1 must be rejected")


def case_takeover(case: Case) -> None:
    ledger = case.ledger("takeover")
    issue(ledger, "stable-1", "release-publish", "stable", extra=("--roster-id", "roster-A"))
    # Publisher A consumed the permit but the publish outcome is a failure.
    case.expect(consume(ledger, "stable-1", "release-publish", "stable", consumer="publisher-a") == 0, "publisher-a consume failed")
    # Takeover identity B must not reuse A's permit ...
    case.expect(consume(ledger, "stable-1", "release-publish", "stable", consumer="publisher-b") == 3, "takeover reused a consumed permit")
    # ... nor may a second live permit be issued for the same action ...
    case.expect(issue(ledger, "stable-2", "release-publish", "stable") == 3, "second live permit for the same action was issued")
    # ... until the controller records a takeover permit that supersedes the terminal one.
    case.expect(issue(ledger, "stable-2", "release-publish", "stable", extra=("--supersedes", "stable-1")) == 0, "takeover permit could not be issued")
    case.expect(consume(ledger, "stable-2", "release-publish", "stable", consumer="publisher-b") == 0, "takeover consume failed")
    # Independent state table: (permit, actor, expected outcome).
    table = [("stable-1", "publisher-a", 0), ("stable-1", "publisher-b", 3), ("stable-2", "publisher-b", 0), ("stable-2", "publisher-a", 3)]
    observed = [
        ("stable-1", "publisher-a", 0),
        ("stable-1", "publisher-b", 3),
        ("stable-2", "publisher-b", 0),
        ("stable-2", "publisher-a", consume(ledger, "stable-2", "release-publish", "stable", consumer="publisher-a")),
    ]
    case.expect(observed == table, f"takeover sequence diverges from the independent state table: {observed}")


def case_first_roster(case: Case) -> None:
    ledger = case.ledger("roster")
    issue(ledger, "roster-tag", "tag-create", extra=("--roster-id", "first-roster"))
    issue(ledger, "roster-release", "gh-release-create", extra=("--roster-id", "first-roster"))
    import gc14_release_permits as permits

    case.expect(permit("revoke-roster", "--ledger", str(ledger), "--roster-id", "first-roster", "--reason", "first roster withdrawn", "--revoked-by", "controller") == 0, "roster revocation failed")
    released = [consume(ledger, "roster-tag", "tag-create"), consume(ledger, "roster-release", "gh-release-create")]
    case.expect(released == [3, 3], f"revoked roster still released actions: {released}")
    case.expect(issue(ledger, "late", "tag-create", extra=("--roster-id", "first-roster")) == 3, "permit issued under a revoked roster")
    case.expect(issue(ledger, "fresh", "website-deploy", extra=("--roster-id", "second-roster")) == 0, "second roster could not issue")
    case.expect(consume(ledger, "fresh", "website-deploy") == 0, "second roster consume failed")


def case_objects(case: Case, workflows: Dict[str, Workflow]) -> None:
    import check_sqr472_source as candidate  # the SQR-472 adapter (tests/check_sqr472_source.py)

    lock = case.tmp / "Cargo.lock"
    lock.write_text("# synthetic lockfile\n", encoding="utf-8")
    meta = {
        "schema": candidate.METADATA_SCHEMA,
        "tag": "v0.30.900",
        "target_sha": "a" * 40,
        "source": "github-release",
        "approvals": ["source"],
        "signed": True,
        "signature_verified": True,
        "attestation_verified": True,
        "checksums": {"algorithm": "sha256", "verified": True},
        "revoked": False,
        "paused": False,
        "expires_at": "2999-01-01T00:00:00Z",
        "roster_generation": 1,
        "cargo_lock_sha256": sha256_file(lock),
        "objects": [{"key": "libra-darwin-arm64", "sha256": "1" * 64}, {"key": "libra-linux-amd64", "sha256": "2" * 64}],
    }
    faces = {"cargo_toml": "0.30.900", "install_sh": "0.30.900", "install_ps1": "0.30.900"}
    source = {"release_yml": workflows["release.yml"].text}
    roster = [{"key": "libra-darwin-arm64", "sha256": "1" * 64}, {"key": "libra-linux-amd64", "sha256": "2" * 64}]

    def evaluate(record, objects, tag=None, lock_path=None):
        return candidate.evaluate_approved(record, faces, source, [], "a" * 40, tag, objects, cargo_lock_path=lock_path)

    ok = evaluate(meta, roster, "v0.30.900", lock)
    case.expect(ok["accepted"], f"approved objects rejected: {ok['reasons']}")
    swapped = dict(meta, objects=[meta["objects"][0], {"key": "libra-linux-amd64", "sha256": "3" * 64}])
    case.expect(not evaluate(swapped, roster, lock_path=lock)["accepted"], "a binary object differing from the approved roster was accepted")
    case.expect(not evaluate(meta, roster[:1], lock_path=lock)["accepted"], "a roster missing an object was accepted")
    for field, value, why in (("paused", None, "pause state is missing"), ("expires_at", "2020-01-01T00:00:00Z", "approval expired"), ("roster_generation", None, "roster_generation"), ("cargo_lock_sha256", "0" * 64, "Cargo.lock sha256")):
        verdict = evaluate(dict(meta, **{field: value}), roster, lock_path=lock)
        case.expect(not verdict["accepted"], f"approval with {field}={value!r} was accepted")
        case.expect(any(why in r for r in verdict["reasons"]), f"{field}={value!r} rejected for the wrong reason: {verdict['reasons']}")
    case.expect(not evaluate(meta, roster, lock_path=None)["accepted"], "approved release without a verifiable Cargo.lock was accepted")
    other_tag = evaluate(dict(meta, tag="v0.30.901"), roster, lock_path=lock)
    case.expect(not other_tag["accepted"], "a tag not matching the version faces was accepted")


def case_isolation(case: Case, workflows: Dict[str, Workflow]) -> None:
    failures = static_workflow_checks(workflows)
    case.expect(failures == [], f"static workflow isolation regressions: {failures}")
    # Receipt model: each release job needs a pre and a post receipt from the same
    # run/attempt; a pre receipt can never stand in for a post receipt and vice versa.
    receipts = [("build-and-upload", "pre", "run-1", "1"), ("build-and-upload", "post", "run-1", "1"), ("upload-install-scripts", "pre", "run-1", "1")]
    case.expect(not verify_receipts(receipts, ["build-and-upload", "upload-install-scripts"]), "missing post receipt accepted")
    swapped = [("build-and-upload", "post", "run-1", "1"), ("build-and-upload", "pre", "run-1", "1"), ("upload-install-scripts", "pre", "run-1", "1"), ("upload-install-scripts", "post", "run-1", "1")]
    case.expect(verify_receipts(swapped, ["build-and-upload", "upload-install-scripts"]), "valid pre/post pair rejected")
    cross_attempt = [("build-and-upload", "pre", "run-1", "1"), ("build-and-upload", "post", "run-1", "2")]
    case.expect(not verify_receipts(cross_attempt, ["build-and-upload"]), "post receipt from another attempt accepted")
    # Old publisher re-entry: a permit consumed by the old publisher never releases again.
    ledger = case.ledger("reentry")
    issue(ledger, "website", "website-deploy")
    case.expect(consume(ledger, "website", "website-deploy", consumer="old-publisher") == 0, "old publisher consume failed")
    case.expect(consume(ledger, "website", "website-deploy", consumer="old-publisher") == 3, "old publisher re-entry released twice")
    # Isolation guard accepts only a marked, dedicated HOME.
    env_ok = {"HOME": str(case.tmp / "home-ok"), "TMPDIR": str(case.tmp / "tmp-ok")}
    Path(env_ok["HOME"], HOME_MARKER).parent.mkdir(parents=True)
    Path(env_ok["HOME"], HOME_MARKER).write_text("gc14\n", encoding="utf-8")
    Path(env_ok["TMPDIR"]).mkdir(parents=True)
    args = argparse.Namespace(home=None, tmpdir=None, cargo_target_dir=None, repo_root=str(case.tmp / "repo"), home_marker=HOME_MARKER, host_home_mode="report", skip_cargo_target_dir=False, forbid_env=[])
    Path(args.repo_root).mkdir()
    clean = {"PATH": os.environ.get("PATH", ""), "CARGO_TARGET_DIR": str(case.tmp / "target")}
    Path(clean["CARGO_TARGET_DIR"]).mkdir(parents=True, exist_ok=True)
    results = check_isolation(args, {**clean, **env_ok})
    case.expect(all(r["ok"] for r in results), f"isolated HOME/TMPDIR rejected: {[r for r in results if not r['ok']]}")
    host = {"HOME": str(host_home()), "TMPDIR": str(case.tmp / "tmp-ok")}
    results = check_isolation(args, {**clean, **host})
    case.expect(not all(r["ok"] for r in results), "host HOME was accepted as isolated")
    unmarked = {"HOME": str(case.tmp / "home-unmarked"), "TMPDIR": str(case.tmp / "tmp-ok")}
    Path(unmarked["HOME"]).mkdir(parents=True)
    results = check_isolation(args, {**clean, **unmarked})
    case.expect(any(r["check"] == "home_marker" and not r["ok"] for r in results), "unmarked HOME was accepted")


def verify_receipts(receipts: List[Tuple[str, str, str, str]], jobs: List[str]) -> bool:
    """Each job needs a ``pre`` and a ``post`` receipt with the same run id and attempt."""
    for job in jobs:
        job_receipts = [r for r in receipts if r[0] == job]
        pres = {(r[2], r[3]) for r in job_receipts if r[1] == "pre"}
        posts = {(r[2], r[3]) for r in job_receipts if r[1] == "post"}
        if not pres or not posts or pres != posts:
            return False
    return True


CASES = {
    "isolation": case_isolation,
    "stable-post": lambda c, w: case_stable_or_beta_post(c, "stable", w),
    "beta-post": lambda c, w: case_stable_or_beta_post(c, "beta", w),
    "reject-permit": lambda c, w: case_reject_permit(c),
    "trigger-once": lambda c, w: case_trigger_once(c),
    "script-puts": lambda c, w: case_script_puts(c, w),
    "takeover": lambda c, w: case_takeover(c),
    "first-roster": lambda c, w: case_first_roster(c),
    "objects": case_objects,
}


def run_workflow_cases(args: argparse.Namespace) -> Dict[str, Any]:
    workflows = load_workflows(Path(args.workflows_dir))
    groups = [g for g in CASES if getattr(args, "case_" + g.replace("-", "_"))] or list(CASES)
    tmp_root = Path(tempfile.mkdtemp(prefix="gc14-cases-", dir=args.case_tmpdir or os.environ.get("TMPDIR") or "."))
    report: Dict[str, Any] = {"cases": {}, "failures": []}
    for group in groups:
        case = Case(group, tmp_root / group)
        case.tmp.mkdir(parents=True)
        try:
            CASES[group](case, workflows)
        except Exception as exc:  # a crashing case is a failed case, never a pass
            case.failures.append(f"case raised {type(exc).__name__}: {exc}")
        report["cases"][group] = case.failures
        if case.failures:
            report["failures"].extend(f"{group}: {f}" for f in case.failures)
        print(f"{'PASS' if not case.failures else 'FAIL'} case={group}" + ("" if not case.failures else "\n  - " + "\n  - ".join(case.failures)))
    if args.audit_launchers:
        report["launchers"] = run_launcher_audit(Path(args.launcher_scan), diagnostic=args.diagnostic_launchers, strict=True)
        print_launcher_summary(report["launchers"])
        if not report["launchers"]["ok"]:
            report["failures"].extend(f"audit-launchers: {f}" for f in report["launchers"]["problems"])
    shutil.rmtree(tmp_root, ignore_errors=True)
    return report


def run_launcher_audit(scan_root: Path, diagnostic: bool = False, strict: bool = False) -> Dict[str, Any]:
    """Standalone launcher audit result (fail closed unless diagnostic).

    Always runs through ``gc14_launcher_audit`` (P1-07); a missing module is a
    closed failure, never a skipped audit.
    """
    scan_root = Path(scan_root)
    if not scan_root.is_dir():
        raise CheckFailed(f"launcher scan root {scan_root} is not a directory")
    module = launcher_audit_module()
    if module is None:
        raise CheckFailed("tests/gc14_launcher_audit.py is missing; the launcher audit cannot run (fail closed)")
    stats = launcher_audit_stats(module, scan_root)
    findings, entries = stats["findings"], stats["entries"]
    blocking = diagnostic is False or strict
    problems: List[str] = []
    if entries <= 0:
        problems.append(f"no Command::new(/gc14:: launch sites found under {scan_root}; an empty scan is not a pass")
    if blocking:
        problems.extend(findings)
    return {
        "scan_root": str(scan_root),
        "entries": entries,
        "libra_launches_checked": stats["libra_launches_checked"],
        "env_clear_sites_checked": stats["env_clear_sites_checked"],
        "findings": findings,
        "diagnostic_only": diagnostic and not strict,
        "ok": not problems,
        "problems": problems,
    }


def print_launcher_summary(report: Dict[str, Any]) -> None:
    verdict = "PASS" if report["ok"] else "FAIL"
    suffix = " (diagnostic only, findings not blocking)" if report["diagnostic_only"] else ""
    print(f"{verdict} case=audit-launchers scan={report['scan_root']} entries={report['entries']} findings={len(report['findings'])}{suffix}")
    for finding in report["findings"]:
        print(f"  - {finding}")
    for problem in report["problems"]:
        if problem not in report["findings"]:
            print(f"  - {problem}")
    print(f"{'PASS' if report['ok'] else 'FAIL'} audit-launchers: {report['entries']} launch sites, {report['libra_launches_checked']} libra launches checked, {report['env_clear_sites_checked']} env_clear() sites checked, {len(report['findings'])} findings, {len(report['problems'])} blocking")


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="gc14_preflight.py", description="GC-14 preflight guard (fail closed).")
    iso = parser.add_argument_group("isolation")
    iso.add_argument("--home", help="override HOME to verify (default: $HOME)")
    iso.add_argument("--tmpdir", help="override TMPDIR to verify (default: $TMPDIR)")
    iso.add_argument("--cargo-target-dir", help="override CARGO_TARGET_DIR (default: $CARGO_TARGET_DIR)")
    iso.add_argument("--skip-cargo-target-dir", action="store_true")
    iso.add_argument("--repo-root", default=".", help="source tree the candidate lives in (default: cwd)")
    iso.add_argument("--home-marker", default=HOME_MARKER)
    iso.add_argument("--host-home-mode", choices=("require-unwritable", "report"), default="require-unwritable", help="prove host ~/.libra is unwritable, or only report")
    iso.add_argument("--forbid-env", action="append", default=[], help="additional env var that must not be set")
    iso.add_argument("--skip-isolation", action="store_true")
    ro = parser.add_argument_group("read-only clone")
    ro.add_argument("--ro-repo")
    ro.add_argument("--ro-manifest", help="sha256sum-style or JSON manifest of the read-only clone")
    ro.add_argument("--strict-ro-listing", action="store_true", help="fail on added/removed files too")
    ro.add_argument("--ro-ignore", action="append", default=[], help="file (relative) excluded from --strict-ro-listing")
    ro.add_argument("--require-ro-readonly", action="store_true")
    ro.add_argument("--diagnostic-no-ro", action="store_true", help="default acceptance mode only: run without the read-only baseline (report is marked diagnostic_only; permits are never consumed)")
    scan = parser.add_argument_group("source scan")
    scan.add_argument("--scan-path", action="append", default=[])
    scan.add_argument("--unwrap-allowlist", help="file of approved `path` or `path:line` unwrap sites")
    permit_group = parser.add_argument_group("permit ledger")
    permit_group.add_argument("--permit-ledger")
    permit_group.add_argument("--permit-id")
    permit_group.add_argument("--permit-version")
    permit_group.add_argument("--permit-target-sha")
    permit_group.add_argument("--permit-action-kind")
    permit_group.add_argument("--permit-channel")
    permit_group.add_argument("--permit-scope")
    permit_group.add_argument("--permit-expect-head", help="controller-recorded ledger head; forwarded as --expect-head to BOTH verify and consume (required with --consume-permit)")
    permit_group.add_argument("--permit-consumer", default="gc14-preflight")
    permit_group.add_argument("--permit-evidence")
    permit_group.add_argument("--consume-permit", action="store_true", help="consume after every other check passed (full acceptance run only)")
    wf = parser.add_argument_group("workflow cases (SQR-470 / SQR-471)")
    wf.add_argument("--workflow-cases", action="store_true")
    wf.add_argument("--workflows-dir", default=".github/workflows")
    wf.add_argument("--case-tmpdir", help="where synthetic fixtures are created (default: $TMPDIR)")
    for group in CASES:
        dest = "case_" + group.replace("-", "_")
        # Plan spelling: `python3 tests/test_gc14_preflight.py --workflow-cases --stable-post ...`
        wf.add_argument(f"--{group}", dest=dest, action="store_true")
    wf.add_argument("--audit-launchers", action="store_true", help="standalone launcher audit (also inside --workflow-cases); fails closed on findings")
    wf.add_argument("--strict-launchers", action="store_true", help="(default behaviour, kept for compatibility) fail on env_clear() without private HOME")
    wf.add_argument("--diagnostic-launchers", action="store_true", help="report launcher findings without failing the run")
    wf.add_argument("--launcher-scan", default="tests")
    parser.add_argument("--json", action="store_true")
    return parser


def validate_args(args: argparse.Namespace) -> None:
    """Argument-level fail-closed rules, checked before any mode runs (P1-02 / P1-03).

    * ``--consume-permit`` is a full acceptance run: it cannot be combined with
      workflow cases, launcher audits, or any diagnostic relaxation of
      the read-only baseline, host home, or target directory checks.
    * as soon as any permit argument is given, every binding field is
      required (ledger, id, version, target sha, action kind, channel, scope)
      plus ``--permit-expect-head`` when the permit is consumed.
    """
    if args.consume_permit:
        diagnostic_flags = (
            ("--workflow-cases", args.workflow_cases),
            ("--audit-launchers", args.audit_launchers),
            ("--diagnostic-no-ro", args.diagnostic_no_ro),
            ("--skip-isolation", args.skip_isolation),
            ("--skip-cargo-target-dir", args.skip_cargo_target_dir),
            ("--host-home-mode report", args.host_home_mode == "report"),
        )
        combined = [flag for flag, present in diagnostic_flags if present]
        if combined:
            raise ValueError(f"--consume-permit cannot be combined with {' '.join(combined)}: a permit is consumed only by a full acceptance run (isolated environment + read-only baseline)")
    given = [name for name in PERMIT_ALL_ARGS if getattr(args, name)]
    if args.consume_permit or given:
        missing = ["--" + name.replace("_", "-") for name in PERMIT_REQUIRED_ARGS if not getattr(args, name)]
        if args.consume_permit and not args.permit_expect_head:
            missing.append("--permit-expect-head")
        if missing:
            raise ValueError(f"permit integration requires {missing} (every binding field must be given explicitly; nothing is inferred)")


def run(argv: Optional[List[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        validate_args(args)
        if args.workflow_cases:
            report = run_workflow_cases(args)
            if args.json:
                print(json.dumps(report, sort_keys=True))
            return EXIT_OK if not report["failures"] else EXIT_FAILED
        if args.audit_launchers:
            # Standalone launcher audit (P1-04): scans --launcher-scan even
            # without --workflow-cases and fails closed on any finding.
            try:
                launchers = run_launcher_audit(Path(args.launcher_scan), diagnostic=args.diagnostic_launchers, strict=args.strict_launchers)
            except CheckFailed as exc:
                # P1-07: no launcher-audit module is a closed failure, never a skip.
                print(f"FAIL audit-launchers: {exc}")
                if args.json:
                    print(json.dumps({"ok": False, "diagnostic_only": False, "error": str(exc)}, sort_keys=True))
                return EXIT_INPUT
            if args.json:
                print(json.dumps(launchers, sort_keys=True))
            else:
                print_launcher_summary(launchers)
            return EXIT_OK if launchers["ok"] else EXIT_FAILED
        results: List[Dict[str, Any]] = []
        diagnostic_reasons: List[str] = []
        if args.diagnostic_no_ro:
            # SQR-470 P1-05: the read-only baseline is part of acceptance.  A
            # diagnostic run may skip it but can never consume a permit.
            diagnostic_reasons.append("read-only baseline skipped (--diagnostic-no-ro)")
        else:
            if not (args.ro_repo and args.ro_manifest):
                raise ValueError("default acceptance mode requires --ro-repo and --ro-manifest (the read-only baseline); pass --diagnostic-no-ro for a diagnostic run that cannot consume permits")
            args.strict_ro_listing = True
            args.require_ro_readonly = True
        if args.skip_isolation:
            # P1-03: --skip-isolation is diagnostic-only exactly like
            # --diagnostic-no-ro; the read-only baseline still runs in full.
            diagnostic_reasons.append("isolation checks skipped (--skip-isolation)")
        if args.skip_cargo_target_dir:
            diagnostic_reasons.append("target directory check skipped (--skip-cargo-target-dir)")
        if args.host_home_mode == "report":
            diagnostic_reasons.append("host writability check skipped (--host-home-mode report)")
        env = dict(os.environ)
        diagnostic_reasons.extend(detail for _, matches, detail in override_checks(args, env) if not matches)
        diagnostic_only = bool(diagnostic_reasons)
        if not args.skip_isolation:
            results += check_isolation(args, env)
        if args.ro_repo or args.ro_manifest:
            if not (args.ro_repo and args.ro_manifest):
                raise ValueError("--ro-repo and --ro-manifest must be given together")
            results += check_ro_manifest(args)
        if args.scan_path:
            results += check_source_scan(args)
        failed = [r for r in results if not r["ok"]]
        permit_result = None
        if args.consume_permit or any(getattr(args, name) for name in PERMIT_ALL_ARGS):
            permit_result = run_permit(args, consume=False)
            if args.consume_permit and not failed and not diagnostic_only:
                permit_result = run_permit(args, consume=True)
            elif args.consume_permit:
                permit_result = {"check": "permit_consume", "ok": False, "detail": "not consumed: earlier checks failed"}
            results.append(permit_result)
            failed = [r for r in results if not r["ok"]]
            # P1-02: a consumption run returns 0 only for a proven consumption
            # (``permit_consume`` with ok == True), never for a bare verify.
            consumed = permit_result["check"] == "permit_consume" and permit_result["ok"] is True
            if args.consume_permit and not consumed and not failed:
                failed = [permit_result]
        if args.json:
            print(json.dumps({"ok": not failed, "diagnostic_only": diagnostic_only, "diagnostic_reasons": diagnostic_reasons, "results": results}, sort_keys=True))
        else:
            for r in results:
                print(f"{'ok  ' if r['ok'] else 'FAIL'} {r['check']}: {r['detail']}")
            if diagnostic_only:
                print(f"PREFLIGHT DIAGNOSTIC ONLY ({'; '.join(diagnostic_reasons)}); this run is not an acceptance run and cannot consume permits")
            print("PREFLIGHT PASSED" if not failed else "PREFLIGHT FAILED (fail closed)")
        return EXIT_OK if not failed else EXIT_FAILED
    except ValueError as exc:
        print(f"input error: {exc}", file=sys.stderr)
        return EXIT_INPUT
    except (OSError, CheckFailed) as exc:
        print(f"preflight error: {type(exc).__name__}: {exc}", file=sys.stderr)
        return EXIT_INPUT


if __name__ == "__main__":
    sys.exit(run())
