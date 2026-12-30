#!/usr/bin/env python3
"""Static backend-accountability audit for integration tests (SQR-02 Wave 1).
Lives at ``tests/check_backend_test_accountability.py`` (moved from ``scripts/``); the
repository root is resolved as the parent of this ``tests/`` directory.

Audits three sources of truth for the `storage-sqlite` feature gate surface:
  1. Cargo.toml `[[test]]` stanzas (all integration targets + required-features).
  2. tests/INDEX.md (one row per target, per repository test-index contract).
  3. Every `.rs` file under `tests/` for `storage-sqlite` / `cfg_attr` / `cfg!` gates,
     resolved to the `[[test]]` target(s) whose Rust module tree compiles the file.

Verifies 1-to-1 sync with tests/backend-test-ledger.tsv and summarizes silent
test skips under `--no-default-features --features storage-redb,storage-queue`.

Python 3.9 compatible (no tomllib dependency; stdlib only).
"""

from __future__ import annotations

import argparse
import bisect
import collections
import csv
import io
import json
import os
from pathlib import Path
import re
import sys
from typing import Dict, Iterable, List, Optional, Sequence, Set, Tuple

LEDGER_COLUMNS = [
    "path",
    "target",
    "gate_scope",
    "gate_expr",
    "category",
    "redb_disposition",
    "owner_wave",
    "rationale",
]

VALID_CATEGORIES = {
    "sqlite-only-legacy",
    "needs-redb-port",
    "redb-covered",
    "feature-gated-ci",
    "excluded-external-sqlite",
    "cross-backend-equivalence",
    "redb-only",
}

VALID_SCOPES = {"target", "file", "module", "item", "runtime-cfg"}

VALID_DISPOSITIONS = {
    "runs-in-redb-partition",
    "feature-gated-in-ci",
    "sqlite-only-no-redb-tests",
    "runs-on-redb-with-cfg-branches",
    "dual-feature-ci-only",
    "retire-with-sqlite-after-equivalence",
    "runs-only-in-redb-partition",
    "compiles-zero-tests-in-both-partitions",
}

DEFAULT_LEDGER_REL = "tests/backend-test-ledger.tsv"
DEFAULT_REDB_FEATURES = ("storage-redb", "storage-queue")
# Pure `storage-sqlite` lane (compat-offline-core: default features).
DEFAULT_SQLITE_FEATURES = ("storage-sqlite",)
# Every storage-backend feature name that can appear in a `cfg(feature = ...)` gate.
BACKEND_FEATURE_NAMES = ("storage-sqlite", "storage-redb", "storage-queue")

REDB_ONLY_TARGET_RATIONALE = (
    'Root file carries #![cfg(feature = "storage-redb")] (compiles 0 tests under pure storage-sqlite; '
    "covered in storage-redb,storage-queue lane)"
)


def is_backend_predicate(pred: str) -> bool:
    """True when a cfg predicate text references a storage backend feature flag."""
    toks = tokenize_cfg(pred)
    for i, tok in enumerate(toks):
        if tok == "feature" and i + 2 < len(toks) and toks[i + 1] == "=" and toks[i + 2].strip('"') in BACKEND_FEATURE_NAMES:
            return True
    return False


def scan_crate_level_gates(text: str) -> List[str]:
    """Return normalized `#![cfg(...)]` predicates at crate level of a target root file."""
    masked = mask_rust(text)
    out: List[str] = []
    for _start_line, _end, raw_attr, is_inner, _sp, _ep in extract_attrs(masked, text):
        if not is_inner or not re.match(r"#!\s*\[\s*cfg\s*\(", raw_attr):
            continue
        for pred in extract_cfg_attr_predicates(raw_attr):
            out.append(normalize_expr(pred))
    return out


# ---------------------------------------------------------------------------
# Rust lexical masking & attribute extraction (comment/string/char safe)
# ---------------------------------------------------------------------------


_LEX_TOKEN_RE = re.compile(
    r'''//|/\*|(?<![A-Za-z0-9_])(?:br|r)(#*)"|(?<![A-Za-z0-9_])b"(?:\\[\s\S]|[^"\\])*"|"(?:\\[\s\S]|[^"\\])*"|'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])' '''.rstrip()
)
_NON_NL_RE = re.compile(r"[^\n]+")


def mask_rust(text: str) -> str:
    """Return same-length text with comments and string/char literals blanked.

    Uses regex jumping over non-token text so it stays fast on multi-MB test files.
    """
    out = []
    pos = 0
    n = len(text)

    def blank_seg(seg: str) -> str:
        return _NON_NL_RE.sub(lambda m: " " * len(m.group(0)), seg)

    while pos < n:
        m = _LEX_TOKEN_RE.search(text, pos)
        if not m:
            out.append(text[pos:])
            break
        s, e = m.start(), m.end()
        out.append(text[pos:s])
        tok = m.group(0)
        if tok == "//":
            nl = text.find("\n", e)
            end = n if nl == -1 else nl
            out.append(blank_seg(text[s:end]))
            pos = end
        elif tok == "/*":
            depth = 1
            j = e
            while j < n and depth > 0:
                nxt = text.find("*/", j)
                nxt_open = text.find("/*", j)
                if nxt == -1:
                    j = n
                    depth = 0
                    break
                if nxt_open != -1 and nxt_open < nxt:
                    depth += 1
                    j = nxt_open + 2
                else:
                    depth -= 1
                    j = nxt + 2
            out.append(blank_seg(text[s:j]))
            pos = j
        elif m.group(1) is not None and tok.endswith('"') and not tok.startswith('"') and not tok.startswith('b"'):
            # raw string with opening delimiter b?r(#*)" (group(1) captured '#'*)
            hashes = m.group(1)
            end_pat = '"' + hashes
            j = text.find(end_pat, e)
            end = n if j == -1 else j + len(end_pat)
            out.append(blank_seg(text[s:end]))
            pos = end
        elif tok.startswith('"') or tok.startswith('b"'):
            # complete non-raw string token (escapes handled by regex)
            out.append(blank_seg(text[s:e]))
            pos = e
        elif tok == '"':
            # fallback for unterminated or multi-line string starting with plain '"'
            j = e
            while j < n:
                if text[j] == "\\":
                    j += 2
                    continue
                if text[j] == '"':
                    j += 1
                    break
                j += 1
            out.append(blank_seg(text[s:j]))
            pos = j
        else:
            # char literal
            out.append(" " * (e - s))
            pos = e
    return "".join(out)


def extract_attrs(masked: str, raw: str) -> List[Tuple[int, int, str, bool, int, int]]:
    """Extract real outer/inner `#[...]` attributes from masked code.

    Returns (start_line, end_line, raw_attr_text, is_inner, start_pos, end_pos).
    """
    line_starts = [0]
    for m in re.finditer(r"\n", masked):
        line_starts.append(m.end())

    def lineno(pos: int) -> int:
        return bisect.bisect_right(line_starts, pos)

    n = len(masked)
    out: List[Tuple[int, int, str, bool, int, int]] = []
    for m in re.finditer(r"#!?\[", masked):
        i = m.start()
        is_inner = masked[m.start():m.end()].startswith("#![")
        j = m.end()
        depth = 1
        while j < n and depth > 0:
            ch = masked[j]
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
            j += 1
        out.append((lineno(i), lineno(j - 1), raw[i:j], is_inner, i, j))
    return out


# ---------------------------------------------------------------------------
# Cfg expression parser & evaluator
# ---------------------------------------------------------------------------

TOKEN_RE = re.compile(r'\s*([A-Za-z_][A-Za-z0-9_]*|"[^"]*"|[(),!=])')


def tokenize_cfg(s: str) -> List[str]:
    tokens: List[str] = []
    pos = 0
    while pos < len(s):
        m = TOKEN_RE.match(s, pos)
        if not m:
            break
        tokens.append(m.group(1))
        pos = m.end()
    return tokens


class CfgExpr:
    """Minimal Rust cfg predicate AST: feature, bare identifier, all/any/not."""

    def __init__(self, kind: str, value=None, children=None):
        self.kind = kind
        self.value = value
        self.children = children or []

    def eval(self, features: Set[str], unix: bool, debug_assertions: bool) -> bool:
        if self.kind == "feature":
            return self.value in features
        if self.kind == "bare":
            if self.value == "unix":
                return unix
            if self.value == "debug_assertions":
                return debug_assertions
            if self.value == "test":
                return True
            if self.value in ("windows", "target_os"):
                return False
            # Unknown predicates: optimistic True (may run); pessimism only for
            # feature flags, which are explicit here.
            return True
        if self.kind == "all":
            return all(c.eval(features, unix, debug_assertions) for c in self.children)
        if self.kind == "any":
            return any(c.eval(features, unix, debug_assertions) for c in self.children)
        if self.kind == "not":
            return not self.children[0].eval(features, unix, debug_assertions)
        return True


def parse_cfg(tokens: List[str], pos: int = 0) -> Tuple[CfgExpr, int]:
    tok = tokens[pos]
    if tok == "(":
        return parse_cfg(tokens, pos + 1)
    if pos + 1 < len(tokens) and tokens[pos + 1] == "(":
        children = []
        pos += 2
        while pos < len(tokens) and tokens[pos] != ")":
            child, pos = parse_cfg(tokens, pos)
            children.append(child)
            if pos < len(tokens) and tokens[pos] == ",":
                pos += 1
        pos += 1 if pos < len(tokens) and tokens[pos] == ")" else 0
        return CfgExpr(tok, children=children), pos
    if tok == "feature" and pos + 2 < len(tokens) and tokens[pos + 1] == "=":
        val = tokens[pos + 2].strip('"')
        return CfgExpr("feature", val), pos + 3
    return CfgExpr("bare", tok), pos + 1


def cfg_attr_enabled(inner_predicate: str, features: Set[str]) -> bool:
    toks = tokenize_cfg(inner_predicate)
    if not toks:
        return True
    expr, _ = parse_cfg(toks, 0)
    return expr.eval(features, unix=True, debug_assertions=True)


def attr_cfg_inner(attr_text: str) -> Optional[Tuple[str, str]]:
    """Return ('cfg'|'cfg_attr', predicate_string) for #[cfg(...)] / #[cfg_attr(...)]."""
    m = re.match(r"#!?\s*\[\s*(cfg_attr|cfg)\s*\(", attr_text)
    if not m:
        return None
    kind = m.group(1)
    open_idx = m.end() - 1
    depth = 0
    close_idx = -1
    for idx in range(open_idx, len(attr_text)):
        ch = attr_text[idx]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                close_idx = idx
                break
    if close_idx == -1:
        return kind, attr_text[open_idx + 1:-1]
    inner = attr_text[open_idx + 1:close_idx]
    if kind == "cfg_attr":
        # cfg_attr(<predicate>, <attrs...>) -> gate applies to the item if <predicate>
        # is false only for cfg_attr? No: cfg_attr(false, cfg(...)) does NOT disable.
        # Only the first argument is the condition; gate scope derives from nested
        # cfg(...) inside cfg_attr when the cfg_attr condition is true.
        # Tokenize up to the top-level comma to get condition.
        d = 0
        comma = -1
        for i2, ch in enumerate(inner):
            if ch in "([{":
                d += 1
            elif ch in ")]}":
                d -= 1
            elif ch == "," and d == 0:
                comma = i2
                break
        if comma != -1:
            return "cfg_attr", inner[:comma]
        return "cfg_attr", inner
    return "cfg", inner


def extract_cfg_attr_predicates(attr_text: str) -> List[str]:
    """For #[cfg_attr(cond, cfg(feature = ...))], return nested cfg predicates gated
    by cond; for #[cfg(pred)], return [pred]. Also handles cfg_attr(feature="storage-sqlite",
    allow(dead_code)) by reporting the outer predicate for accountability."""
    info = attr_cfg_inner(attr_text)
    if info is None:
        return []
    kind, inner = info
    if kind == "cfg":
        return [inner]
    # cfg_attr: look for cfg(...) in the attribute arguments
    preds: List[str] = []
    for m in re.finditer(r"\bcfg\s*\(", inner):
        start = m.end()
        depth = 1
        j = start
        while j < len(inner) and depth > 0:
            if inner[j] == "(":
                depth += 1
            elif inner[j] == ")":
                depth -= 1
            j += 1
        preds.append(inner[start:j - 1])
    if not preds:
        preds.append(inner)
    return preds


def normalize_expr(pred: str) -> str:
    s = re.sub(r"\s+", " ", pred).strip()
    s = re.sub(r"\s*=\s*", " = ", s)
    s = re.sub(r"\(\s+", "(", s)
    s = re.sub(r"\s+\)", ")", s)
    s = re.sub(r",\s*", ", ", s)
    return s


# ---------------------------------------------------------------------------
# Cargo.toml & tests/INDEX.md parsing
# ---------------------------------------------------------------------------

def _strip_toml_comment(line: str) -> str:
    in_str = False
    out = []
    i = 0
    while i < len(line):
        ch = line[i]
        if ch == '"' and (i == 0 or line[i - 1] != "\\"):
            in_str = not in_str
        if ch == "#" and not in_str:
            break
        out.append(ch)
        i += 1
    return "".join(out)


def parse_cargo_test_targets(cargo_text: str) -> List[dict]:
    targets: List[dict] = []
    cur: Optional[dict] = None
    pending_key: Optional[str] = None
    pending_val: List[str] = []
    in_array = False

    for raw_line in cargo_text.splitlines():
        line = _strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            if line == "[[test]]":
                cur = {}
                targets.append(cur)
            else:
                cur = None
            pending_key = None
            in_array = False
            continue
        if cur is None:
            continue
        if in_array and pending_key:
            pending_val.append(line)
            if line.endswith("]"):
                joined = " ".join(pending_val)
                vals = re.findall(r'"([^"]+)"', joined)
                cur[pending_key] = vals
                pending_key = None
                pending_val = []
                in_array = False
            continue
        m = re.match(r"^([A-Za-z0-9_-]+)\s*=\s*(.+)$", line)
        if not m:
            continue
        key, val = m.group(1), m.group(2).strip()
        if val.startswith("[") and not val.endswith("]"):
            pending_key = key
            pending_val = [val]
            in_array = True
        elif val.startswith("["):
            cur[key] = re.findall(r'"([^"]+)"', val)
        elif val.startswith('"') and val.endswith('"'):
            cur[key] = val[1:-1]
        else:
            cur[key] = val
    for t in targets:
        t.setdefault("path", f"tests/{t.get('name', '')}.rs")
        t.setdefault("required-features", [])
    return targets


def parse_index_targets(index_text: str) -> List[str]:
    out: List[str] = []
    for line in index_text.splitlines():
        m = re.match(r"^\|\s*`([^`]+)`\s*\|", line)
        if m:
            out.append(m.group(1))
    return out


# ---------------------------------------------------------------------------
# Module tree resolution: file -> set of [[test]] target names compiling it
# ---------------------------------------------------------------------------

MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)\s*([;{])")


def _norm_rel(*parts: str) -> str:
    return os.path.normpath(os.path.join(*parts)).replace(os.sep, "/")


def build_target_module_map(
    repo_root: Path, cargo_targets: List[dict]
) -> Dict[str, Set[str]]:
    """Map each `.rs` file under tests/ to the set of Cargo target names that
    compile it through the Rust module tree (plus root entry points)."""
    file_targets, _inherited = build_target_module_graph(repo_root, cargo_targets)
    return file_targets


def build_target_module_graph(
    repo_root: Path, cargo_targets: List[dict]
) -> Tuple[Dict[str, Set[str]], Dict[str, List[str]]]:
    """Like `build_target_module_map`, additionally returning per-file inherited
    `#[cfg(...)]` predicates declared on out-of-line `mod x;` items in parents."""
    exists_cache: Dict[str, bool] = {}

    def exists(rel: str) -> bool:
        if rel not in exists_cache:
            exists_cache[rel] = (repo_root / rel).is_file()
        return exists_cache[rel]

    def parse_out_modules(file_rel: str, is_root: bool) -> List[Tuple[str, str, Optional[str], List[str]]]:
        raw_text = (repo_root / file_rel).read_text(encoding="utf-8", errors="replace")
        masked = mask_rust(raw_text)
        file_preds = scan_crate_level_gates(raw_text)
        parent_dir = os.path.dirname(file_rel)
        default_cb = (
            parent_dir
            if (is_root or file_rel.endswith("/mod.rs"))
            else _norm_rel(parent_dir, Path(file_rel).stem)
        )
        lines = masked.split("\n")
        raw_lines = raw_text.split("\n")
        results: List[Tuple[str, str, Optional[str], List[str]]] = []
        pending_attrs: List[str] = []
        stack: List[Tuple[int, str, str, List[str]]] = []
        depth = 0
        for line_idx, raw_line in enumerate(lines):
            s = raw_line.strip()
            m = MOD_DECL_RE.match(raw_line)
            if m and (s.startswith("mod ") or re.match(r"pub(?:\([^)]*\))?\s+mod\s", s)):
                name, kind = m.group(1), m.group(2)
                path_attr = None
                attr_text: List[str] = []
                for rl in reversed(raw_lines[max(0, line_idx - 16):line_idx]):
                    rls = rl.strip()
                    if not rls or rls.startswith("#"):
                        attr_text.append(rl)
                        pm = re.search(r'#\[path\s*=\s*"([^"]+)"\]', rl)
                        if pm and path_attr is None:
                            path_attr = pm.group(1)
                        continue
                    break
                gate_preds = _mod_decl_cfg_preds(" ".join(reversed(attr_text)))
                inline_preds = [p for _od, _pb, _cb, mp in stack for p in mp]
                pending_attrs = []
                cur_pb = stack[-1][1] if stack else parent_dir
                cur_cb = stack[-1][2] if stack else default_cb
                if kind == ";":
                    candidates: List[str] = []
                    if path_attr is not None:
                        candidates.append(_norm_rel(cur_pb, path_attr))
                    else:
                        candidates.append(_norm_rel(cur_cb, name + ".rs"))
                        candidates.append(_norm_rel(cur_cb, name + "/mod.rs"))
                        candidates.append(_norm_rel(cur_pb, name + ".rs"))
                        candidates.append(_norm_rel(cur_pb, name + "/mod.rs"))
                    resolved = next((c for c in candidates if exists(c)), None)
                    results.append((name, "out", resolved, list(file_preds) + inline_preds + gate_preds))
                else:
                    if path_attr is not None:
                        new_pb = os.path.dirname(_norm_rel(cur_pb, path_attr))
                        new_cb = os.path.dirname(_norm_rel(cur_cb, path_attr))
                    else:
                        new_pb = _norm_rel(cur_pb, name)
                        new_cb = _norm_rel(cur_cb, name)
                    open_d = depth + raw_line.count("{") - raw_line.count("}")
                    stack.append((open_d, new_pb, new_cb, gate_preds))
                    depth = open_d
                    while stack and depth < stack[-1][0]:
                        stack.pop()
                    continue
            elif s.startswith("#["):
                pending_attrs.append(s)
            elif pending_attrs and s and not s.startswith("//"):
                pending_attrs = []

            depth += raw_line.count("{") - raw_line.count("}")
            while stack and depth < stack[-1][0]:
                stack.pop()
        return results

    file_targets: Dict[str, Set[str]] = collections.defaultdict(set)
    inherited_gates: Dict[str, List[str]] = collections.defaultdict(list)
    for t in cargo_targets:
        tname = t["name"]
        root_rel = t["path"].replace(os.sep, "/")
        file_targets[root_rel].add(tname)
        stack: List[Tuple[str, bool, Tuple[str, ...]]] = [(root_rel, True, ())]
        visited: Set[str] = set()
        while stack:
            rel, is_root, parent_preds = stack.pop()
            if rel in visited or not exists(rel):
                continue
            visited.add(rel)
            for _name, _kind, child_rel, gate_preds in parse_out_modules(rel, is_root):
                if child_rel and child_rel not in visited:
                    combined = tuple(sorted(set(parent_preds) | set(gate_preds)))
                    file_targets[child_rel].add(tname)
                    for p in combined:
                        if p not in inherited_gates[child_rel]:
                            inherited_gates[child_rel].append(p)
                    stack.append((child_rel, False, combined))
    return file_targets, inherited_gates


def _mod_decl_cfg_preds(attr_text: str) -> List[str]:
    """Extract cfg predicates from `#[cfg]` / `#[cfg_attr]` attrs on a `mod` declaration."""
    preds: List[str] = []
    for m in re.finditer(r"#\[\s*(?:cfg_attr|cfg)\s*\(", attr_text):
        open_idx = m.end() - 1
        depth = 0
        close_idx = -1
        for idx in range(open_idx, len(attr_text)):
            ch = attr_text[idx]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    close_idx = idx
                    break
        if close_idx == -1:
            continue
        raw_attr = attr_text[m.start():close_idx + 1]
        preds.extend(normalize_expr(p) for p in extract_cfg_attr_predicates(raw_attr))
    return preds


# ---------------------------------------------------------------------------
# Gating scan & silent-skip estimation
# ---------------------------------------------------------------------------

class FileGateInfo:
    def __init__(self, path: str, inherited_preds: Optional[Sequence[str]] = None):
        self.path = path
        self.cfg_attrs: List[Tuple[int, bool, str]] = []  # (line, is_inner, predicate)
        self.attr_gate_count = 0
        self.cfg_attr_count = 0
        self.has_cfg_macro = False
        self.macro_cfg_count = 0
        self.has_storage_sqlite_text = False
        self.noncomment_sqlite_lines: List[int] = []
        self.file_disabled = False
        self.file_predicates: List[str] = []
        self.module_preds: List[str] = []
        self.module_count = 0
        self.module_disabled_count = 0
        self.item_preds: List[str] = []
        self.item_gate_count = 0
        self.cfg_attr_item_preds: List[str] = []
        self.test_fns_total = 0
        self.test_fns_skipped_redb = 0
        self.missing_module_test_fns = 0  # out-of-line `#[cfg(...)] mod x;` gated tests
        # Backend-gating model (any storage-* feature, both lanes):
        self.backend_file_preds: List[str] = []  # crate-level #![cfg] predicates (own file)
        self.inherited_preds: List[str] = list(inherited_preds or [])  # parent `#[cfg] mod x;` chain
        self.test_gate_preds: List[List[str]] = []  # per test fn: predicates that must hold

    def count_runnable(self, features: Set[str]) -> int:
        """Estimated number of test fns compiled under the given storage feature set.
        Only storage-backend feature leaves are decisive; platform and other-feature
        leaves (`unix`, `feature = "gui"`, ...) are pruned so the estimate stays a
        storage-gate census rather than a general cfg census."""
        n = 0
        for preds in self.test_gate_preds:
            if all(storage_gate_enabled(p, features) for p in preds):
                n += 1
        return n

    @property
    def total_gate_count(self) -> int:
        return self.attr_gate_count + self.macro_cfg_count

    @property
    def gate_tag(self) -> str:
        return f"[gates:{self.total_gate_count}]"

    @property
    def scope(self) -> str:
        if self.file_predicates:
            return "file"
        if self.module_preds:
            return "module"
        if self.item_preds or self.cfg_attr_item_preds:
            return "item"
        return "runtime-cfg"

    @property
    def gate_expr(self) -> str:
        preds = sorted(
            set(
                normalize_expr(p)
                for p in (self.file_predicates + self.module_preds + self.item_preds)
            )
        )
        if preds:
            return " ; ".join(preds)
        if self.has_cfg_macro or self.noncomment_sqlite_lines:
            return 'cfg!(feature = "storage-sqlite")'
        return "none"


def _has_storage_leaf(expr: CfgExpr) -> bool:
    if expr.kind == "feature":
        return expr.value in BACKEND_FEATURE_NAMES
    return any(_has_storage_leaf(c) for c in expr.children)


def _eval_storage(expr: CfgExpr, features: Set[str]) -> bool:
    if expr.kind == "feature":
        return expr.value in features
    if expr.kind == "not":
        child = expr.children[0]
        return not _eval_storage(child, features) if _has_storage_leaf(child) else True
    if expr.kind == "all":
        return all(_eval_storage(c, features) if _has_storage_leaf(c) else True for c in expr.children)
    if expr.kind == "any":
        return any(_eval_storage(c, features) if _has_storage_leaf(c) else False for c in expr.children)
    return True


def storage_gate_enabled(pred: str, features: Set[str]) -> bool:
    """Evaluate a cfg predicate restricted to storage-backend feature leaves."""
    toks = tokenize_cfg(pred)
    if not toks:
        return True
    expr, _ = parse_cfg(toks, 0)
    return _eval_storage(expr, features)


def _find_matching_brace(masked: str, open_pos: int) -> int:
    depth = 0
    for j in range(open_pos, len(masked)):
        if masked[j] == "{":
            depth += 1
        elif masked[j] == "}":
            depth -= 1
            if depth == 0:
                return j + 1
    return len(masked)


QUOTE_MACRO_RE = re.compile(r"\b(?:parse_quote|parse_quote_spanned|quote|quote_spanned)\s*!\s*([{\[(])")
_DELIM_CLOSE = {"{": "}", "[": "]", "(": ")"}


def _find_quote_macro_spans(masked: str) -> List[Tuple[int, int]]:
    """Return balanced delimiter spans `(start, end)` for token-quotation macros
    (`quote!`, `parse_quote!`, ...), whose tokens are quoted data rather than compiled tests."""
    spans: List[Tuple[int, int]] = []
    cursor = 0
    for m in QUOTE_MACRO_RE.finditer(masked):
        if m.start() < cursor:
            continue
        open_ch = m.group(1)
        close_ch = _DELIM_CLOSE[open_ch]
        depth = 0
        end = len(masked)
        for j in range(m.start(1), len(masked)):
            ch = masked[j]
            if ch == open_ch:
                depth += 1
            elif ch == close_ch:
                depth -= 1
                if depth == 0:
                    end = j + 1
                    break
        spans.append((m.start(), end))
        cursor = end
    return spans


ITEM_KW_RE = re.compile(r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+|extern\s+)*([A-Za-z_]+)")
MOD_INLINE_RE = re.compile(r"\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")
MOD_OUT_RE = re.compile(r"\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;")


def _item_span_end(masked: str, start: int) -> Tuple[str, int]:
    """Given position right after a run of attributes/whitespace, return (kind, end_pos)
    for the following Rust item (`fn`, `mod`, `use`, `struct`, `const`, ...)."""
    m = ITEM_KW_RE.match(masked, start)
    if not m:
        return "other", start
    kw = m.group(1)
    kw_pos = m.start(1)
    if kw == "fn":
        brace = masked.find("{", kw_pos)
        semi = masked.find(";", kw_pos)
        if semi != -1 and (brace == -1 or semi < brace):
            return "fn", semi + 1
        if brace == -1:
            return "fn", len(masked)
        return "fn", _find_matching_brace(masked, brace)
    if kw == "mod":
        brace = masked.find("{", kw_pos)
        semi = masked.find(";", kw_pos)
        if semi != -1 and (brace == -1 or semi < brace):
            return "mod-inline-or-out-semicolon", semi + 1
        if brace == -1:
            return "mod-inline-or-out-semicolon", semi + 1 if semi != -1 else len(masked)
        # check if semicolon belongs to a nested item? `mod x;` always has ; before { on same module
        return "mod-inline", _find_matching_brace(masked, brace)
    # generic item: span to next `;` or balanced `{...}`
    semi = masked.find(";", start)
    brace = masked.find("{", start)
    if semi != -1 and (brace == -1 or semi < brace):
        return kw, semi + 1
    if brace != -1:
        end = _find_matching_brace(masked, brace)
        # include trailing `;` for static/struct tuple structs
        if masked[end:end + 1] == ";":
            end += 1
        return kw, end
    return kw, start


def scan_test_file(
    repo_root: Path,
    rel_path: str,
    redb_features: Set[str],
    inherited_preds: Optional[Sequence[str]] = None,
) -> FileGateInfo:
    text = (repo_root / rel_path).read_text(encoding="utf-8", errors="replace")
    masked = mask_rust(text)
    info = FileGateInfo(rel_path, inherited_preds)
    info.has_storage_sqlite_text = "storage-sqlite" in text

    # Non-comment storage-sqlite lines (any line where masked code or non-line-comment
    # content contains it; masked removes comments and strings, so check raw minus
    # comments via line-start comment check for cfg! occurrences).
    for idx, l in enumerate(text.splitlines(), 1):
        if "storage-sqlite" in l and not l.strip().startswith("//"):
            info.noncomment_sqlite_lines.append(idx)
    all_lines = text.splitlines()
    for ln_idx in info.noncomment_sqlite_lines:
        raw_ln = all_lines[ln_idx - 1]
        macro_hits = re.findall(r'\bcfg!\s*\([^)]*storage-sqlite', raw_ln)
        if macro_hits:
            info.has_cfg_macro = True
            info.macro_cfg_count += len(macro_hits)

    attrs = extract_attrs(masked, text)
    quote_spans = _find_quote_macro_spans(masked)
    # Backend gate model (any storage-* feature): (span_start, span_end, predicate) for
    # fn / inline-mod items carrying a cfg gate, plus crate-level `#![cfg]` predicates.
    gate_spans: List[Tuple[int, int, str]] = []
    disabled_spans: List[Tuple[int, int]] = []  # legacy storage-sqlite-under-Redb view
    for start_line, _end, raw_attr, is_inner, sp, ep in attrs:
        preds = extract_cfg_attr_predicates(raw_attr)
        is_cfg = bool(re.match(r"#!?\s*\[\s*cfg\s*\(", raw_attr))
        is_cfg_attr = bool(re.match(r"#!?\s*\[\s*cfg_attr\s*\(", raw_attr))
        backend_preds = [p for p in preds if is_backend_predicate(p)]

        if is_inner:
            if is_cfg:
                info.backend_file_preds.extend(normalize_expr(p) for p in backend_preds)
            if "storage-sqlite" not in raw_attr or not (is_cfg or is_cfg_attr):
                continue
            info.attr_gate_count += 1
            if is_cfg_attr:
                info.cfg_attr_count += 1
            for p in preds:
                info.file_predicates.append(p)
            if is_cfg and not cfg_attr_enabled(preds[0], redb_features):
                info.file_disabled = True
            continue

        if "storage-sqlite" not in raw_attr and not backend_preds:
            continue
        if "storage-sqlite" in raw_attr and (is_cfg or is_cfg_attr):
            info.attr_gate_count += 1
            if is_cfg_attr:
                info.cfg_attr_count += 1

        # Determine what follows the attribute run
        j = ep
        # skip whitespace and subsequent attributes (which may themselves be gates)
        while True:
            while j < len(masked) and masked[j].isspace():
                j += 1
            if masked.startswith("#[", j):
                # skip nested attribute block
                depth = 1
                k = j + 2
                while k < len(masked) and depth > 0:
                    if masked[k] == "[":
                        depth += 1
                    elif masked[k] == "]":
                        depth -= 1
                    k += 1
                j = k
                continue
            break

        kind, span_end = _item_span_end(masked, j)
        is_module_item = kind == "mod-inline" or bool(MOD_INLINE_RE.match(masked, j))
        is_out_mod_decl = bool(MOD_OUT_RE.match(masked, j))

        for p in backend_preds:
            np = normalize_expr(p)
            if is_module_item:
                gate_spans.append((sp, span_end, np))
            elif kind == "fn":
                gate_spans.append((sp, span_end, np))
            # `#[cfg(...)] mod x;` gates are inherited by the child file through
            # build_target_module_graph (inherited_preds), never by this file's tests.

        for p in preds:
            if "storage-sqlite" not in raw_attr:
                break
            enabled = cfg_attr_enabled(p, redb_features)
            if is_module_item:
                info.module_preds.append(p)
                info.module_count += 1
                if not enabled:
                    info.module_disabled_count += 1
                    disabled_spans.append((sp, span_end))
            elif is_out_mod_decl:
                # #[cfg(...)] mod foo; -> children live in a separate file or directory
                # Count as module gate? SQR-01's module-level count only matched inline
                # `mod` (4 gates). Check if SQR-01 included out-of-line mod: earlier our
                # scan counted 4 and all 4 were inline. Keep gate_scope consistent:
                # out-of-line mod declarations are counted in item_preds for gate_scope
                # unless we explicitly treat them as module. Let's classify them in item
                # scope only if SQR-01 did, and track their missing-module test files.
                info.item_preds.append(p)
                info.item_gate_count += 1
                if not enabled:
                    # Missing module tests are accounted via build_target_module_map
                    # when parent target includes this file.
                    info.missing_module_test_fns += 0
            else:
                info.item_preds.append(p)
                info.item_gate_count += 1
                if not enabled and kind == "fn":
                    disabled_spans.append((sp, span_end))

    # Count test functions and resolve each one's full gate predicate set
    test_attr_positions: List[int] = []
    for start_line, _end, raw_attr, is_inner, sp, ep in attrs:
        if is_inner or any(qs <= sp < qe for qs, qe in quote_spans):
            continue
        norm = re.sub(r"\s+", " ", raw_attr)
        # #[test], #[tokio::test], #[tokio::test(flavor = ...)], #[::std::prelude::*::test],
        # plus `#[cfg_attr(<cond>, test)]` / `#[cfg_attr(<cond>, tokio::test)]` forms that
        # check_storage_coverage.py also discovers (shared per-target count contract).
        is_test_attr = re.match(r"#\s*\[\s*(?:::)?(?:[A-Za-z0-9_]+::)*test\b", norm) and "test_case" not in norm
        is_cfg_attr_test = bool(re.match(r"#\s*\[\s*cfg_attr\s*\(\s*[^,]+,\s*(?:::)?(?:[A-Za-z0-9_]+::)*test\b", norm))
        if is_test_attr or is_cfg_attr_test:
            test_attr_positions.append(sp)
    info.test_fns_total = len(test_attr_positions)
    gate_spans.sort()
    for pos in test_attr_positions:
        preds_for_test = list(info.inherited_preds) + list(info.backend_file_preds)
        for a, b, p in gate_spans:
            if a <= pos < b:
                preds_for_test.append(p)
        info.test_gate_preds.append(preds_for_test)
    info.test_fns_skipped_redb = info.test_fns_total - info.count_runnable(redb_features)
    return info


# ---------------------------------------------------------------------------
# Categorization & ledger generation
# ---------------------------------------------------------------------------

# Legacy/SQLite-physical modules that test SQLite schema/storage internals rather
# than cross-backend command or business contracts.
SQLITE_LEGACY_PATH_PATTERNS = (
    "db_migration_test.rs",
    "schema_upgrade_test.rs",
    "util_regression_test.rs",
    "global_config_schema_future_test.rs",
    "worktree_doctor_test.rs",
)

# Cross-backend equivalence / dual-backend stress tests.
CROSS_BACKEND_FILES = {
    "tests/storage_concurrency_stress_test.rs",
}


def _collect_positive_features(pred_text: str) -> List[Tuple[str, str]]:
    """Return positive (kind, name) feature leaves in a cfg predicate, excluding not(...) subtrees."""
    toks = tokenize_cfg(pred_text)
    result: List[Tuple[str, str]] = []

    def walk(pos: int) -> int:
        if pos >= len(toks):
            return pos
        tok = toks[pos]
        if tok == "not" and pos + 1 < len(toks) and toks[pos + 1] == "(":
            pos += 2
            depth = 1
            while pos < len(toks) and depth > 0:
                if toks[pos] == "(":
                    depth += 1
                elif toks[pos] == ")":
                    depth -= 1
                pos += 1
            return pos
        if tok in ("all", "any") and pos + 1 < len(toks) and toks[pos + 1] == "(":
            pos += 2
            while pos < len(toks) and toks[pos] != ")":
                if toks[pos] == ",":
                    pos += 1
                    continue
                nxt = walk(pos)
                pos = nxt if nxt > pos else pos + 1
            return pos + 1 if pos < len(toks) and toks[pos] == ")" else pos
        if tok == "feature" and pos + 2 < len(toks) and toks[pos + 1] == "=":
            result.append(("feature", toks[pos + 2].strip('"')))
            return pos + 3
        return pos + 1

    walk(0)
    return result


def classify_file(info: FileGateInfo) -> Tuple[str, str, str, str]:
    """Return (category, redb_disposition, owner_wave, rationale)."""
    preds_norm = [normalize_expr(p) for p in (info.file_predicates + info.module_preds + info.item_preds)]
    has_pos_sqlite = any('feature = "storage-sqlite"' in p and 'not(feature = "storage-sqlite")' not in p for p in preds_norm)
    has_dual = any("storage-sqlite" in p and "storage-redb" in p for p in preds_norm)
    has_neg_sqlite = any("not(feature = \"storage-sqlite\")" in p for p in preds_norm)

    def _requires_redb(pred_text: str) -> bool:
        return any(
            kind == "feature" and val == "storage-redb"
            for kind, val in _collect_positive_features(pred_text)
        )

    if preds_norm and (info.path in CROSS_BACKEND_FILES or all(_requires_redb(p) for p in preds_norm)):
        return (
            "cross-backend-equivalence",
            "dual-feature-ci-only",
            "Wave 1",
            "Requires both storage-sqlite and storage-redb; exercised by dual-feature CI steps in .github/workflows/base.yml (job compat-redb-gates).",
        )
    if info.path in SQLITE_LEGACY_PATH_PATTERNS or Path(info.path).name in SQLITE_LEGACY_PATH_PATTERNS:
        return (
            "sqlite-only-legacy",
            "retire-with-sqlite-after-equivalence",
            "Wave 6",
            "Covers SQLite schema/bootstrap/global-config/worktree-DB physical contracts; retire or re-scope after equivalent Redb schema gates exist.",
        )
    if has_pos_sqlite and has_neg_sqlite:
        return (
            "redb-covered",
            "runs-on-redb-with-cfg-branches",
            "Wave 1",
            "Has explicit #[cfg(not(feature = \"storage-sqlite\"))] Redb branches alongside SQLite-only assertions; partially exercised on Redb.",
        )
    if has_pos_sqlite:
        # Assign deterministic burn-down waves by subsystem.
        p = info.path
        if "/agent_" in p or "memory_" in p or "checkpoint" in p or "subagent" in p or "hook_crash" in p or "investigate" in p or "reasoning" in p or "review_workflow" in p:
            wave = "Wave 2"
            area = "agent/AI capture, checkpoint, and session"
        elif any(k in p for k in ("cloud", "db_migration", "schema_upgrade", "managed_cloud", "agent_push", "cloud_test")):
            wave = "Wave 3"
            area = "cloud, managed sync, and migration"
        elif "/compat/" in p:
            wave = "Wave 5"
            area = "cross-command compatibility"
        elif "/command/" in p:
            wave = "Wave 4"
            area = "core CLI command regression"
        else:
            wave = "Wave 5"
            area = "operation, MCP, and cross-backend suites"
        scope_desc = {
            "file": "file-level gate removes entire module from pure storage-redb builds",
            "module": "module-level gate removes submodule(s) from pure storage-redb builds",
            "item": "item/import-level gate removes individual tests/helpers from storage-redb builds",
            "runtime-cfg": "runtime cfg! branch selects SQLite-only behavior at runtime",
        }[info.scope]
        return (
            "needs-redb-port",
            "sqlite-only-no-redb-tests",
            wave,
            f"{scope_desc}; {area} coverage must run on Redb before {wave} closeout.",
        )
    # Only runtime cfg! or negative gates
    return (
        "redb-covered",
        "runs-on-redb-with-cfg-branches",
        "Wave 1",
        "References storage-sqlite only in runtime cfg! branch selection or non-gating cfg_attr; tests compile on Redb.",
    )


def build_expected_ledger_rows(repo_root: Path) -> Tuple[List[dict], dict, Dict[str, FileGateInfo]]:
    cargo_text = (repo_root / "Cargo.toml").read_text(encoding="utf-8")
    targets = parse_cargo_test_targets(cargo_text)
    module_map, inherited_gates = build_target_module_graph(repo_root, targets)
    redb_set = set(DEFAULT_REDB_FEATURES)

    file_infos: Dict[str, FileGateInfo] = {}
    tests_root = repo_root / "tests"
    for p in sorted(tests_root.rglob("*.rs")):
        rel = p.relative_to(repo_root).as_posix()
        info = scan_test_file(repo_root, rel, redb_set, inherited_gates.get(rel))
        if info.attr_gate_count > 0 or info.has_cfg_macro or info.noncomment_sqlite_lines:
            file_infos[rel] = info

    rows: List[dict] = []
    sqlite_set = set(DEFAULT_SQLITE_FEATURES)
    redb_set_full = set(DEFAULT_REDB_FEATURES)
    for t in targets:
        req = t.get("required-features", [])
        root_rel = t["path"].replace(os.sep, "/")
        root_path = repo_root / root_rel
        crate_gates = [
            g for g in scan_crate_level_gates(root_path.read_text(encoding="utf-8", errors="replace"))
            if is_backend_predicate(g)
        ] if root_path.is_file() else []
        runs_sqlite = bool(crate_gates) and all(cfg_attr_enabled(g, sqlite_set) for g in crate_gates)
        runs_redb = bool(crate_gates) and all(cfg_attr_enabled(g, redb_set_full) for g in crate_gates)
        if req:
            cat = "feature-gated-ci"
            disp = "feature-gated-in-ci"
            expr = "required-features = [" + ", ".join(f'"{r}"' for r in req) + "]"
            rat = (
                "Cargo target requires non-default feature(s); excluded from both default-feature "
                "compat-offline-core (SQLite) and compat-redb-queue shards unless explicitly enabled."
            )
        elif crate_gates and runs_redb and not runs_sqlite:
            # Crate-level Redb gate: the target contributes ZERO tests to the pure
            # storage-sqlite lane, so it must never be labelled as covered by both lanes.
            cat = "redb-only"
            disp = "runs-only-in-redb-partition"
            expr = " ".join("#![cfg(" + g + ")]" for g in crate_gates)
            rat = REDB_ONLY_TARGET_RATIONALE if expr == '#![cfg(feature = "storage-redb")]' else (
                f"Root file carries {expr} (compiles 0 tests under pure storage-sqlite; "
                "covered in storage-redb,storage-queue lane)"
            )
        elif crate_gates and runs_sqlite and not runs_redb:
            cat = "needs-redb-port"
            disp = "sqlite-only-no-redb-tests"
            expr = " ".join("#![cfg(" + g + ")]" for g in crate_gates)
            rat = (
                f"Root file carries {expr} (compiles 0 tests under pure storage-redb,storage-queue; "
                "runs only in the compat-offline-core storage-sqlite lane)"
            )
        elif crate_gates and not runs_sqlite and not runs_redb:
            cat = "needs-redb-port"
            disp = "compiles-zero-tests-in-both-partitions"
            expr = " ".join("#![cfg(" + g + ")]" for g in crate_gates)
            rat = f"Root file carries {expr}: target compiles 0 tests in both default partition lanes."
        else:
            cat = "redb-covered"
            disp = "runs-in-redb-partition"
            expr = "required-features = []"
            rat = (
                "Default-feature integration target runs in both compat-offline-core (storage-sqlite) "
                "and compat-redb-queue (storage-redb,storage-queue) partitioned nextest lanes."
            )
        rows.append({
            "path": root_rel,
            "target": t["name"],
            "gate_scope": "target",
            "gate_expr": expr,
            "category": cat,
            "redb_disposition": disp,
            "owner_wave": "Wave 1",
            "rationale": rat,
        })

    for rel, info in sorted(file_infos.items()):
        cat, disp, wave, rat = classify_file(info)
        targets_for_file = sorted(module_map.get(rel, set()))
        rows.append({
            "path": rel,
            "target": ",".join(targets_for_file) if targets_for_file else "-",
            "gate_scope": info.scope,
            "gate_expr": info.gate_expr,
            "category": cat,
            "redb_disposition": disp,
            "owner_wave": wave,
            "rationale": f"{info.gate_tag} {rat}",
        })

    rows.sort(key=lambda r: (r["path"], r["gate_scope"], r["target"]))
    stats = compute_static_stats(repo_root, targets, file_infos)
    return rows, stats, file_infos


def compute_static_stats(repo_root: Path, targets: List[dict], file_infos: Dict[str, FileGateInfo]) -> dict:
    req_gated = [t["name"] for t in targets if t.get("required-features")]
    default_targets = [t["name"] for t in targets if not t.get("required-features")]
    total_test_fns = sum(i.test_fns_total for i in file_infos.values())
    skipped_test_fns = sum(i.test_fns_skipped_redb for i in file_infos.values())
    fl_files = [p for p, i in file_infos.items() if i.file_predicates]
    ml_gates = sum(i.module_count for i in file_infos.values())
    ml_files = [p for p, i in file_infos.items() if i.module_preds]
    il_files = [p for p, i in file_infos.items() if i.item_preds]
    category_counts = collections.Counter(classify_file(i)[0] for i in file_infos.values())
    return {
        "cargo_test_targets": len(targets),
        "index_targets": 0,  # filled by audit caller
        "feature_gated_targets": len(req_gated),
        "feature_gated_target_names": sorted(req_gated),
        "default_feature_targets": len(default_targets),
        "storage_sqlite_files_total": len(file_infos),
        "cfg_gated_files": sum(1 for i in file_infos.values() if i.attr_gate_count > 0),
        "runtime_cfg_only_files": sum(1 for i in file_infos.values() if i.attr_gate_count == 0 and (i.has_cfg_macro or i.noncomment_sqlite_lines)),
        "file_level_files": len(fl_files),
        "module_level_gates": ml_gates,
        "module_level_files": len(ml_files),
        "item_level_files": len(il_files),
        "sqr01_additional_item_files": len(il_files - set(ml_files) if isinstance(il_files, set) else set(il_files) - set(ml_files)),
        "cfg_attrs": sum(i.attr_gate_count for i in file_infos.values()),
        "cfg_attr_attrs": sum(i.cfg_attr_count for i in file_infos.values()),
        "estimated_test_fns_in_gated_files": total_test_fns,
        "estimated_test_fns_skipped_under_redb": skipped_test_fns,
        "category_counts_files": dict(sorted(category_counts.items())),
    }


# ---------------------------------------------------------------------------
# Ledger I/O & Audit
# ---------------------------------------------------------------------------


def write_ledger(rows: List[dict], ledger_path: Path) -> None:
    ordered = sorted(rows, key=lambda r: (r["path"], r["gate_scope"], r["target"]))
    lines = ["\t".join(LEDGER_COLUMNS)]
    for r in ordered:
        vals = []
        for col in LEDGER_COLUMNS:
            v = str(r[col])
            if "\t" in v or "\n" in v or "\r" in v:
                raise ValueError(f"ledger cell contains tab/newline in {col}: {v!r}")
            vals.append(v)
        lines.append("\t".join(vals))
    ledger_path.parent.mkdir(parents=True, exist_ok=True)
    ledger_path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def read_ledger(ledger_path: Path) -> Tuple[List[dict], List[str]]:
    errors: List[str] = []
    if not ledger_path.is_file():
        return [], [f"ledger file missing: {ledger_path}"]
    raw = ledger_path.read_text(encoding="utf-8")
    lines = raw.split("\n")
    if lines and lines[-1] == "":
        lines = lines[:-1]
    if not lines:
        return [], [f"ledger file is empty: {ledger_path}"]
    header = lines[0].split("\t")
    if header != LEDGER_COLUMNS:
        errors.append(f"ledger header mismatch: expected {LEDGER_COLUMNS}, got {header}")
    rows: List[dict] = []
    for lineno, ln in enumerate(lines[1:], start=2):
        if not ln.strip():
            errors.append(f"ledger line {lineno}: blank line")
            continue
        parts = ln.split("\t")
        if len(parts) != len(LEDGER_COLUMNS):
            errors.append(f"ledger line {lineno}: expected {len(LEDGER_COLUMNS)} TSV fields, got {len(parts)}")
            continue
        rows.append(dict(zip(LEDGER_COLUMNS, parts)))
    return rows, errors


def audit(
    repo_root: Path,
    ledger_path: Optional[Path] = None,
    strict: bool = False,
) -> dict:
    repo_root = repo_root.resolve()
    ledger_path = ledger_path or (repo_root / DEFAULT_LEDGER_REL)
    errors: List[str] = []
    warnings: List[str] = []

    cargo_text = (repo_root / "Cargo.toml").read_text(encoding="utf-8")
    cargo_targets = parse_cargo_test_targets(cargo_text)
    cargo_by_name = {t["name"]: t for t in cargo_targets}

    index_path = repo_root / "tests" / "INDEX.md"
    index_targets: List[str] = []
    if index_path.is_file():
        index_targets = parse_index_targets(index_path.read_text(encoding="utf-8"))
    else:
        errors.append(f"missing tests/INDEX.md at {index_path}")

    cargo_names = set(cargo_by_name)
    index_set = set(index_targets)
    if cargo_names != index_set:
        if cargo_names - index_set:
            errors.append(f"Cargo [[test]] targets missing from tests/INDEX.md: {sorted(cargo_names - index_set)}")
        if index_set - cargo_names:
            errors.append(f"tests/INDEX.md targets not declared in Cargo.toml: {sorted(index_set - cargo_names)}")
    if len(index_targets) != len(index_set):
        errors.append("duplicate target rows in tests/INDEX.md")

    for t in cargo_targets:
        p = repo_root / t["path"]
        if not p.is_file():
            errors.append(f"Cargo target '{t['name']}' entry path does not exist: {t['path']}")

    rows, ledger_errors = read_ledger(ledger_path)
    errors.extend(ledger_errors)

    expected_rows, stats, _fresh_infos = build_expected_ledger_rows(repo_root)
    stats.update(compute_category_and_file_summary(_fresh_infos))
    stats["index_targets"] = len(index_targets)
    module_map, inherited_gates = build_target_module_graph(repo_root, cargo_targets)
    redb_set = set(DEFAULT_REDB_FEATURES)

    # Validate ledger structure
    seen_keys: Set[Tuple[str, str, str]] = set()
    seen_targets: Set[str] = set()
    ledger_file_paths: Set[str] = set()
    by_target_rows: Dict[str, dict] = {}

    for i, row in enumerate(rows):
        for col in LEDGER_COLUMNS:
            if not (row.get(col) or "").strip():
                errors.append(f"ledger row {i + 2}: empty required column '{col}'")
        scope = row["gate_scope"]
        if scope not in VALID_SCOPES:
            errors.append(f"ledger row {i + 2}: invalid gate_scope '{scope}'")
        cat = row["category"]
        if cat not in VALID_CATEGORIES:
            errors.append(f"ledger row {i + 2}: invalid category '{cat}'")
        disp = row["redb_disposition"]
        if disp not in VALID_DISPOSITIONS:
            errors.append(f"ledger row {i + 2}: invalid redb_disposition '{disp}'")
        key = (row["path"], scope, row["target"])
        if key in seen_keys:
            errors.append(f"duplicate ledger row key (path={row['path']}, scope={scope}, target={row['target']})")
        seen_keys.add(key)
        if scope == "target":
            tname = row["target"]
            if tname in seen_targets:
                errors.append(f"duplicate target ledger row for '{tname}'")
            seen_targets.add(tname)
            by_target_rows[tname] = row
        else:
            ledger_file_paths.add(row["path"])

    expected_sorted = sorted(rows, key=lambda r: (r["path"], r["gate_scope"], r["target"]))
    if strict and [tuple(r[c] for c in LEDGER_COLUMNS) for r in rows] != [
        tuple(r[c] for c in LEDGER_COLUMNS) for r in expected_sorted
    ]:
        warnings.append("ledger rows are not in canonical (path, gate_scope, target) sort order")

    # Target rows 1-to-1 sync
    for tname, t in sorted(cargo_by_name.items()):
        row = by_target_rows.get(tname)
        if row is None:
            errors.append(f"unaccounted Cargo [[test]] target '{tname}' ({t['path']}): add a gate_scope=target row")
        else:
            if row["path"] != t["path"].replace(os.sep, "/"):
                errors.append(f"target '{tname}' ledger path '{row['path']}' != Cargo.toml path '{t['path']}'")
            canon = next((r for r in expected_rows if r["gate_scope"] == "target" and r["target"] == tname), None)
            if canon is not None and strict and (
                row["category"], row["redb_disposition"], row["gate_expr"], row["rationale"]
            ) != (canon["category"], canon["redb_disposition"], canon["gate_expr"], canon["rationale"]):
                warnings.append(
                    f"stale target row for '{tname}': ledger says category='{row['category']}' "
                    f"disposition='{row['redb_disposition']}' but canonical classifier says category='{canon['category']}' "
                    f"disposition='{canon['redb_disposition']}' (gate_expr {canon['gate_expr']}); regenerate with --write-ledger"
                )
    for tname in sorted(by_target_rows):
        if tname not in cargo_by_name:
            errors.append(f"stale/dangling target ledger row '{tname}': target no longer in Cargo.toml")

    # File-level gate accountability
    expected_by_path = collections.defaultdict(list)
    for r in expected_rows:
        if r["gate_scope"] != "target":
            expected_by_path[r["path"]].append(r)

    ledger_files = collections.defaultdict(list)
    for row in rows:
        if row["gate_scope"] != "target":
            ledger_files[row["path"]].append(row)

    # a) undocumented gates
    for rel in sorted(expected_by_path):
        if rel not in ledger_files:
            exp = expected_by_path[rel][0]
            info = scan_test_file(repo_root, rel, redb_set, inherited_gates.get(rel))
            lines_hint = info.noncomment_sqlite_lines[:5]
            errors.append(
                f"undocumented storage-sqlite gate in {rel} (line(s) {lines_hint}): "
                f"missing ledger row (expected gate_scope={exp['gate_scope']}, target={exp['target']}, category={exp['category']})"
            )
        else:
            exp = expected_by_path[rel][0]
            for lrow in ledger_files[rel]:
                if lrow["gate_scope"] != exp["gate_scope"]:
                    errors.append(
                        f"stale ledger gate_scope for {rel}: ledger has '{lrow['gate_scope']}' but file now has '{exp['gate_scope']}'"
                    )
                if lrow["gate_expr"] != exp["gate_expr"]:
                    errors.append(
                        f"stale ledger gate_expr for {rel}: ledger has '{lrow['gate_expr']}' but file now has '{exp['gate_expr']}'"
                    )
                expected_tag = exp["rationale"].split(" ", 1)[0]
                if not lrow["rationale"].startswith(expected_tag + " "):
                    errors.append(
                        f"gate count mismatch (stale or unaccounted gate added/removed) in {rel}: "
                        f"ledger rationale must start with '{expected_tag}' (current ledger tag: '{lrow['rationale'].split(' ', 1)[0]}')"
                    )
                listed_targets = set() if lrow["target"] == "-" else set(lrow["target"].split(","))
                actual_targets = module_map.get(rel, set())
                for lt in sorted(listed_targets - cargo_names):
                    errors.append(f"ledger row for {rel} references nonexistent Cargo target '{lt}'")
                for lt in sorted(actual_targets - listed_targets):
                    errors.append(
                        f"ledger target mapping incomplete for {rel}: missing target '{lt}' (actual module-tree targets: {sorted(actual_targets)})"
                    )
                if strict and lrow["category"] != exp["category"]:
                    warnings.append(
                        f"category for {rel} differs from canonical classifier ({lrow['category']} vs {exp['category']})"
                    )

    # b) dangling rows pointing to missing files or removed gates
    for rel in sorted(ledger_files):
        fpath = repo_root / rel
        if not fpath.is_file():
            errors.append(f"dangling ledger entry {rel}: file does not exist")
        elif rel not in expected_by_path:
            errors.append(f"dangling ledger entry {rel}: file no longer contains storage-sqlite gates or references")
        else:
            # Also catch multiple ledger rows covering the same file when not expected
            exp_count = len(expected_by_path[rel])
            if len(ledger_files[rel]) > exp_count:
                errors.append(f"duplicate file ledger rows for {rel}: {len(ledger_files[rel])} rows")

    if strict and warnings:
        errors.extend(f"strict: {w}" for w in warnings)

    # Compute per-target silent-skip summary under pure storage-redb,storage-queue
    stats["ledger_rows_total"] = len(rows)
    stats["ledger_target_rows"] = sum(1 for r in rows if r["gate_scope"] == "target")
    stats["ledger_file_rows"] = sum(1 for r in rows if r["gate_scope"] != "target")
    all_target_files = set(module_map.keys()) | {t["path"].replace(os.sep, "/") for t in cargo_targets}
    full_infos = {
        rel: scan_test_file(repo_root, rel, redb_set, inherited_gates.get(rel))
        for rel in sorted(all_target_files) if (repo_root / rel).is_file()
    }
    stats["silent_skip_summary_redb"] = build_silent_skip_summary(repo_root, cargo_targets, full_infos, module_map)

    return {
        "ok": len(errors) == 0,
        "errors": errors,
        "warnings": warnings,
        "summary": stats,
    }


def compute_category_and_file_summary(all_infos: Dict[str, FileGateInfo]) -> dict:
    return {
        "category_counts_files": dict(
            sorted(collections.Counter(classify_file(i)[0] for i in all_infos.values() if i.noncomment_sqlite_lines or i.attr_gate_count).items())
        )
    }


def build_silent_skip_summary(
    repo_root: Path,
    cargo_targets: List[dict],
    all_infos: Dict[str, FileGateInfo],
    module_map: Dict[str, Set[str]],
) -> dict:
    per_target_file_level_zero_modules = collections.defaultdict(list)
    for rel, info in all_infos.items():
        if info.file_predicates and info.file_disabled:
            for t in sorted(module_map.get(rel, ())):
                per_target_file_level_zero_modules[t].append(rel)

    redb_features = set(DEFAULT_REDB_FEATURES)
    sqlite_features = set(DEFAULT_SQLITE_FEATURES)
    target_summaries = []
    total_skipped_test_fns_all = 0
    total_skipped_test_fns_sqlite = 0
    for t in sorted(cargo_targets, key=lambda x: x["name"]):
        tname = t["name"]
        req = t.get("required-features", [])
        # A target's own test count spans all module files compiled into it. For a
        # module file compiled into multiple targets (rare; module_map overlap), each
        # target that compiles the file inherits those test fns.
        files_for_target = [rel for rel, ts in module_map.items() if tname in ts]
        # Root entry also included by build_target_module_map.
        fns_total = 0
        fns_skipped = 0
        fns_skipped_sqlite = 0
        for rel in files_for_target:
            inf = all_infos.get(rel)
            if inf is not None:
                fns_total += inf.test_fns_total
                fns_skipped += inf.test_fns_total - inf.count_runnable(redb_features)
                fns_skipped_sqlite += inf.test_fns_total - inf.count_runnable(sqlite_features)
        total_skipped_test_fns_all += fns_skipped
        total_skipped_test_fns_sqlite += fns_skipped_sqlite
        skipped_pct = round(100.0 * fns_skipped / fns_total, 2) if fns_total else 0.0
        if req:
            skip_kind = "target-excluded-by-required-features"
        elif fns_total == 0 and per_target_file_level_zero_modules[tname]:
            skip_kind = "target-partial-or-zero-check"
        elif fns_skipped > 0:
            skip_kind = "partial-silent-skip"
        else:
            skip_kind = "no-known-silent-skip"
        target_summaries.append({
            "target": tname,
            "required_features": list(req),
            "file_level_gated_modules_excluded": len(per_target_file_level_zero_modules[tname]),
            "test_fns_estimated_total": fns_total,
            "test_fns_estimated_skipped": fns_skipped,
            "test_fns_estimated_runnable_redb": fns_total - fns_skipped,
            "test_fns_estimated_runnable_sqlite": fns_total - fns_skipped_sqlite,
            "skip_pct": skipped_pct,
            "classification": skip_kind,
        })
    zero_test_targets = [
        r["target"] for r in target_summaries
        if not r["required_features"] and r["test_fns_estimated_total"] > 0
        and r["test_fns_estimated_skipped"] == r["test_fns_estimated_total"]
    ]
    zero_test_targets_sqlite = [
        r["target"] for r in target_summaries
        if not r["required_features"] and r["test_fns_estimated_runnable_sqlite"] == 0
    ]
    zero_test_targets_redb = [
        r["target"] for r in target_summaries
        if not r["required_features"] and r["test_fns_estimated_runnable_redb"] == 0
    ]
    return {
        "feature_config": f"--no-default-features --features {','.join(sorted(redb_features))}",
        "sqlite_feature_config": f"default features ({','.join(sorted(sqlite_features))})",
        "targets_excluded_by_required_features": sum(1 for r in target_summaries if r["required_features"]),
        "default_targets_compiled": sum(1 for r in target_summaries if not r["required_features"]),
        "targets_compiling_entirely_to_zero_tests_estimate": zero_test_targets,
        "targets_compiling_to_zero_tests_redb_estimate": zero_test_targets_redb,
        "targets_compiling_to_zero_tests_sqlite_estimate": zero_test_targets_sqlite,
        "partial_skip_targets": [r["target"] for r in target_summaries if r["classification"] == "partial-silent-skip"],
        "file_level_gated_modules_silently_empty": sum(1 for inf in all_infos.values() if inf.file_predicates and inf.file_disabled),
        "module_level_gates_silently_empty": sum(inf.module_disabled_count for inf in all_infos.values()),
        "estimated_test_fns_skipped_across_targets": total_skipped_test_fns_all,
        "estimated_test_fns_skipped_across_targets_sqlite_lane": total_skipped_test_fns_sqlite,
        "per_target": target_summaries,
    }


def format_summary(stats: dict, ok: bool) -> str:
    ss = stats["silent_skip_summary_redb"]
    lines = [
        f"status: {'PASS' if ok else 'FAIL'}",
        f"cargo_test_targets: {stats['cargo_test_targets']}",
        f"index_targets: {stats['index_targets']}",
        f"ledger_rows_total: {stats['ledger_rows_total']}",
        f"ledger_target_rows: {stats['ledger_target_rows']}",
        f"ledger_file_rows: {stats['ledger_file_rows']}",
        f"storage_sqlite_files_total: {stats['storage_sqlite_files_total']}",
        f"cfg_gated_files: {stats['cfg_gated_files']}",
        f"runtime_cfg_only_files: {stats['runtime_cfg_only_files']}",
        f"file_level_files: {stats['file_level_files']}",
        f"module_level_gates: {stats['module_level_gates']}",
        f"module_level_files: {stats['module_level_files']}",
        f"item_level_files: {stats['item_level_files']}",
        f"sqr01_additional_item_files: {stats['sqr01_additional_item_files']}",
        f"cfg_attrs: {stats['cfg_attrs']}",
        f"cfg_attr_attrs: {stats['cfg_attr_attrs']}",
        f"redb_feature_config: {ss['feature_config']}",
        f"targets_excluded_by_required_features: {ss['targets_excluded_by_required_features']}",
        f"default_targets_compiled: {ss['default_targets_compiled']}",
        f"targets_compiling_to_zero_tests_estimate: {len(ss['targets_compiling_entirely_to_zero_tests_estimate'])}",
        f"targets_compiling_to_zero_tests_redb_estimate: {len(ss['targets_compiling_to_zero_tests_redb_estimate'])}",
        f"targets_compiling_to_zero_tests_sqlite_estimate: {len(ss['targets_compiling_to_zero_tests_sqlite_estimate'])}",
        f"estimated_test_fns_skipped_across_targets_sqlite_lane: {ss['estimated_test_fns_skipped_across_targets_sqlite_lane']}",
        f"partial_skip_targets_count: {len(ss['partial_skip_targets'])}",
        f"file_level_gated_modules_silently_empty: {ss['file_level_gated_modules_silently_empty']}",
        f"estimated_test_fns_skipped_across_targets: {ss['estimated_test_fns_skipped_across_targets']}",
        "category_counts_files: " + json.dumps(stats["category_counts_files"], sort_keys=True),
    ]
    return "\n".join(lines)


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    # This script lives at tests/check_backend_test_accountability.py: parents[1] is the repo root.
    default_root = Path(__file__).resolve().parents[1]
    parser.add_argument("--repo-root", type=Path, default=default_root, help="Repository root (default: parent of the tests/ directory holding this script)")
    parser.add_argument("--ledger", type=Path, default=None, help=f"Ledger TSV path (default: <repo-root>/{DEFAULT_LEDGER_REL})")
    parser.add_argument("--summary", action="store_true", help="Print accountability and Redb silent-skip summary")
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON report to stdout")
    parser.add_argument("--strict", action="store_true", help="Treat hygiene warnings (sort order, category drift) as errors")
    parser.add_argument("--write-ledger", action="store_true", help="Regenerate the ledger deterministically from Cargo.toml and tests/ gates, then audit.")
    args = parser.parse_args(argv)
    if args.write_ledger:
        target_ledger = args.ledger or (args.repo_root.resolve() / DEFAULT_LEDGER_REL)
        gen_rows, _st, _infos = build_expected_ledger_rows(args.repo_root.resolve())
        write_ledger(gen_rows, target_ledger)

    result = audit(args.repo_root, args.ledger, strict=args.strict)
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        if args.summary or result["ok"]:
            print(format_summary(result["summary"], result["ok"]))
        for w in result["warnings"]:
            print(f"WARNING: {w}", file=sys.stderr)
        for e in result["errors"]:
            print(f"ERROR: {e}", file=sys.stderr)
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
