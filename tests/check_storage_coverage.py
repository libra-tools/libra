#!/usr/bin/env python3
"""Frozen per-test storage coverage baseline (SQR-02 accountability, codex-3 P1-15).

Lives at ``tests/check_storage_coverage.py``; the repository root defaults to the parent
of the ``tests/`` directory holding this script (``parents[1]``) -- the same depth
``scripts/`` used to have. Stdlib only, Python 3.9 compatible.

What it discovers
-----------------
Every ``#[test]`` / ``#[tokio::test]`` function (including ``#[cfg_attr(<cond>, test)]``)
compiled into every Cargo ``[[test]]`` target, by expanding the Rust module tree with the
same resolution rules as ``tests/check_backend_test_accountability.py`` (root target file,
``#[path = "..."]``, ``mod x;`` -> ``x.rs`` / ``x/mod.rs``, inline ``mod x { ... }``). For
each ``(target, file, test_path)`` -- ``test_path`` being the full Rust module path the
test is compiled under (``fn_name`` at the target root, ``mod_a::mod_b::fn_name`` below
``mod`` declarations, built from the ``mod`` *identifiers* even when ``#[path = "..."]``
renames the file on disk; inline ``mod`` nesting and ``mod`` blocks inside ``macro_rules!``
expansions included) -- it records:
  * ``ignored`` -- carries ``#[ignore]`` / ``#[ignore = "reason"]`` (or a dual-lane-wide
    ``#[cfg_attr(<cond>, ignore)]``).
  * ``gating`` -- the storage-backend ``cfg(feature = ...)`` scope enclosing the test
    (file-level ``#![cfg]``, parent ``#[cfg] mod x;`` chain, inline module or item gate):
      ``ungated``     compiled in the pure SQLite lane, the pure Redb lane and the dual build
      ``sqlite-only`` compiled only when ``storage-sqlite`` is enabled (compat-offline-core)
      ``redb-only``   compiled only when ``storage-redb,storage-queue`` is enabled
      ``dual-only``   compiled only when both backends are enabled
      ``unreachable`` compiled in none of the three lane feature sets
    Platform / non-storage feature predicates (``unix``, ``feature = "test-network"``, ...)
    are pruned before evaluation and never narrow or invert a storage lane; inside
    ``any(...)`` a platform-only disjunct is ignored, so such tests are reported by their
    storage-feature disjunct only.

Attribute semantics (P1-13)
-------------------------
``#[cfg_attr(<cond>, a1, a2)]`` is evaluated per applied attribute (nested parentheses and
nested ``cfg_attr`` supported); only attributes that gate item existence contribute:
  * non-gating attributes (``allow``, ``expect``, ``warn``, ``deny``, ``forbid``, ``doc``,
    ``deprecated``, ``inline``, ``must_use``, ``serial``, ``should_panic``, ...) never
    restrict existence -- ``#[cfg_attr(feature = "storage-sqlite", allow(dead_code))]``
    ``#[test] fn`` is an ungated test runnable in both lanes;
  * ``cfg_attr(<cond>, cfg(p))`` compiles the item away only when ``<cond>`` holds AND ``p``
    fails (existence predicate ``any(not(<cond>), p)``);
  * ``cfg_attr(<cond>, test)`` / ``cfg_attr(<cond>, tokio::test(..))`` make the item a test
    only while ``<cond>`` holds, unless an unconditional ``#[test]`` is present as well;
  * ``cfg_attr(<cond>, ignore)`` ignores the test in every lane where ``<cond>`` holds
    (tracked per lane, never reported as non-existent);
  * unconditional ``#[cfg(p)]`` works as before.

Macro-generated tests (P1-12)
----------------------------
Tests produced through ``macro_rules!`` are recorded under their *concrete* names. Every
``macro_rules!`` definition in a test target is parsed (matcher / transcriber rules,
metavariables, ``$(...)?`` / ``*`` / ``+`` repetitions with separators, nested macro
invocations such as ``m!(@impl ...)`` helper rules); every invocation in the definition's
textual scope is matched against the rules, substituted and expanded recursively, and the
resulting ``#[test]`` items are attributed to the invocation site with BOTH the macro
definition's cfg scope and the invocation site's enclosing ``#[cfg]`` / module / file
predicates. Deleting one ``m!(case_one, ...)`` invocation while keeping the macro therefore
removes ``case_one`` from discovery and fails the frozen baseline. Fail-closed: any
``$placeholder`` surviving expansion, any unmatched invocation of a test-defining macro and
any invocation of a test-defining macro without a definition in scope is an error in every
mode, ``--write-baseline`` refuses to write while such errors exist, and baseline rows whose
name contains ``$`` are rejected (strict and non-strict).

Compiled manifest reconciliation (``--nextest-manifest LANE=PATH``, repeatable)
------------------------------------------------------------------------------
Each manifest is a ``cargo nextest list --tests --run-ignored all --message-format oneline``
dump (``<pkg>::<target> <path>``, ``<pkg> <path>``, ``<pkg>::bin/<bin> <path>``;
``terse`` ``<binary>: <path>`` and libtest ``cargo test -- --list`` ``<path>: test``
are also accepted), one lane per storage feature set: ``sqlite`` / ``redb`` / ``dual``.
``[[test]]`` target entries listed for a lane are reconciled against the tests static
discovery compiles in that lane on ``--manifest-os`` (default host OS) plus any
``--manifest-feature`` extras (ignored tests included; target ``required-features`` are
evaluated against the lane feature set expanded through the Cargo ``[features]`` closure):
every test is matched by its FULL module-qualified ``test_path`` (never collapsed to the
leaf function name, which would hide colliding ``mod_a::f`` / ``mod_b::f`` pairs), so a
compiled test missing from the manifest, a disabled/extra manifest entry, an unknown
binary, a target absent from the lane manifest or a lane mismatch fails closed. For bare
``libtest --list`` manifests (binary unknown) a listed path must belong to exactly one
target enabled in the lane; a path owned by several enabled targets is an ambiguous
cross-target collision and fails closed.

Baseline contract (``tests/storage_coverage_baseline.json``, schema ``v2``)
---------------------------------------------------------------------------
Every baseline row carries the full module-qualified test identity ``test_path``
(``fn_name`` at the target root, ``mod_a::mod_b::fn_name`` below ``mod``
declarations -- exactly the path ``cargo nextest list`` / ``libtest --list`` print), the
leaf ``name`` for readability, the per-lane compilation vector ``compiled_lanes`` and
the per-lane ignore vector ``ignored_lanes`` (``#[cfg_attr(<cond>, ignore)]`` is lane
conditional), plus the derived ``ignored`` (widest-lane view) and ``gating``.
The baseline is a frozen floor, never a ceiling. ``--baseline`` (default path
``tests/storage_coverage_baseline.json``) fails closed when:
  * the baseline is missing, malformed JSON, has duplicate keys / duplicate test rows,
    a wrong ``schema`` / ``lanes`` block, an unknown ``gating`` value, a ``test_path``
    inconsistent with its leaf ``name`` or the ``gating`` / ``ignored`` flags inconsistent
    with the lane vectors, or a test name still carrying a ``$`` macro template placeholder;
  * ANY non-waived baseline test function is missing from live discovery -- this
    includes ordinary ungated tests, so deleting a plain test is detected even though
    target rows and gate counts are unchanged;
  * a baseline test changed its ``compiled_lanes`` / ``ignored_lanes`` vectors (or the
    derived ``ignored`` flag / ``gating`` scope) without a waiver -- catching both a
    ``#[cfg_attr(not(feature = "storage-redb"), ignore)]`` addition and a dual-build-only
    availability drop such as ``(True, True, True) -> (True, True, False)``;
  * ANY baseline-active target (a target the baseline recorded with at least one
    runnable test in some lane) discovers ``0`` runnable tests in every lane, or
    ``0`` runnable tests in an individual lane that had ``> 0`` in the baseline.
``--strict`` additionally rejects waivers and tests discovered live but absent from the
frozen baseline (stale baseline: re-run ``--write-baseline`` after review).

``--write-baseline`` builds the candidate document in memory, validates it (schema,
row consistency, self-verification) and evaluates every other error source (macro
expansion, unresolved modules, ``--adapter-baseline``, ``--nextest-manifest``) BEFORE
 touching the baseline file; only an error-free run replaces it, atomically (temp file
+ ``fsync`` + ``os.replace``). Any failing check leaves the previous baseline untouched
byte-for-byte and exits non-zero. ``--adapter-baseline`` verifies the contract
self-consistency between this script and ``check_backend_test_accountability.py`` (same
target set, same module expansion and inherited gates, same per-target test counts, same
per-test storage-lane evaluation for every test whose gates are pure storage predicates
(``adapter_predicates_checked``), same per-lane zero-runnable target sets, same crate-level
Redb-only classification, same repo-root default).
"""

from __future__ import annotations

import argparse
import collections
import json
import os
from pathlib import Path
import re
import string
import sys
import tempfile
from typing import Dict, Iterable, List, Optional, Sequence, Set, Tuple

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import check_backend_test_accountability as acct  # noqa: E402  (sibling module, same directory)

SCHEMA = "libra.storage-coverage-baseline.v2"
DEFAULT_BASELINE_REL = "tests/storage_coverage_baseline.json"
STORAGE_FEATURES: Tuple[str, ...] = tuple(acct.BACKEND_FEATURE_NAMES)
LANES: Dict[str, Tuple[str, ...]] = {
    "sqlite": tuple(acct.DEFAULT_SQLITE_FEATURES),
    "redb": tuple(acct.DEFAULT_REDB_FEATURES),
    "dual": tuple(acct.DEFAULT_SQLITE_FEATURES) + tuple(acct.DEFAULT_REDB_FEATURES),
}
LANE_ORDER = ("sqlite", "redb", "dual")
GATING_VALUES = ("ungated", "sqlite-only", "redb-only", "dual-only", "unreachable")
# Storage feature predicates are monotone in the feature set (dual = sqlite | redb), so a
# test enabled in either pure lane is enabled in the dual build as well.
GATING_BY_LANES: Dict[Tuple[bool, bool, bool], str] = {
    (True, True, True): "ungated",
    (True, False, False): "sqlite-only",
    (False, True, True): "redb-only",
    (False, False, True): "dual-only",
    (False, False, False): "unreachable",
    # Non-monotone constructions (`not(any(...))`, mixed all/any) can reach the
    # remaining combinations; classify by the pure lanes they run in.
    (True, False, True): "sqlite-only",
    (False, True, False): "redb-only",
    (True, True, False): "ungated",
}
TEST_ATTR_RE = re.compile(r"#\s*\[\s*(?:::)?(?:[A-Za-z0-9_]+::)*test\b")
IGNORE_ATTR_RE = re.compile(r"#\s*\[\s*ignore\b")
CFG_ATTR_RE = re.compile(r"#\s*\[\s*cfg_attr\s*\(")
# Macro-generated tests (`fn $name()` inside macro_rules!) are keyed by their fragment id.
FN_NAME_RE = re.compile(
    r'\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+|async\s+|unsafe\s+|extern\s+(?:"[^"]*"\s+)?)*fn\s+([A-Za-z_$][A-Za-z0-9_$]*)'
)
PATH_ATTR_RE = re.compile(r'#\[path\s*=\s*"([^"]+)"\]')
# `compiled_lanes` / `ignored_lanes` are {sqlite, redb, dual} boolean vectors; `ignored`
# (widest-lane view) and `gating` (scope label) are derived from them for readability.
TEST_KEY_ORDER = (
    "target", "file", "name", "test_path", "compiled_lanes", "ignored_lanes", "ignored", "gating",
)
LANE_VECTOR_KEYS: Tuple[str, str, str] = LANE_ORDER
TARGET_KEY_ORDER = (
    "file", "required_features", "crate_level_backend_gate", "tests_total",
    "runnable_sqlite", "runnable_redb", "runnable_dual", "runnable_any",
)


# ---------------------------------------------------------------------------
# cfg evaluation (storage-lane aware; platform / other-feature predicates are neutral)
# ---------------------------------------------------------------------------


def eval_pred(pred: str, features: Set[str]) -> bool:
    """Evaluate a cfg predicate for a storage lane. Only `feature = "<name>"` leaves
    whose name is in `features` are decisive; any subtree that mentions no storage
    feature (unix, windows, target_os, debug_assertions, other features) is pruned to
    True *before* negation, so platform gates never narrow or invert a storage lane."""
    toks = acct.tokenize_cfg(pred)
    if not toks:
        return True
    expr, _ = acct.parse_cfg(toks, 0)
    if not _has_storage_leaf(expr):
        return True
    return _eval_expr(expr, features)


def _has_storage_leaf(expr: "acct.CfgExpr") -> bool:
    if expr.kind == "feature":
        return expr.value in STORAGE_FEATURES
    return any(_has_storage_leaf(c) for c in expr.children)


def _eval_expr(expr: "acct.CfgExpr", features: Set[str]) -> bool:
    kind = expr.kind
    if kind == "feature":
        return expr.value in features
    if kind == "not":
        child = expr.children[0]
        return not _eval_expr(child, features) if _has_storage_leaf(child) else True
    if kind == "all":
        return all(_eval_expr(c, features) if _has_storage_leaf(c) else True for c in expr.children)
    if kind == "any":
        return any(_eval_expr(c, features) if _has_storage_leaf(c) else False for c in expr.children)
    return True


def _parse_full_cfg_checked(pred: str) -> Optional[Tuple[str, object]]:
    """AST of a complete cfg predicate (every token consumed, parentheses balanced,
    no trailing comma) or None when it does not parse cleanly."""
    toks = acct.tokenize_cfg(pred)
    if not toks:
        return None
    depth = 0
    for i, tok in enumerate(toks):
        if tok == "(":
            depth += 1
        elif tok == ")":
            depth -= 1
            if depth < 0 or toks[i - 1] == ",":
                return None
        elif tok == "," and i + 1 < len(toks) and toks[i + 1] == ")":
            return None
    if depth != 0 or toks[-1] in (",", "("):
        return None
    try:
        node, pos = _parse_full_cfg(toks, 0)
    except (IndexError, ValueError):
        return None
    if pos != len(toks) or node == ("bare", ""):
        return None
    return node


def _pure_storage_leaves(node: Tuple[str, object]) -> bool:
    """True iff every leaf of the cfg AST is a storage `feature = "<f>"` flag."""
    kind, val = node
    if kind == "kv":
        key, value = val  # type: ignore[misc]
        return key == "feature" and value in STORAGE_FEATURES
    if kind == "not":
        children = val  # type: ignore[assignment]
        return len(children) == 1 and _pure_storage_leaves(children[0])
    if kind in ("all", "any"):
        children = val  # type: ignore[assignment]
        return bool(children) and all(_pure_storage_leaves(c) for c in children)
    return False  # bare flags (unix, target_os, ...), unknown keys, malformed nodes


def _storage_free_pred(pred: str) -> bool:
    """True when the predicate mentions no storage feature leaf at all."""
    toks = acct.tokenize_cfg(pred)
    if not toks:
        return False
    expr, _ = acct.parse_cfg(toks, 0)
    return not _has_storage_leaf(expr)


def _shared_gate_pred(pred: str, lane_sets: Dict[str, Set[str]]) -> bool:
    """True when both scripts must agree on `pred` in every lane: it is a pure storage
    predicate, or it has no storage leaf and the accountability evaluator enables it
    under every lane feature set (so this script's pruning and the accountability
    evaluation coincide). Platform gates the accountability checker treats
    pessimistically (`windows`, `target_os`, negations) stay outside the contract."""
    if _pure_storage_pred(pred):
        return True
    return _storage_free_pred(pred) and all(acct.cfg_attr_enabled(pred, lane_sets[l]) for l in lane_sets)


def _pure_storage_pred(pred: str) -> bool:
    """True when every leaf of the predicate is a storage `feature = ...` flag, so both
    scripts evaluate it identically (no platform / other-feature leaves to disagree on).
    The predicate is parsed into a cfg AST; any non-storage `kv` / `bare` leaf, a
    malformed tree or a predicate that does not consume all tokens returns False."""
    node = _parse_full_cfg_checked(pred)
    return node is not None and _pure_storage_leaves(node)


def enabled_lanes(preds: Sequence[str]) -> Tuple[bool, bool, bool]:
    return tuple(all(eval_pred(p, set(LANES[lane])) for p in preds) for lane in LANE_ORDER)


def gating_scope(lanes: Tuple[bool, bool, bool]) -> str:
    return GATING_BY_LANES[lanes]


# ---------------------------------------------------------------------------
# Attribute helpers (runs of outer attributes preceding one item)
# ---------------------------------------------------------------------------


def _norm_attr(raw_attr: str) -> str:
    return re.sub(r"\s+", " ", raw_attr).strip()


def _top_level_commas(inner: str) -> List[int]:
    """Offsets of depth-0 commas inside a balanced attribute body."""
    out: List[int] = []
    depth = 0
    for i, ch in enumerate(inner):
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "," and depth == 0:
            out.append(i)
    return out


def _split_top_level(inner: str) -> List[str]:
    """Split an attribute body on depth-0 commas (nested parentheses respected)."""
    parts: List[str] = []
    start = 0
    for i in _top_level_commas(inner):
        parts.append(inner[start:i])
        start = i + 1
    parts.append(inner[start:])
    return [p.strip() for p in parts if p.strip()]


def _attr_paren_content(attr_text: str) -> str:
    """Text between the parentheses of `#[name(body)]`; "" for `#[name]` / `#[name = value]`
    or an unbalanced body."""
    norm = _norm_attr(attr_text)
    m = re.match(r"#!?\[\s*(?:::)?[A-Za-z_][A-Za-z0-9_:]*", norm)
    if not m:
        return ""
    rest = norm[m.end():].lstrip()
    if not rest.startswith("("):
        return ""
    depth = 0
    for i in range(len(norm) - len(rest), len(norm)):
        if norm[i] == "(":
            depth += 1
        elif norm[i] == ")":
            depth -= 1
            if depth == 0:
                return norm[len(norm) - len(rest) + 1:i]
    return ""


def _attr_head(raw_attr: str) -> Tuple[str, str]:
    """(name, parenthesised body or "") of `#[name]` / `#[path::name(body)]` /
    `#[name = value]` (inner `#![...]` attributes are accepted too)."""
    norm = _norm_attr(raw_attr)
    m = re.match(r"#!?\[\s*((?:::)?[A-Za-z_][A-Za-z0-9_:]*)", norm)
    if not m:
        return "", ""
    return m.group(1), _attr_paren_content(norm)


class _AppliedAttr:
    """One attribute applied by a `#[cfg_attr(cond, attr)]` (cond = conjunction of the
    nested cfg_attr conditions that guard it)."""

    __slots__ = ("cond", "text")

    def __init__(self, cond: str, text: str):
        self.cond = cond
        self.text = text


def _flatten_cfg_attr(cond: str, inner: str) -> List[_AppliedAttr]:
    """Applied attributes of a cfg_attr body `inner` (after the condition) guarded by
    `cond`; nested `cfg_attr(c2, ...)` applications are guarded by `all(cond, c2)`."""
    out: List[_AppliedAttr] = []
    for piece in _split_top_level(inner):
        pname, pinner = _attr_head("#[" + piece + "]")
        if pname == "cfg_attr" and pinner:
            pcs = _split_top_level(pinner)
            if not pcs:
                continue
            out.extend(_flatten_cfg_attr(f"all({cond}, {pcs[0]})", pinner[pinner.index(pcs[0]) + len(pcs[0]):]))
            continue
        out.append(_AppliedAttr(cond, piece))
    return out


def _cfg_attr_applied(raw_attr: str) -> List[_AppliedAttr]:
    """Flatten `#[cfg_attr(c, a1, a2)]` into the applied attributes a1, a2 guarded by c."""
    name, inner = _attr_head(raw_attr)
    if name != "cfg_attr" or not inner:
        return []
    pcs = _split_top_level(inner)
    if not pcs:
        return []
    cond = pcs[0]
    return _flatten_cfg_attr(cond, inner[inner.index(cond) + len(cond):])


def _is_test_attr(head: str) -> bool:
    """`#[test]`, `#[tokio::test]`, `#[::std::prelude::*::test]` (never `test_case`)."""
    return bool(re.fullmatch(r"(?:::)?(?:[A-Za-z_][A-Za-z0-9_]*::)*test", head))


def _is_ignore_attr(head: str) -> bool:
    return head == "ignore"


def run_cfg_preds(raw_attrs: Sequence[str]) -> List[str]:
    """Conjunctive cfg conditions attached to an item by its attribute run.

    `#[cfg(p)]` contributes p. `#[cfg_attr(c, ...)]` contributes only for the
    attributes it applies that gate item existence: `cfg(p)` -> `any(not(c), p)`
    (the item is compiled away only when c holds AND p fails). Non-gating applied
    attributes (`allow`, `expect`, `doc`, `ignore`, `test`, ... ) never restrict
    item existence and contribute nothing."""
    preds: List[str] = []
    for raw_attr in raw_attrs:
        name, inner = _attr_head(raw_attr)
        if name == "cfg" and inner:
            preds.append(inner)
        elif name == "cfg_attr":
            for applied in _cfg_attr_applied(raw_attr):
                pname, pinner = _attr_head("#[" + applied.text + "]")
                if pname == "cfg" and pinner:
                    preds.append(f"any(not({applied.cond}), {pinner})")
    return [acct.normalize_expr(p) for p in preds]


def run_test_attr(raw_attrs: Sequence[str]) -> Tuple[List[str], bool]:
    """Return (gate conditions, is_test). An unconditional `#[test]` / `#[tokio::test]`
    makes the item a test in every lane; `#[cfg_attr(<cond>, test)]` /
    `#[cfg_attr(<cond>, tokio::test(...))]` makes it a test only while each listed
    condition holds, unless an unconditional test attribute is also present."""
    conds: List[str] = []
    for raw_attr in raw_attrs:
        name, _inner = _attr_head(raw_attr)
        if name and _is_test_attr(name):
            return [], True
        if name == "cfg_attr":
            for applied in _cfg_attr_applied(raw_attr):
                pname, _p = _attr_head("#[" + applied.text + "]")
                if _is_test_attr(pname):
                    conds.append(applied.cond)
    return [acct.normalize_expr(c) for c in conds], bool(conds)


def run_ignored(raw_attrs: Sequence[str]) -> Tuple[bool, List[str]]:
    """Return (ignored, lane_conditions). `#[ignore]` / `#[ignore = "reason"]` ignore
    the test in every lane; `#[cfg_attr(<cond>, ignore)]` ignores it only in lanes
    where <cond> holds (tracked per lane, never as non-existent)."""
    conds: List[str] = []
    for raw_attr in raw_attrs:
        name, _inner = _attr_head(raw_attr)
        if name and _is_ignore_attr(name):
            return True, []
        if name == "cfg_attr":
            for applied in _cfg_attr_applied(raw_attr):
                pname, _p = _attr_head("#[" + applied.text + "]")
                if _is_ignore_attr(pname):
                    conds.append(applied.cond)
    ignored = any(eval_pred(c, set(LANES["dual"])) for c in conds)  # widest lane
    return ignored, [acct.normalize_expr(c) for c in conds]


def fn_name_at(masked: str, pos: int) -> Optional[str]:
    m = FN_NAME_RE.match(masked, pos)
    return m.group(1) if m else None


# ---------------------------------------------------------------------------
# Rust token trees & macro_rules! expansion (P1-12: concrete macro-generated test names)
# ---------------------------------------------------------------------------


class MacroExpansionError(Exception):
    """Raised when a macro invocation cannot be expanded (fail-closed signal)."""


_PUNCT_CHARS = set("!#%&*+,-./:;<=>?@^|~")


def tokenize_rust(text: str) -> List[Tuple[str, str]]:
    """Tokenise Rust source into (kind, text) pairs: id / num / str / char / life /
    punct / delim. Comments and whitespace are dropped; `$` is always its own token."""
    toks: List[Tuple[str, str]] = []
    raw_re = re.compile(r'(?:b?r)(#*)"')
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c.isspace():
            i += 1
            continue
        if c == "/" and text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j == -1 else j
            continue
        if text.startswith("/*", i):
            depth = 1
            i += 2
            while i < n and depth:
                if text.startswith("/*", i):
                    depth += 1
                    i += 2
                elif text.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if (c == "r" and (text.startswith('r#"', i) or text.startswith('r"', i))
                or text.startswith('br#"', i) or text.startswith('br"', i)):
            m = raw_re.match(text, i)
            assert m is not None  # INVARIANT: guarded by the startswith checks above
            close = '"' + m.group(1)
            j = text.find(close, m.end())
            j = n if j == -1 else j + len(close)
            toks.append(("str", text[i:j]))
            i = j
            continue
        if c == '"' or text.startswith('b"', i):
            i += 1 if text.startswith('b"', i) else 0
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            toks.append(("str", text[i:j + 1]))
            i = j + 1
            continue
        if text.startswith("b'", i):
            j = text.find("'", i + 2)
            j = n if j == -1 else j + 1
            toks.append(("char", text[i:j]))
            i = j
            continue
        if c == "'":
            if i + 1 < n and text[i + 1] == "\\":
                j = text.find("'", i + 2)
                j = n if j == -1 else j
                toks.append(("char", text[i:j + 1]))
                i = j + 1
            elif i + 1 < n and (text[i + 1].isalnum() or text[i + 1] == "_") and not (i + 2 < n and text[i + 2] == "'"):
                j = i + 1
                while j < n and (text[j].isalnum() or text[j] == "_"):
                    j += 1
                toks.append(("life", text[i:j]))
                i = j
            else:
                j = min(text.find("'", i + 1), n) if "'" in text[i + 1:] else n
                toks.append(("char", text[i:j + 1]))
                i = j + 1
            continue
        if c == "r" and text.startswith("r#", i) and i + 2 < n and (text[i + 2].isalpha() or text[i + 2] == "_"):
            j = i + 2
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            toks.append(("id", text[i:j]))
            i = j
            continue
        if c.isalpha() or c == "_":
            j = i
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            toks.append(("id", text[i:j]))
            i = j
            continue
        if c.isdigit():
            j = i
            while j < n:
                ch = text[j]
                if ch.isalnum() or ch == "_":
                    j += 1
                elif ch == "." and j + 1 < n and text[j + 1].isdigit():
                    j += 1
                elif ch in "+-" and j > i and text[j - 1] in "eEpP":
                    j += 1
                else:
                    break
            toks.append(("num", text[i:j]))
            i = j
            continue
        if c in "()[]{}":
            toks.append(("delim", c))
            i += 1
            continue
        if c == "$":
            toks.append(("punct", "$"))
            i += 1
            continue
        j = i
        while j < n and text[j] in _PUNCT_CHARS:
            j += 1
        toks.append(("punct", text[i:j]))
        i = j
    return toks


class Group:
    """A delimited token tree."""
    __slots__ = ("open", "close", "items")

    def __init__(self, open_: str, close: str, items: List[object]):
        self.open = open_
        self.close = close
        self.items = items

    def __eq__(self, other) -> bool:
        return (isinstance(other, Group) and self.open == other.open and self.close == other.close
                and len(self.items) == len(other.items)
                and all(_tree_equal(a, b) for a, b in zip(self.items, other.items)))

    def __repr__(self) -> str:
        return f"Group({self.open!r}, {render(self.items)!r})"


def _tree_equal(a, b) -> bool:
    if isinstance(a, Group) or isinstance(b, Group):
        return a == b
    return a[0] == b[0] and a[1] == b[1]


def parse_trees(toks: Sequence[Tuple[str, str]]) -> List[object]:
    """Build token trees from a flat token list (tokens / Group nodes)."""
    stack: List[List[object]] = [[]]
    closers: List[str] = []
    pairs = {"(": ")", "[": "]", "{": "}"}
    for kind, text in toks:
        if kind == "delim":
            if text in pairs:
                closers.append(pairs[text])
                stack.append([])
            else:
                if not closers or closers[-1] != text:
                    raise MacroExpansionError(f"unbalanced delimiter {text!r}")
                items = stack.pop()
                closer = closers.pop()
                stack[-1].append(Group(dict((v, k) for k, v in pairs.items())[closer], closer, items))
        else:
            stack[-1].append((kind, text))
    if closers:
        raise MacroExpansionError("unterminated delimited group")
    return stack[0]


def _has_dollar(items: Sequence[object]) -> bool:
    for it in items:
        if not isinstance(it, Group):
            if it == ("punct", "$"):
                return True
        elif _has_dollar(it.items):
            return True
    return False


def render(items: Sequence[object]) -> str:
    parts: List[str] = []
    for it in items:
        if isinstance(it, Group):
            parts.append(it.open + " " + render(it.items) + " " + it.close)
        elif isinstance(it, _TMeta):
            parts.append("$" + it.name)
        elif isinstance(it, _TRep):
            parts.append("$( " + render(it.body) + " )" + (_tok_text(it.sep) if it.sep is not None else "") + it.op)
        else:
            parts.append(it[1])
    return _join_tokens(parts)


_WORDISH = set(string.ascii_letters + string.digits + "_$") | {'"'}


def _join_tokens(parts: Sequence[str]) -> str:
    """Join rendered tokens with a space only where two word-like characters would
    otherwise fuse (`fn` + `name`); `#[test]`, `tokio::test(..)` and `name()` therefore
    render as contiguous text the attribute scanners accept."""
    out: List[str] = []
    for part in parts:
        if out and part and out[-1] and out[-1][-1] in _WORDISH and part[0] in _WORDISH:
            out.append(" ")
        out.append(part)
    return "".join(out)


def _is_dollar(it: object) -> bool:
    return not isinstance(it, Group) and it == ("punct", "$")


def _tok_text(it: object) -> str:
    return it[1] if not isinstance(it, Group) else it.open + render(it.items) + it.close


# Fragment specifiers that consume a (longest-first, backtracking) balanced prefix
# of the input rather than exactly one token tree.
_PREFIX_FRAGS = {"expr", "expr_2021", "ty", "path", "pat", "pat_param", "stmt", "meta", "item", "items"}
_FRAGS = _PREFIX_FRAGS | {"ident", "tt", "literal", "lifetime", "vis", "block"}
_REP_OPS = ("*", "+", "?")


class _Lit:
    __slots__ = ("tree",)

    def __init__(self, tree: object):
        self.tree = tree


class _Meta:
    __slots__ = ("name", "frag")

    def __init__(self, name: str, frag: str):
        self.name = name
        self.frag = frag


class _RepPat:
    __slots__ = ("pats", "sep", "op")

    def __init__(self, pats: List[object], sep: Optional[object], op: str):
        self.pats = pats
        self.sep = sep
        self.op = op


class _TMeta:
    __slots__ = ("name",)

    def __init__(self, name: str):
        self.name = name


class _TRep:
    __slots__ = ("body", "sep", "op")

    def __init__(self, body: List[object], sep: Optional[object], op: str):
        self.body = body
        self.sep = sep
        self.op = op


class Seq:
    """A metavariable binding nested one repetition deep (list of frames)."""
    __slots__ = ("items",)

    def __init__(self, items: List[object]):
        self.items = items


def _split_glued(items: List[object], j: int) -> Tuple[List[object], int]:
    """Split a glued punctuation run at `items[j]` (`?,` -> `?` + `,`) so the operator /
    separator / rest are examined one character at a time, as rustc does."""
    if j < len(items) and not isinstance(items[j], Group) and items[j][0] == "punct" and len(items[j][1]) > 1:
        return items[:j] + [("punct", items[j][1][0]), ("punct", items[j][1][1:])] + items[j + 1:], j
    return items, j


def _parse_matcher(items: List[object]) -> List[object]:
    pats: List[object] = []
    i = 0
    while i < len(items):
        it = items[i]
        if _is_dollar(it):
            nxt = items[i + 1] if i + 1 < len(items) else None
            if nxt is not None and not isinstance(nxt, Group) and nxt == ("punct", "$"):
                pats.append(_Lit(("punct", "$")))
                i += 2
                continue
            if isinstance(nxt, Group):
                j = i + 2
                items, j = _split_glued(items, j)
                sep: Optional[object] = None
                if j < len(items) and not isinstance(items[j], Group) and items[j][1] in _REP_OPS:
                    op = items[j][1]
                    j += 1
                elif j + 1 < len(items):
                    sep = items[j]
                    items, j = _split_glued(items, j + 1)
                    if isinstance(items[j], Group) or items[j][1] not in _REP_OPS:
                        raise MacroExpansionError("repetition must end with *, + or ?")
                    op = items[j][1]
                    j += 1
                else:
                    raise MacroExpansionError("repetition must end with *, + or ?")
                pats.append(_RepPat(_parse_matcher(nxt.items), sep, op))
                i = j
                continue
            if (nxt is None or isinstance(nxt, Group) or nxt[0] != "id" or i + 3 >= len(items)
                    or items[i + 2] != ("punct", ":") or isinstance(items[i + 3], Group)
                    or items[i + 3][1] not in _FRAGS):
                raise MacroExpansionError(f"unsupported metavariable at {render(items[i:i + 4])!r}")
            pats.append(_Meta(nxt[1], items[i + 3][1]))
            i += 4
            continue
        if isinstance(it, Group):
            pats.append(_Lit(_parse_matcher(it.items) if _has_dollar(it.items) else it))
        else:
            pats.append(_Lit(it))
        i += 1
    return pats


def _parse_transcriber(items: List[object]) -> List[object]:
    out: List[object] = []
    i = 0
    while i < len(items):
        it = items[i]
        if _is_dollar(it):
            nxt = items[i + 1] if i + 1 < len(items) else None
            if nxt is not None and not isinstance(nxt, Group) and nxt == ("punct", "$"):
                out.append(("punct", "$"))
                i += 2
                continue
            if isinstance(nxt, Group):
                j = i + 2
                items, j = _split_glued(items, j)
                sep: Optional[object] = None
                if j < len(items) and not isinstance(items[j], Group) and items[j][1] in _REP_OPS:
                    op = items[j][1]
                    j += 1
                elif j + 1 < len(items):
                    sep = items[j]
                    items, j = _split_glued(items, j + 1)
                    if isinstance(items[j], Group) or items[j][1] not in _REP_OPS:
                        op = None
                    else:
                        op = items[j][1]
                        j += 1
                else:
                    op = None
                if op not in _REP_OPS:
                    raise MacroExpansionError(
                        f"transcriber repetition must end with *, + or ? (near {render(items[max(i - 2, 0):i + 6])[:120]!r})")
                out.append(_TRep(_parse_transcriber(nxt.items), sep, op))
                i = j
                continue
            if nxt is None or isinstance(nxt, Group) or nxt[0] != "id":
                raise MacroExpansionError(f"unsupported transcriber metavariable near {render(items[i:i + 3])!r}")
            if nxt[1] == "crate":
                out.append(("punct", "$"))
                out.append(nxt)
            else:
                out.append(_TMeta(nxt[1]))
            i += 2
            continue
        if isinstance(it, Group):
            out.append(Group(it.open, it.close, _parse_transcriber(it.items) if _has_dollar(it.items) else list(it.items)))
            i += 1
            continue
        out.append(it)
        i += 1
    return out


class MacroDef:
    """One `macro_rules! name { (matcher) => {transcriber}; ... }` definition."""

    def __init__(self, name: str, rel: str, pos: int, end: int, preds: List[str]):
        self.name = name
        self.rel = rel
        self.pos = pos
        self.end = end
        self.preds = preds  # cfg conditions attached to the definition site
        self.arms: List[Tuple[List[object], List[object]]] = []
        self.error: Optional[str] = None
        self.invoked: List[str] = []  # macro names invoked from the transcribers
        self.test_relevant = False  # set by Discovery once every definition is known

    def parse(self, raw: str):
        # fail-closed relevance: a body that *textually* defines a test attribute is
        # test-defining even when its rules cannot be parsed
        self.body_text = acct.mask_rust(raw)[self.pos:self.end]
        self.body_test_re = bool(re.search(
            r"#\s*\[\s*(?:[A-Za-z0-9_]+::)*test\b|fn\s+\$", raw[self.pos:self.end]))
        try:
            trees = parse_trees(tokenize_rust(raw[self.pos:self.end]))
            body = next((t.items for t in trees if isinstance(t, Group)), [])
        except MacroExpansionError as exc:
            self.error = f"{self.rel}: macro_rules! {self.name}: {exc}"
            return
        i = 0
        while i < len(body):
            matcher = body[i]
            if not isinstance(matcher, Group) or i + 1 >= len(body) or _tok_text(body[i + 1]) not in ("=>", "=", ">"):
                self.error = f"{self.rel}: macro_rules! {self.name}: malformed rule {i + 1} matcher"
                return
            j = i + 2
            if _tok_text(body[i + 1]) == "=" and j < len(body) and _tok_text(body[j]) == ">":
                j += 1
            if j >= len(body) or not isinstance(body[j], Group):
                self.error = f"{self.rel}: macro_rules! {self.name}: malformed rule {i + 1} transcriber"
                return
            try:
                self.arms.append((_parse_matcher(matcher.items), _parse_transcriber(body[j].items)))
            except MacroExpansionError as exc:
                self.error = f"{self.rel}: macro_rules! {self.name}: {exc}"
                return
            j += 1
            if j < len(body) and _tok_text(body[j]) == ";":
                j += 1
            i = j


class _MatchBudget:
    __slots__ = ("left",)

    def __init__(self, limit: int = 200000):
        self.left = limit

    def spend(self):
        self.left -= 1
        if self.left < 0:
            raise MacroExpansionError("macro matcher budget exhausted (ambiguous pattern)")


def _tok_matches(sep: object, it: object) -> bool:
    """Exact token-tree equality (a separator is a single token; delimiters matter)."""
    if isinstance(sep, Group) or isinstance(it, Group):
        return sep == it
    return sep[0] == it[0] and sep[1] == it[1]


# Depth-0 tokens that can never continue an expression / type / pattern fragment (rustc's
# `expr` matchers stop there too; `stmt` may carry `=` and `;`, `pat` keeps `=` and `in`).
_PREFIX_STOP = {",", ";", "=>", "="}
_STMT_STOP = {",", "=>"}


def _balanced_prefixes(inp: List[object], pos: int, stop: Set[str]) -> Iterable[int]:
    """End offsets of balanced prefixes of inp[pos:], longest first; a prefix never
    spans a depth-0 token in `stop` (delimited groups are single token trees)."""
    end = pos
    while end < len(inp) and (isinstance(inp[end], Group) or inp[end][1] not in stop):
        end += 1
    while end > pos:
        yield end
        end -= 1


def _frag_alternatives(frag: str, inp: List[object], pos: int) -> Iterable[List[object]]:
    if frag in _PREFIX_FRAGS:
        stop = _STMT_STOP if frag == "stmt" else _PREFIX_STOP
        for end in _balanced_prefixes(inp, pos, stop):
            yield inp[pos:end]
        return
    if pos >= len(inp):
        if frag == "vis":
            yield []
        return
    it = inp[pos]
    if frag == "tt":
        yield [it]
    elif frag in ("ident", "lifetime"):
        if not isinstance(it, Group) and it[0] in ("id", "life"):
            yield [it]
    elif frag == "literal":
        if not isinstance(it, Group) and (it[0] in ("num", "str", "char") or it[1] in ("true", "false")):
            yield [it]
    elif frag == "block":
        if isinstance(it, Group) and it.open == "{":
            yield [it]
        elif not isinstance(it, Group) and it[1] in ("unsafe", "async", "move") and pos + 1 < len(inp) and isinstance(inp[pos + 1], Group) and inp[pos + 1].open == "{":
            yield inp[pos:pos + 2]
    elif frag == "vis":
        if not isinstance(it, Group) and it[1] == "pub":
            if pos + 1 < len(inp) and isinstance(inp[pos + 1], Group) and inp[pos + 1].open == "(":
                yield inp[pos:pos + 2]
            yield [it]
        yield []
    else:
        raise MacroExpansionError(f"unsupported fragment specifier {frag!r}")


def _match_one(pat: object, inp: List[object], pos: int, b: Dict[str, object], budget: _MatchBudget):
    budget.spend()
    if isinstance(pat, _Lit):
        if pos >= len(inp):
            return
        tree = pat.tree
        if isinstance(tree, list):  # literal group that contains metavariables
            if not isinstance(inp[pos], Group):
                return
            for end, b2 in _match_seq(tree, inp[pos].items, 0, b, budget):
                if end == len(inp[pos].items):
                    yield pos + 1, b2
            return
        if _tok_matches(tree, inp[pos]):
            yield pos + 1, b
        return
    if isinstance(pat, _Meta):
        if pat.name in b:
            raise MacroExpansionError(f"metavariable ${pat.name} bound twice")
        for val in _frag_alternatives(pat.frag, inp, pos):
            nb = dict(b)
            nb[pat.name] = val
            yield pos + len(val), nb
        return
    if isinstance(pat, _RepPat):
        yield from _match_rep(pat, 0, pos, b, inp, budget)
        return
    raise MacroExpansionError("unknown matcher node")


def _match_rep(pat: _RepPat, count: int, pos: int, b: Dict[str, object], inp: List[object],
               budget: _MatchBudget):
    """Yield (pos, bindings) for a repetition, greedy (more iterations first).
    Each iteration is matched with fresh bindings that are appended as one frame
    (`Seq`) to the outer bindings, so nesting depth == repetition depth."""
    min_count = 1 if pat.op == "+" else 0
    if pat.op != "?" or count == 0:
        p = pos
        if count > 0 and pat.sep is not None:
            if p >= len(inp) or not _tok_matches(pat.sep, inp[p]):
                p = -1
            else:
                p += 1
        if p >= 0:
            for p1, inner in _match_seq(pat.pats, inp, p, {}, budget):
                merged = dict(b)
                for name, val in inner.items():
                    merged[name] = Seq(merged[name].items + [val]) if isinstance(merged.get(name), Seq) else Seq([val])
                yield from _match_rep(pat, count + 1, p1, merged, inp, budget)
    if count >= min_count:
        if count == 0:
            # zero iterations: every metavariable of the element is still bound (as an empty
            # repetition) so a `$(...)?` in the transcriber expands to nothing (rustc semantics)
            b = dict(b)
            for name in _rep_var_names(pat):
                b.setdefault(name, Seq([]))
        yield pos, b


def _rep_var_names(pat: _RepPat) -> Set[str]:
    names: Set[str] = set()

    def walk(pats: List[object]) -> None:
        for p in pats:
            if isinstance(p, _Meta):
                names.add(p.name)
            elif isinstance(p, _RepPat):
                walk(p.pats)
            elif isinstance(p, _Lit) and isinstance(p.tree, list):
                walk(p.tree)

    walk(pat.pats)
    return names


def _match_seq(pats: List[object], inp: List[object], pos: int, b: Dict[str, object], budget: _MatchBudget):
    """Yield (end_pos, bindings) for every way `pats` can match inp[pos:]."""
    if not pats:
        yield pos, b
        return
    head, rest = pats[0], pats[1:]
    for p1, b1 in _match_one(head, inp, pos, b, budget):
        yield from _match_seq(rest, inp, p1, b1, budget)


def match_macro(macro: MacroDef, items: List[object]) -> Tuple[int, Dict[str, object]]:
    """First arm matching the whole invocation; returns (arm index, bindings)."""
    errors: List[str] = []
    for idx, (pats, _tr) in enumerate(macro.arms):
        try:
            budget = _MatchBudget()
            for end, b in _match_seq(pats, items, 0, {}, budget):
                if end == len(items):
                    return idx, b
        except MacroExpansionError as exc:
            errors.append(str(exc))
    detail = f" ({'; '.join(errors[:3])})" if errors else ""
    raise MacroExpansionError(f"{macro.rel}: macro_rules! {macro.name}: no rule matches invocation {render(items)[:160]!r}{detail}")


def _has_meta(nodes: Sequence[object]) -> bool:
    """True when transcriber nodes contain a metavariable or a repetition."""
    for nd in nodes:
        if isinstance(nd, (_TMeta, _TRep)):
            return True
        if isinstance(nd, Group) and _has_meta(nd.items):
            return True
    return False


def _meta_names(nodes: List[object], depth: int = 0) -> Tuple[Set[str], Set[str]]:
    """(names bound exactly at `depth`, names bound anywhere below it)."""
    direct: Set[str] = set()
    nested: Set[str] = set()
    for nd in nodes:
        if isinstance(nd, _TMeta):
            direct.add(nd.name)
        elif isinstance(nd, _TRep):
            d1, n1 = _meta_names(nd.body, depth + 1)
            nested |= d1 | n1
        elif isinstance(nd, Group):
            d1, n1 = _meta_names(nd.items, depth)
            direct |= d1
            nested |= n1
    return direct, nested


def transcribe(nodes: List[object], b: Dict[str, object]) -> List[object]:
    out: List[object] = []
    for nd in nodes:
        if isinstance(nd, _TMeta):
            val = b.get(nd.name)
            if val is None:
                raise MacroExpansionError(f"unbound metavariable ${nd.name} in transcriber")
            if isinstance(val, Seq):
                raise MacroExpansionError(f"metavariable ${nd.name} used at shallower depth than bound")
            out.extend(val)
        elif isinstance(nd, _TRep):
            direct, _nested = _meta_names(nd.body)
            lengths = set()
            for name in direct:
                val = b.get(name)
                if not isinstance(val, Seq):
                    raise MacroExpansionError(f"metavariable ${name} must be bound at repetition depth")
                lengths.add(len(val.items))
            if not direct:
                raise MacroExpansionError("repetition in transcriber contains no metavariable at its depth")
            if len(lengths) != 1:
                raise MacroExpansionError("metavariables repeat different numbers of times")
            n = lengths.pop()
            for i in range(n):
                child = dict(b)
                for name in direct:
                    child[name] = b[name].items[i]
                if i and nd.sep is not None:
                    out.append(nd.sep)
                out.extend(transcribe(nd.body, child))
        elif isinstance(nd, Group):
            out.append(Group(nd.open, nd.close, transcribe(nd.items, b) if _has_meta(nd.items) else list(nd.items)))
        else:
            out.append(nd)
    return out


INVOCATION_RE = re.compile(r"(?<![A-Za-z0-9_:$])((?:r#)?[A-Za-z_][A-Za-z0-9_]*)\s*!\s*([\(\[\{])")


def _balanced_end(masked: str, open_pos: int) -> int:
    return acct._find_matching_brace(masked, open_pos) if masked[open_pos] == "{" else _balanced_paren_end(masked, open_pos)


def _balanced_paren_end(masked: str, open_pos: int) -> int:
    pairs = {"(": ")", "[": "]"}
    stack = [pairs[masked[open_pos]]]
    j = open_pos + 1
    while j < len(masked) and stack:
        ch = masked[j]
        if ch in "([{":
            stack.append(pairs.get(ch, "}"))
        elif ch in ")]}":
            if stack[-1] != ch:
                break
            stack.pop()
        j += 1
    return j


class MacroExpander:
    """Expands `macro_rules!` invocations found in one file's scope."""

    def __init__(self, defs: List[MacroDef], rel: str, raw: str, max_depth: int = 8):
        self.defs = defs
        self.rel = rel
        self.raw = raw
        self.max_depth = max_depth

    def def_for(self, name: str, pos: int) -> Optional[MacroDef]:
        """Definition textually in scope at `pos` (the latest one defined before it)."""
        best = None
        for d in self.defs:
            if d.name == name and d.pos < pos and (best is None or d.pos > best.pos):
                best = d
        return best

    def any_def(self, name: str) -> Optional[MacroDef]:
        return next((d for d in self.defs if d.name == name), None)

    def relevant_names(self) -> Set[str]:
        """Names of macros (in this file) whose expansion can define a test function,
        directly or through another relevant macro -- computed from the macro bodies
        textually so unparseable rules stay fail-closed relevant."""
        direct = {d.name for d in self.defs if d.body_test_re}
        invoked: Dict[str, Set[str]] = {}
        for d in self.defs:
            invoked.setdefault(d.name, set()).update(
                mm.group(1) for mm in re.finditer(r"([A-Za-z_][A-Za-z0-9_]*)\s*!\s*[\(\[\{]", d.body_text))
        changed = True
        while changed:
            changed = False
            for name, callees in invoked.items():
                if name not in direct and callees & direct:
                    direct.add(name)
                    changed = True
        return direct

    def expand(self, name: str, items: List[object], pos: int, depth: int = 0) -> List[object]:
        if depth > self.max_depth:
            raise MacroExpansionError(f"{self.rel}: macro expansion too deep ({name})")
        macro = self.def_for(name, pos)
        if macro is None and depth > 0:
            macro = self.any_def(name)  # nested invocation: textual order inside a body is not re-checked
        if macro is None:
            if any(d.name == name for d in self.defs):
                raise MacroExpansionError(f"{self.rel}: macro_rules! {name} invoked before its definition")
            raise MacroExpansionError(f"{self.rel}: macro_rules! {name} is not defined in this file")
        if macro.error:
            raise MacroExpansionError(macro.error)
        _arm, bindings = match_macro(macro, items)
        out = transcribe(macro.arms[_arm][1], bindings)
        if _has_meta(out):
            raise MacroExpansionError(f"{self.rel}: macro_rules! {name}: unresolved metavariable / repetition left in expansion")
        return self._expand_nested(out, macro.end, depth + 1)

    def _expand_nested(self, out: List[object], scope_pos: int, depth: int) -> List[object]:
        res: List[object] = []
        i = 0
        while i < len(out):
            it = out[i]
            if (not isinstance(it, (Group, _TMeta, _TRep)) and it[0] == "id" and i + 2 < len(out)
                    and not isinstance(out[i + 1], (Group, _TMeta, _TRep)) and out[i + 1][1] == "!"
                    and isinstance(out[i + 2], Group)
                    and not (i > 0 and not isinstance(out[i - 1], (Group, _TMeta, _TRep)) and out[i - 1][1] == "::")):
                # bare `name!(...)` (never a path-qualified `serde_json::json!`)
                if self.any_def(it[1]) is None:
                    if it[1] in self.relevant_names():
                        raise MacroExpansionError(f"{self.rel}: macro_rules! {it[1]} invoked inside an expansion has no definition in this file")
                    res.append(it)
                    i += 1
                    continue
                res.extend(self.expand(it[1], out[i + 2].items, scope_pos, depth))
                i += 3
                continue
            res.append(it)
            i += 1
        return res


EXPANDED_TEST_RE = re.compile(r"\s*(?:pub(?:\s*\([^)]*\))?\s+)?(?:const\s+|async\s+|unsafe\s+|extern\s+(?:\"[^\"]*\"\s+)?)*fn\s+([A-Za-z_$][A-Za-z0-9_$]*)")
# Inline `mod x { ... }` block anywhere in (masked) text: the identifier is the module name.
INLINE_MOD_ANYWHERE_RE = re.compile(r"(?<![A-Za-z0-9_$:])mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")


def _mod_components_at(mods: Sequence[Tuple[int, int, str]], pos: int) -> List[str]:
    """Module identifiers of the inline `mod x { ... }` blocks (sorted by position)
    enclosing `pos`, outermost first."""
    return [name for start, end, name in sorted(mods, key=lambda m: (m[0], m[1])) if start <= pos < end]


def _inline_mods_in_text(masked: str) -> List[Tuple[int, int, str]]:
    """(start, body_end, name) of every inline `mod x { ... }` block in masked text."""
    mods: List[Tuple[int, int, str]] = []
    for m in INLINE_MOD_ANYWHERE_RE.finditer(masked):
        brace = masked.find("{", m.end() - 1)
        mods.append((m.start(), acct._find_matching_brace(masked, brace), m.group(1)))
    return mods


def tests_in_expansion(raw: str) -> List[Tuple[str, bool, List[str], List[str]]]:
    """(fn path, ignored, ignore lane conditions, cfg predicates) of every test
    function in an expanded macro body. The fn path is the module path relative to the
    invocation site: `fn_name`, or `inner::fn_name` when the expansion opens an inline
    `mod inner { ... }` block around the test (nesting is preserved, outermost first)."""
    masked = acct.mask_rust(raw)
    attrs = [a for a in acct.extract_attrs(masked, raw) if not a[3]]
    mods = _inline_mods_in_text(masked)
    out: List[Tuple[str, bool, List[str], List[str]]] = []
    i = 0
    while i < len(attrs):
        run = [attrs[i]]
        j = i + 1
        while j < len(attrs) and not masked[run[-1][5]:attrs[j][4]].strip():
            run.append(attrs[j])
            j += 1
        i = j
        pos = run[-1][5]
        m = EXPANDED_TEST_RE.match(masked, pos)
        if not m:
            continue
        raw_attrs = [a[2] for a in run]
        conds, is_test = run_test_attr(raw_attrs)
        if not is_test:
            continue
        ignored, ignore_conds = run_ignored(raw_attrs)
        preds = run_cfg_preds(raw_attrs) + conds
        fn_path = "::".join(_mod_components_at(mods, run[0][4]) + [m.group(1)])
        out.append((fn_path, ignored, ignore_conds, preds))
    return out


# ---------------------------------------------------------------------------
# Live discovery: Rust module tree walk + per-test attribute extraction
# ---------------------------------------------------------------------------


class LiveTest:
    """One compiled test function. ``test_path`` is its full Rust module path inside the
    target crate (``fn_name`` at the root, ``mod_a::mod_b::fn_name`` below ``mod``
    declarations); ``name`` is the leaf function name kept for readability."""

    __slots__ = ("target", "file", "test_path", "name", "ignored", "ignore_conds", "gating", "preds", "lanes")

    def __init__(self, target: str, file: str, test_path: str, ignored: bool, ignore_conds: List[str],
                 gating: str, preds: List[str], lanes: Tuple[bool, bool, bool]):
        self.target = target
        self.file = file
        self.test_path = test_path
        self.name = test_path.rsplit("::", 1)[-1]
        self.ignored = ignored  # unconditional, or lane-conditional and true in the widest lane
        self.ignore_conds = ignore_conds  # cfg_attr(<cond>, ignore) lane conditions
        self.gating = gating
        self.preds = preds
        self.lanes = lanes  # (compiled in sqlite lane, redb lane, dual build)

    def __repr__(self) -> str:
        return f"LiveTest({self.target}/{self.file}::{self.test_path})"

    def ignored_in_lane(self, lane: str) -> bool:
        if self.ignored and not self.ignore_conds:
            return True
        features = set(LANES[lane])
        return any(eval_pred(c, features) for c in self.ignore_conds)

    def runnable_in_lane(self, lane: str) -> bool:
        return (not self.ignored_in_lane(lane)) and self.lanes[LANE_ORDER.index(lane)]

    @property
    def runnable_any(self) -> bool:
        return any(self.runnable_in_lane(lane) for lane in LANE_ORDER)

    def compiled_lanes(self) -> Dict[str, bool]:
        return {lane: bool(self.lanes[i]) for i, lane in enumerate(LANE_ORDER)}

    def ignored_lanes(self) -> Dict[str, bool]:
        return {lane: self.ignored_in_lane(lane) for lane in LANE_ORDER}

    def key(self) -> Tuple[str, str, str]:
        return (self.target, self.file, self.test_path)

    def sort_key(self) -> Tuple[str, str, str, str]:
        return (self.target, self.file, self.name, self.test_path)

    def to_row(self) -> dict:
        return {
            "target": self.target,
            "file": self.file,
            "name": self.name,
            "test_path": self.test_path,
            "compiled_lanes": self.compiled_lanes(),
            "ignored_lanes": self.ignored_lanes(),
            "ignored": bool(self.ignored),
            "gating": self.gating,
        }


def row_key(row: dict) -> Tuple[str, str, str]:
    """Identity of a baseline row: (target, file, full module-qualified test_path)."""
    return (str(row["target"]), str(row["file"]), str(row["test_path"]))


class FileScan:
    """Per-file result: tests (target-agnostic specs) and out-of-line children."""

    def __init__(self, rel: str):
        self.rel = rel
        self.specs: List[Tuple[str, bool, List[str], List[str]]] = []  # (fn path relative to the file's module root, ignored, ignore lanes, preds)
        self.children: List[Tuple[str, List[str], Tuple[str, ...]]] = []  # (child rel, inherited preds, child module path relative to the file's module root)
        self.unresolved: List[str] = []
        self.macro_failures: List[Tuple[str, str]] = []  # (macro name, message) -- fail-closed when relevant
        self.foreign_macros: List[Tuple[str, int]] = []  # (name, pos) invocations with no local definition
        self.templates = 0  # test functions defined inside macro_rules! bodies (not compiled per se)
        self.expanded = 0  # concrete tests produced by macro invocations
        self.macro_names: Set[str] = set()


def _is_test_attr_text(raw_attr: str) -> bool:
    name, _inner = _attr_head(raw_attr)
    if _is_test_attr(name):
        return True
    if name == "cfg_attr":
        return any(_is_test_attr(_attr_head("#[" + a.text + "]")[0]) for a in _cfg_attr_applied(raw_attr))
    return False


class Discovery:
    """Expands every Cargo [[test]] target into files and test functions.

    Test functions generated through `macro_rules!` are resolved to their concrete
    names: every invocation of a macro defined in the same file is matched against
    the macro's rules, its metavariables substituted and its repetitions expanded,
    and the resulting `#[test]` items are attributed to the invocation site (plus the
    macro definition's own cfg scope). Any placeholder (`$name`) surviving expansion,
    any unmatched invocation of a test-defining macro and any invocation of a
    test-defining macro that has no definition in scope fail closed."""

    def __init__(self, repo_root: Path):
        self.repo_root = repo_root.resolve()
        self.cargo_text = (self.repo_root / "Cargo.toml").read_text(encoding="utf-8")
        self.targets: List[dict] = acct.parse_cargo_test_targets(self.cargo_text)
        self.root_files: Set[str] = {t["path"].replace(os.sep, "/") for t in self.targets}
        self._text_cache: Dict[str, Tuple[str, str]] = {}
        self._scan_cache: Dict[Tuple[str, bool, Tuple[str, ...]], FileScan] = {}
        self.tests: List[LiveTest] = []
        self.duplicates: List[Tuple[str, str, str]] = []
        self.files_per_target: Dict[str, Set[str]] = collections.defaultdict(set)
        self.inherited_by_file: Dict[str, Set[str]] = collections.defaultdict(set)
        self.unresolved: List[str] = []
        self.macro_errors: List[str] = []
        self.macro_defs: Dict[str, List[MacroDef]] = collections.defaultdict(list)
        self.templates_by_target: Dict[str, int] = collections.Counter()
        self.expanded_by_target: Dict[str, int] = collections.Counter()
        self.macro_sites: Dict[str, int] = collections.Counter()  # target -> invocations expanded
        self._built = False

    # -- source access -------------------------------------------------------

    def exists(self, rel: str) -> bool:
        return (self.repo_root / rel).is_file()

    def text(self, rel: str) -> Tuple[str, str]:
        if rel not in self._text_cache:
            if not self.exists(rel):
                self._text_cache[rel] = ("", "")
            else:
                raw = (self.repo_root / rel).read_text(encoding="utf-8", errors="replace")
                self._text_cache[rel] = (raw, acct.mask_rust(raw))
        return self._text_cache[rel]

    # -- single file scan ------------------------------------------------------

    def scan_file(self, rel: str, is_root: bool, inherited: Tuple[str, ...]) -> FileScan:
        key = (rel, is_root, inherited)
        if key in self._scan_cache:
            return self._scan_cache[key]
        scan = FileScan(rel)
        self._scan_cache[key] = scan
        raw, masked = self.text(rel)
        if not raw:
            scan.unresolved.append(f"{rel}: file missing")
            return scan
        attrs = acct.extract_attrs(masked, raw)
        quote_spans = acct._find_quote_macro_spans(masked)

        def in_quote(pos: int) -> bool:
            return any(s <= pos < e for s, e in quote_spans)

        file_preds: List[str] = []
        for _sl, _el, raw_attr, is_inner, _sp, _ep in attrs:
            if is_inner and re.match(r"#!\s*\[\s*cfg\s*\(", raw_attr):
                file_preds.extend(acct.normalize_expr(p) for p in acct.extract_cfg_attr_predicates(raw_attr))

        # Group outer attributes into runs (contiguous `#[...]` separated only by
        # whitespace / doc comments, which mask_rust blanks) and resolve each run's item.
        outer = [a for a in attrs if not a[3]]
        runs: List[Tuple[List[Tuple[int, int, str, bool, int, int]], int]] = []
        i = 0
        while i < len(outer):
            run = [outer[i]]
            j = i + 1
            while j < len(outer) and not masked[run[-1][5]:outer[j][4]].strip():
                run.append(outer[j])
                j += 1
            pos = run[-1][5]
            while pos < len(masked) and masked[pos].isspace():
                pos += 1
            runs.append((run, pos))
            i = j
        # Module declarations without any attribute are items too (nesting context and
        # out-of-line children); attribute-less fns/other items need no handling.
        run_starts = {pos for _r, pos in runs}
        for m in re.finditer(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z0-9_]+\s*[;{]", masked):
            if m.start() not in run_starts and not in_quote(m.start()):
                runs.append(([], m.start()))
                run_starts.add(m.start())

        inline_mods: List[Tuple[int, int, List[str], str]] = []  # (attr_start, body_end, preds, name)

        def scope_preds(pos: int) -> List[str]:
            preds = list(inherited) + list(file_preds)
            for s, e, mpreds, _n in inline_mods:
                if s <= pos < e:
                    preds.extend(mpreds)
            return preds

        def mod_components(pos: int) -> Tuple[str, ...]:
            """Inline `mod` identifiers enclosing `pos`, outermost first (rustc module path)."""
            return tuple(n for s, e, _p, n in sorted(inline_mods, key=lambda m: (m[0], m[1])) if s <= pos < e)

        # macro_rules! definitions come first so the item pass can skip their bodies.
        macro_spans: List[Tuple[int, int]] = []
        run_preds: Dict[int, List[str]] = {}
        for run, pos in runs:
            raw_attrs = [a[2] for a in run]
            run_preds[pos] = run_cfg_preds(raw_attrs)
        for m in self.MACRO_RE.finditer(masked):
            open_pos = m.end() - 1
            body_end = acct._find_matching_brace(masked, open_pos)
            macro_spans.append((m.start(), body_end))
            # attributes attached to the definition (`#[cfg(...)] macro_rules!`) gate it
            attached = run_preds.get(m.start(), [])  # run item-start == first non-space char of the item
            scope = scope_preds(m.start()) + attached
            md = MacroDef(m.group(1), rel, m.start(), body_end, [acct.normalize_expr(p) for p in scope])
            md.parse(raw)
            self.macro_defs[rel].append(md)
            scan.macro_names.add(m.group(1))
            body_masked = masked[m.end():body_end]
            for a in attrs:
                if a[3] or in_quote(a[4]):
                    continue
                if m.start() <= a[4] < body_end and _is_test_attr_text(a[2]):
                    scan.templates += 1

        def in_macro(pos: int) -> bool:
            return any(s <= pos < e for s, e in macro_spans)

        # Item pass in source order so an inline `mod x { ... }` block is known before the
        # items nested inside it are resolved (module stack for the test path).
        runs.sort(key=lambda rp: rp[1])
        expander = MacroExpander(self.macro_defs[rel], rel, raw)
        for run, pos in runs:
            attr_start = run[0][4] if run else pos
            if in_quote(attr_start):
                continue
            raw_attrs = [a[2] for a in run]
            cfg_preds = run_cfg_preds(raw_attrs)
            kind, span_end = acct._item_span_end(masked, pos)
            if kind == "mod-inline" or acct.MOD_INLINE_RE.match(masked, pos):
                m = acct.MOD_DECL_RE.match(masked[pos:pos + 200])
                inline_mods.append((attr_start, span_end, cfg_preds, m.group(1) if m else "?"))
                continue
            if acct.MOD_OUT_RE.match(masked, pos):
                m = acct.MOD_DECL_RE.match(masked[pos:pos + 200])
                mod_name = m.group(1) if m else "?"
                # rustc derives the child's module path from the `mod` IDENTIFIER, never from
                # the `#[path = ...]` file name; inline `mod` blocks enclosing the declaration
                # nest it (`outer::child`).
                path_attr = None
                for raw_attr in reversed(raw_attrs):
                    pm = PATH_ATTR_RE.search(raw_attr)
                    if pm:
                        path_attr = pm.group(1)
                        break
                child = self._resolve_child(rel, is_root, inline_mods, attr_start, mod_name, path_attr)
                if child is None or not self.exists(child):
                    scan.unresolved.append(f"{rel}: `mod {mod_name};` -> {child} not found")
                else:
                    scan.children.append((child, scope_preds(attr_start) + list(cfg_preds), mod_components(attr_start) + (mod_name,)))
                continue
            if kind != "fn":
                continue
            if in_macro(attr_start):
                continue  # template inside a macro body; realised through invocations below
            name = fn_name_at(masked, pos)
            if name is None:
                continue
            conds, is_test = run_test_attr(raw_attrs)
            if not is_test:
                continue
            preds = scope_preds(attr_start) + list(cfg_preds) + conds
            ignored, ignore_conds = run_ignored(raw_attrs)
            if name.startswith("$"):
                scan.macro_failures.append(("?", f"{rel}: unresolved macro placeholder {name!r} outside macro_rules!"))
                continue
            fn_path = "::".join(mod_components(attr_start) + (name,))
            scan.specs.append((fn_path, ignored, ignore_conds, [acct.normalize_expr(p) for p in preds]))

        # Expand macro invocations of macros defined in this file.
        for m in INVOCATION_RE.finditer(masked):
            name = m.group(1)
            if in_macro(m.start()) or in_quote(m.start()):
                continue
            if expander.def_for(name, m.start()) is None:
                scan.foreign_macros.append((name, m.start()))
                continue
            open_pos = m.start(2)
            end = _balanced_end(masked, open_pos)
            try:
                items = parse_trees(tokenize_rust(raw[open_pos + 1:end - 1]))
                out = expander.expand(name, items, m.start())
            except MacroExpansionError as exc:
                scan.macro_failures.append((name, str(exc)))
                continue
            site_preds = scope_preds(m.start()) + run_preds.get(m.start(), [])  # `#[cfg] m!(...)` attributes
            site_mods = mod_components(m.start())
            for fname, ignored, ignore_conds, tpreds in tests_in_expansion(render(out)):
                if "$" in fname:
                    scan.macro_failures.append((name, f"{rel}: unresolved macro placeholder in generated test {fname!r}"))
                    continue
                md = expander.def_for(name, m.start())
                preds = site_preds + list(md.preds) + tpreds if md else site_preds + tpreds
                # inline `mod` blocks opened by the expansion nest under the invocation site's
                # own inline-module stack
                fn_path = "::".join(site_mods + tuple(fname.split("::")))
                scan.specs.append((fn_path, ignored, ignore_conds, [acct.normalize_expr(p) for p in preds]))
                scan.expanded += 1
        return scan

    MACRO_RE = re.compile(r"\bmacro_rules\s*!\s*([A-Za-z_][A-Za-z0-9_]*)\s*\{")

    def _resolve_child(self, rel: str, is_root: bool, inline_mods, decl_pos: int, mod_name: str,
                       path_attr: Optional[str]) -> Optional[str]:
        """Mirror of build_target_module_graph's `mod x;` resolution."""
        parent_dir = os.path.dirname(rel)
        if is_root or rel.endswith("/mod.rs"):
            default_cb = parent_dir
        else:
            default_cb = acct._norm_rel(parent_dir, Path(rel).stem)
        pb = parent_dir
        cb = default_cb
        for _s, e, _p, name in sorted(inline_mods, key=lambda x: x[0]):
            if _s <= decl_pos < e:
                pb = acct._norm_rel(pb, name)
                cb = acct._norm_rel(cb, name)
        if path_attr is not None:
            return acct._norm_rel(pb, path_attr)
        for cand in (acct._norm_rel(cb, mod_name + ".rs"), acct._norm_rel(cb, mod_name + "/mod.rs"),
                     acct._norm_rel(pb, mod_name + ".rs"), acct._norm_rel(pb, mod_name + "/mod.rs")):
            if self.exists(cand):
                return cand
        return acct._norm_rel(cb, mod_name + ".rs")

    # -- macro relevance -------------------------------------------------------

    def _test_relevant_macros(self) -> Set[str]:
        """Names of macros whose expansion can define a test function (directly or by
        invoking another relevant macro)."""
        defs = [d for ds in self.macro_defs.values() for d in ds]
        direct: Dict[int, bool] = {}
        invoked: Dict[int, Set[str]] = {}
        for d in defs:
            direct[id(d)] = bool(d.body_test_re) or any(
                re.search(r"#\s*\[\s*(?:[A-Za-z0-9_]+::)*test\b", render(tr)) for _p, tr in d.arms)
            invoked[id(d)] = set()
            for mm in re.finditer(r"([A-Za-z_][A-Za-z0-9_]*)\s*!\s*[\(\[\{]", d.body_text):
                invoked[id(d)].add(mm.group(1))
        relevant: Set[str] = {d.name for d in defs if direct[id(d)]}
        changed = True
        while changed:
            changed = False
            for d in defs:
                if d.name not in relevant and invoked[id(d)] & relevant:
                    relevant.add(d.name)
                    changed = True
        return relevant

    # -- full walk ------------------------------------------------------------

    def build(self) -> "Discovery":
        if self._built:
            return self
        for t in self.targets:
            tname = t["name"]
            root_rel = t["path"].replace(os.sep, "/")
            if not self.exists(root_rel):
                self.unresolved.append(f"target {tname}: root file {root_rel} missing")
                continue
            self.files_per_target[tname].add(root_rel)
            seen: Set[str] = set()
            # (file, is_root, inherited cfg predicates, module path of the file inside the target crate)
            stack: List[Tuple[str, bool, Tuple[str, ...], Tuple[str, ...]]] = [(root_rel, True, (), ())]
            while stack:
                rel, is_root, inherited, mod_prefix = stack.pop()
                if rel in seen:
                    continue
                seen.add(rel)
                scan = self.scan_file(rel, is_root, inherited)
                self.unresolved.extend(scan.unresolved)
                self.files_per_target[tname].add(rel)
                self.inherited_by_file[rel].update(inherited)
                self.templates_by_target[tname] += scan.templates
                self.expanded_by_target[tname] += scan.expanded
                for fn_path, ignored, ignore_conds, preds in scan.specs:
                    # rustc module path of the test: the file's own module prefix inside the
                    # target crate, then the inline `mod` blocks / fn name relative to it
                    test_path = "::".join(mod_prefix + tuple(fn_path.split("::")))
                    self.tests.append(LiveTest(tname, rel, test_path, ignored, ignore_conds, "", preds, (False, False, False)))
                for child, preds, child_mods in scan.children:
                    if child not in seen:
                        stack.append((child, False, tuple(sorted(set(inherited) | set(preds))), mod_prefix + child_mods))
        relevant = self._test_relevant_macros()
        known = {d.name for ds in self.macro_defs.values() for d in ds}
        for scan in self._scan_cache.values():
            for name, msg in scan.macro_failures:
                if name not in known or name in relevant or name == "?":
                    self.macro_errors.append(f"macro expansion failed: {msg}")
            for name, pos in scan.foreign_macros:
                if name in relevant:
                    self.macro_errors.append(
                        f"{scan.rel}: macro_rules! {name} (defines tests) invoked at offset {pos} has no definition in this file")
        for lt in self.tests:
            if "$" in lt.name:
                self.macro_errors.append(f"unresolved macro placeholder in discovered test {lt.target}/{lt.file}::{lt.name}")
            lt.lanes = enabled_lanes(lt.preds)
            lt.gating = gating_scope(lt.lanes)
        seen_keys: Set[Tuple[str, str, str]] = set()
        for lt in self.tests:
            if lt.key() in seen_keys:
                self.duplicates.append(lt.key())
            seen_keys.add(lt.key())
        self._built = True
        return self

    def test_paths_by_target(self) -> Dict[str, Set[str]]:
        """Per-target set of full module-qualified test paths (live identity)."""
        out: Dict[str, Set[str]] = collections.defaultdict(set)
        for lt in self.tests:
            out[lt.target].add(lt.test_path)
        return out

    # -- derived models ---------------------------------------------------------

    def target_rows(self) -> Dict[str, dict]:
        rows: Dict[str, dict] = {}
        for t in self.targets:
            tname = t["name"]
            root_rel = t["path"].replace(os.sep, "/")
            crate_gates = [
                g for g in acct.scan_crate_level_gates(self.text(root_rel)[0]) if acct.is_backend_predicate(g)
            ]
            mine = [lt for lt in self.tests if lt.target == tname]
            rows[tname] = {
                "file": root_rel,
                "required_features": sorted(t.get("required-features", [])),
                "crate_level_backend_gate": " ; ".join(crate_gates),
                "tests_total": len(mine),
                "runnable_sqlite": sum(1 for lt in mine if lt.runnable_in_lane("sqlite")),
                "runnable_redb": sum(1 for lt in mine if lt.runnable_in_lane("redb")),
                "runnable_dual": sum(1 for lt in mine if lt.runnable_in_lane("dual")),
                "runnable_any": sum(1 for lt in mine if lt.runnable_any),
            }
        return rows

    def enabled_counts(self, tname: str, lane: str) -> int:
        idx = LANE_ORDER.index(lane)
        return sum(1 for lt in self.tests if lt.target == tname and lt.lanes[idx])

    def gating_counts(self) -> Dict[str, int]:
        c = collections.Counter(lt.gating for lt in self.tests)
        return {g: c.get(g, 0) for g in GATING_VALUES}

    def baseline_document(self, waivers: Optional[Sequence[dict]] = None) -> dict:
        tests = sorted((lt.to_row() for lt in self.tests), key=lambda r: (r["target"], r["file"], r["name"], r["test_path"]))
        targets = self.target_rows()
        return {
            "schema": SCHEMA,
            "lanes": {lane: list(LANES[lane]) for lane in LANE_ORDER},
            "waivers": list(waivers or []),
            "counts": {
                "targets": len(targets),
                "tests": len(tests),
                "ignored": sum(1 for r in tests if r["ignored"]),
                "gating": self.gating_counts(),
                "runnable": {lane: sum(r[f"runnable_{lane}"] for r in targets.values()) for lane in LANE_ORDER},
            },
            "targets": {name: {k: targets[name][k] for k in TARGET_KEY_ORDER} for name in sorted(targets)},
            "tests": [{k: r[k] for k in TEST_KEY_ORDER} for r in tests],
        }


# ---------------------------------------------------------------------------
# Baseline I/O & verification
# ---------------------------------------------------------------------------


def _reject_duplicate_keys(pairs) -> dict:
    obj: Dict[str, object] = {}
    for k, v in pairs:
        if k in obj:
            raise ValueError(f"duplicate JSON key '{k}'")
        obj[k] = v
    return obj


def _check_lane_vector(row: dict, key: str, i: int, errors: List[str]) -> Optional[Dict[str, bool]]:
    """Validate a {sqlite, redb, dual} boolean vector; return it or None (after recording
    the error)."""
    vec = row.get(key)
    if not isinstance(vec, dict) or set(vec) != set(LANE_ORDER) or not all(isinstance(vec[l], bool) for l in LANE_ORDER):
        errors.append(f"baseline tests[{i}] '{key}' must be an object mapping {list(LANE_ORDER)} to booleans: {vec!r}")
        return None
    return {lane: bool(vec[lane]) for lane in LANE_ORDER}


def check_baseline_doc(doc: dict, path: Path) -> List[str]:
    """Schema and consistency errors of an in-memory baseline document (the same checks
    run on a freshly built candidate before ``--write-baseline`` touches the file)."""
    errors: List[str] = []
    if not isinstance(doc, dict):
        return [f"baseline root must be a JSON object: {path}"]
    if doc.get("schema") != SCHEMA:
        errors.append(f"baseline schema mismatch: expected '{SCHEMA}', got {doc.get('schema')!r}")
    expected_lanes = {lane: list(LANES[lane]) for lane in LANE_ORDER}
    if doc.get("lanes") != expected_lanes:
        errors.append(f"baseline lanes mismatch: expected {expected_lanes}, got {doc.get('lanes')!r}")
    tests = doc.get("tests")
    if not isinstance(tests, list):
        errors.append("baseline 'tests' must be a list")
        tests = []
    seen: Set[Tuple[str, str, str]] = set()
    ordered: List[Tuple[str, str, str, str]] = []
    for i, row in enumerate(tests):
        if not isinstance(row, dict):
            errors.append(f"baseline tests[{i}] is not an object")
            continue
        missing = [k for k in TEST_KEY_ORDER if k not in row]
        if missing:
            errors.append(f"baseline tests[{i}] missing key(s) {missing}: {row!r}")
            continue
        where = f"{row['target']}/{row['file']}::{row.get('test_path')!r}"
        if row["gating"] not in GATING_VALUES:
            errors.append(f"baseline tests[{i}] unknown gating {row['gating']!r} for {where}")
        if "$" in str(row["name"]) or "$" in str(row["test_path"]):
            errors.append(f"baseline tests[{i}] carries an unresolved macro template placeholder {row['name']!r} "
                          "(regenerate the baseline: macro-generated tests must be recorded under concrete names)")
        if not isinstance(row["ignored"], bool):
            errors.append(f"baseline tests[{i}] 'ignored' must be boolean: {row!r}")
        test_path = row["test_path"]
        if (not isinstance(test_path, str) or not test_path or test_path.startswith("::") or ":::" in test_path
                or any(not part or part != part.strip() for part in test_path.split("::"))):
            errors.append(f"baseline tests[{i}] 'test_path' must be a non-empty `mod::fn` module path: {test_path!r}")
        elif not isinstance(row["name"], str) or test_path.rsplit("::", 1)[-1] != row["name"]:
            errors.append(f"baseline tests[{i}] 'test_path' {test_path!r} does not end in its leaf 'name' {row['name']!r}")
        compiled = _check_lane_vector(row, "compiled_lanes", i, errors)
        ignored = _check_lane_vector(row, "ignored_lanes", i, errors)
        if compiled is not None and row["gating"] in GATING_VALUES:
            expected_gating = gating_scope(tuple(compiled[lane] for lane in LANE_ORDER))
            if row["gating"] != expected_gating:
                errors.append(f"baseline tests[{i}] gating {row['gating']!r} is inconsistent with compiled_lanes "
                              f"{compiled} (expected {expected_gating!r})")
        if ignored is not None and isinstance(row["ignored"], bool) and row["ignored"] != ignored["dual"]:
            errors.append(f"baseline tests[{i}] 'ignored' {row['ignored']!r} is inconsistent with ignored_lanes "
                          f"{ignored} (the flag is the widest-lane (dual) view)")
        if isinstance(row["target"], str) and isinstance(row["file"], str) and isinstance(test_path, str):
            key = (row["target"], row["file"], test_path)
            if key in seen:
                errors.append(f"duplicate baseline test row {key[0]}/{key[1]}::{key[2]}")
            seen.add(key)
            ordered.append((row["target"], row["file"], str(row["name"]), test_path))
    if ordered != sorted(ordered):
        errors.append("baseline 'tests' rows are not in canonical (target, file, name, test_path) sort order")
    targets = doc.get("targets")
    if not isinstance(targets, dict) or not all(isinstance(v, dict) for v in targets.values()):
        errors.append("baseline 'targets' must map target name -> object")
    else:
        for tname, row in targets.items():
            for lane in LANE_ORDER:
                v = row.get(f"runnable_{lane}")
                if not isinstance(v, int) or isinstance(v, bool) or v < 0:
                    errors.append(f"baseline targets[{tname!r}] runnable_{lane} must be a non-negative integer: {v!r}")
    waivers = doc.get("waivers")
    if not isinstance(waivers, list):
        errors.append("baseline 'waivers' must be a list")
    else:
        for i, w in enumerate(waivers):
            if not isinstance(w, dict) or not str(w.get("reason", "")).strip():
                errors.append(f"baseline waivers[{i}] must be an object with a non-empty 'reason': {w!r}")
            elif "target" not in w or ("test_path" in w and "file" not in w) or ("name" in w and "file" not in w):
                errors.append(f"baseline waivers[{i}] must name 'target' (plus 'file' and 'test_path' or 'name' for a single test): {w!r}")
    return errors


def read_baseline(path: Path) -> Tuple[Optional[dict], List[str]]:
    if not path.is_file():
        return None, [f"baseline missing: {path} (generate it with --write-baseline after review)"]
    try:
        doc = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_reject_duplicate_keys)
    except ValueError as exc:
        return None, [f"baseline malformed JSON: {path}: {exc}"]
    return doc, check_baseline_doc(doc, path)


def write_baseline(doc: dict, path: Path) -> None:
    """Write the baseline atomically: a sibling temporary file is written, flushed and
    fsynced, then renamed over `path` with `os.replace` so a reader never observes a
    partial file and a crash leaves the previous baseline intact."""
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(doc, indent=2, sort_keys=False, ensure_ascii=False) + "\n"
    fd, tmp_name = tempfile.mkstemp(prefix=path.name + ".", suffix=".tmp", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(payload)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise
    try:
        dir_fd = os.open(str(path.parent), os.O_RDONLY)
    except OSError:
        return
    try:
        os.fsync(dir_fd)
    except OSError:
        pass
    finally:
        os.close(dir_fd)


def waiver_covers(w: dict, target: str, file: Optional[str], file_and_test: Optional[Tuple[str, str]]) -> bool:
    """A waiver names a whole target, or a single test by ('file', 'test_path') (a
    legacy single-test waiver may give the leaf 'name' instead of 'test_path')."""
    if w.get("target") != target:
        return False
    if file_and_test is None:
        return "name" not in w and "test_path" not in w  # target-wide waiver (temporarily empty shard)
    if w.get("file") not in (None, file_and_test[0]):
        return False
    if "test_path" in w:
        return w.get("test_path") == file_and_test[1]
    if "name" in w:
        return w.get("name") == file_and_test[1].rsplit("::", 1)[-1]
    return True


def verify(live: Discovery, baseline: dict) -> dict:
    """Compare live discovery with the frozen baseline. Every baseline row is matched by
    its full identity (target, file, test_path); a vanished test, a changed per-lane
    compilation vector, a changed per-lane ignore vector (or the derived flags) and a
    baseline-active target collapsing to zero runnable tests -- overall or in one lane
    that used to have some -- all fail closed unless waived."""
    errors: List[str] = []
    waivers = [w for w in baseline.get("waivers", []) if isinstance(w, dict)]
    live_by_key = {lt.key(): lt for lt in live.tests}
    missing: List[Tuple[str, str, str]] = []
    waived: List[str] = []
    drift: List[str] = []
    baseline_keys: Set[Tuple[str, str, str]] = set()
    for row in baseline.get("tests", []):
        if not isinstance(row, dict) or not all(k in row for k in ("target", "file", "test_path")):
            continue  # malformed row: already reported by check_baseline_doc
        key = row_key(row)
        baseline_keys.add(key)
        lt = live_by_key.get(key)
        covered = waiver_covers_by(waivers, key)
        label = f"{key[0]}/{key[1]}::{key[2]}"
        if lt is None:
            if covered:
                waived.append(label)
            else:
                missing.append(key)
            continue
        if isinstance(row.get("compiled_lanes"), dict) and isinstance(row.get("ignored_lanes"), dict):
            live_compiled = lt.compiled_lanes()
            live_ignored = lt.ignored_lanes()
            base_compiled = {l: bool(row["compiled_lanes"].get(l)) for l in LANE_ORDER}
            base_ignored = {l: bool(row["ignored_lanes"].get(l)) for l in LANE_ORDER}
            if (base_compiled != live_compiled or base_ignored != live_ignored
                    or bool(row.get("ignored")) != lt.ignored or row.get("gating") != lt.gating):
                changed = [
                    f"baseline ignored={row.get('ignored')} gating={row.get('gating')} compiled_lanes={base_compiled} ignored_lanes={base_ignored}",
                    f"live ignored={lt.ignored} gating={lt.gating} compiled_lanes={live_compiled} ignored_lanes={live_ignored}",
                ]
            else:
                changed = []
        else:
            changed = [] if (bool(row.get("ignored")) == lt.ignored and row.get("gating") == lt.gating) else [
                f"baseline ignored={row.get('ignored')} gating={row.get('gating')} but live ignored={lt.ignored} gating={lt.gating}"]
        if changed:
            msg = f"scope drift: {label}: {' but '.join(str(c) for c in changed)}"
            (waived if covered else drift).append(msg)
    unbaselined = [lt.key() for lt in live.tests if lt.key() not in baseline_keys]

    live_targets = live.target_rows()
    zero_targets: List[str] = []
    waived_zero: List[str] = []
    lane_zero: Dict[str, List[str]] = {lane: [] for lane in LANE_ORDER}
    waived_lane_zero: Dict[str, List[str]] = {lane: [] for lane in LANE_ORDER}
    for tname, row in baseline.get("targets", {}).items():
        if not isinstance(row, dict) or int(row.get("runnable_any") or 0) <= 0:
            continue
        covered = any(waiver_covers(w, tname, None, None) for w in waivers)
        live_row = live_targets.get(tname)
        if live_row is None or live_row["runnable_any"] == 0:
            msg = (f"{tname}: baseline-active target (runnable_any={row.get('runnable_any')}) discovers "
                   f"{0 if live_row else 'no'} runnable tests live (tests_total={live_row['tests_total'] if live_row else 'n/a'})")
            (waived_zero if covered else zero_targets).append(msg)
        for lane in LANE_ORDER:
            base_n = row.get(f"runnable_{lane}")
            if not isinstance(base_n, int) or isinstance(base_n, bool) or base_n <= 0:
                continue
            live_n = live_row[f"runnable_{lane}"] if live_row else 0
            if live_n == 0:
                (waived_lane_zero if covered else lane_zero)[lane].append(tname)

    for key in missing:
        errors.append(f"deleted/missing baseline test {key[0]}/{key[1]}::{key[2]} (frozen baseline row absent from live discovery)")
    errors.extend(drift)
    errors.extend(zero_targets)
    for lane in LANE_ORDER:
        for tname in lane_zero[lane]:
            n = baseline["targets"][tname].get(f"runnable_{lane}")
            errors.append(f"{tname}: baseline lane '{lane}' had {n} runnable test(s) but live discovery finds 0 "
                           f"(per-lane availability dropped without a waiver)")
    for d in live.duplicates:
        errors.append(f"duplicate test name discovered {d[0]}/{d[1]}::{d[2]}")
    report = {
        "tests_baseline": len(baseline_keys),
        "tests_live": len(live.tests),
        "tests_missing": len(missing),
        "tests_waived": len(waived),
        "tests_drift": len(drift),
        "targets_zero_runnable": zero_targets,
        "targets_lane_zero_runnable": lane_zero,
        "waivers": len(waivers),
        "unbaselined_new_tests": len(unbaselined),
        "unbaselined_examples": [f"{k[0]}/{k[1]}::{k[2]}" for k in unbaselined[:10]],
    }
    return {"ok": not errors, "errors": errors, "report": report}


def waiver_covers_by(waivers: Sequence[dict], key: Tuple[str, str, str]) -> bool:
    return any(waiver_covers(w, key[0], key[1], (key[1], key[2])) for w in waivers)


def strict_findings(live: Discovery, result: dict) -> List[str]:
    extra: List[str] = []
    rep = result["report"]
    if rep["waivers"]:
        extra.append(f"strict: {rep['waivers']} waiver(s) present in baseline; resolve before merge")
    if rep["unbaselined_new_tests"]:
        extra.append(f"strict: {rep['unbaselined_new_tests']} discovered test(s) are not in the frozen baseline "
                     "(stale baseline; review and regenerate with --write-baseline)")
    if live.unresolved:
        extra.extend(f"strict: unresolved module declaration: {u}" for u in live.unresolved)
    return extra


# ---------------------------------------------------------------------------
# Adapter contract check (self-consistency with check_backend_test_accountability.py)
# ---------------------------------------------------------------------------


def adapter_check(live: Discovery) -> List[str]:
    """Contract errors between this script and check_backend_test_accountability.py."""
    return adapter_check_detail(live)[0]


def adapter_check_detail(live: Discovery) -> Tuple[List[str], Dict[str, int]]:
    """(errors, stats) of the adapter contract. ``predicates_checked`` counts the tests
    with non-empty gate predicates whose per-lane compilation was compared against the
    accountability evaluator: every gate is a pure storage predicate (AST-verified by
    ``_pure_storage_pred``) or storage-free and enabled under both evaluators
    (``cfg(test)``, ``unix``, ...). ``tests_with_pure_storage_gates`` counts the tests
    carrying at least one pure storage gate (the strict storage-only subset)."""
    errors: List[str] = []
    stats: Dict[str, int] = {"predicates_checked": 0, "tests_with_pure_storage_gates": 0}
    root = live.repo_root
    checker = HERE / "check_backend_test_accountability.py"
    if not checker.is_file():
        errors.append(f"check_backend_test_accountability.py not found next to this script ({checker})")
        return errors, stats
    acct_default_root = checker.resolve().parents[1]
    if acct_default_root != HERE.parent:
        errors.append(f"repo-root default mismatch: checker resolves {acct_default_root}, coverage resolves {HERE.parent}")

    # Vocabulary / lane contract
    if "redb-only" not in acct.VALID_CATEGORIES:
        errors.append("check_backend_test_accountability.VALID_CATEGORIES lacks 'redb-only'")
    if "runs-only-in-redb-partition" not in acct.VALID_DISPOSITIONS:
        errors.append("check_backend_test_accountability.VALID_DISPOSITIONS lacks 'runs-only-in-redb-partition'")
    if tuple(LANES["redb"]) != tuple(acct.DEFAULT_REDB_FEATURES) or tuple(LANES["sqlite"]) != tuple(acct.DEFAULT_SQLITE_FEATURES):
        errors.append("lane feature sets diverge from check_backend_test_accountability DEFAULT_*_FEATURES")
    if tuple(STORAGE_FEATURES) != tuple(acct.BACKEND_FEATURE_NAMES):
        errors.append("STORAGE_FEATURES diverge from check_backend_test_accountability.BACKEND_FEATURE_NAMES")
    if len(live.tests) == 0:
        errors.append("no tests discovered: the per-test contract cannot be verified")

    # Same Cargo target set and same module expansion / inherited gates
    acct_targets = acct.parse_cargo_test_targets((root / "Cargo.toml").read_text(encoding="utf-8"))
    if [t["name"] for t in acct_targets] != [t["name"] for t in live.targets]:
        errors.append("Cargo [[test]] target lists differ between scripts")
    acct_map, acct_inherited = acct.build_target_module_graph(root, acct_targets)
    for rel, tnames in acct_map.items():
        for tname in tnames:
            if rel not in live.files_per_target.get(tname, set()):
                errors.append(f"module expansion mismatch: accountability compiles {rel} into {tname}, coverage does not")
    for tname, files in live.files_per_target.items():
        for rel in files:
            if tname not in acct_map.get(rel, set()):
                errors.append(f"module expansion mismatch: coverage compiles {rel} into {tname}, accountability does not")
    for rel, preds in acct_inherited.items():
        if set(preds) != set(live.inherited_by_file.get(rel, set())):
            errors.append(f"inherited gate mismatch for {rel}: accountability {sorted(preds)} vs coverage {sorted(live.inherited_by_file.get(rel, set()))}")

    # Same per-target test counts and per-lane compiled estimates (ignore-agnostic)
    redb_set = set(acct.DEFAULT_REDB_FEATURES)
    sqlite_set = set(acct.DEFAULT_SQLITE_FEATURES)
    acct_infos = {}
    for rel in sorted(set(acct_map)):
        if (root / rel).is_file():
            acct_infos[rel] = acct.scan_test_file(root, rel, redb_set, acct_inherited.get(rel))
    acct_summary = acct.build_silent_skip_summary(root, acct_targets, acct_infos, acct_map)
    acct_by_target = {row["target"]: row for row in acct_summary["per_target"]}
    lane_sets = {"sqlite": sqlite_set, "redb": redb_set}
    mismatches = 0
    for lt in live.tests:
        # Platform / other-feature gates are pruned by this script but treated
        # pessimistically by the accountability checker; the shared per-test contract
        # covers only tests whose gates are pure storage predicates, plus tests whose
        # remaining gates are storage-free and enabled under BOTH evaluators in every
        # lane (`cfg(test)`, `unix`, ...: never `windows` / `target_os` / their negations,
        # where the accountability checker is pessimistic on purpose).
        if not lt.preds:
            continue
        if any(_pure_storage_pred(p) for p in lt.preds):
            stats["tests_with_pure_storage_gates"] += 1
        if not all(_shared_gate_pred(p, lane_sets) for p in lt.preds):
            continue
        stats["predicates_checked"] += 1
        for lane_idx, lane in ((0, "sqlite"), (1, "redb")):
            acct_enabled = all(acct.cfg_attr_enabled(p, lane_sets[lane]) for p in lt.preds)
            if acct_enabled != lt.lanes[lane_idx] and mismatches < 20:
                mismatches += 1
                errors.append(f"storage lane mismatch for {lt.target}/{lt.file}::{lt.test_path}: "
                              f"accountability {'enabled' if acct_enabled else 'disabled'} in {lane} lane, "
                              f"coverage {lt.lanes}")
    for tname, row in acct_by_target.items():
        # The accountability scanner counts every `#[test]` attribute position, including the
        # `fn $name()` templates inside macro_rules! bodies; the coverage checker drops those
        # templates and adds the concrete tests produced by macro expansion instead.
        live_total = sum(1 for lt in live.tests if lt.target == tname)
        acct_equivalent = live_total - live.expanded_by_target.get(tname, 0) + live.templates_by_target.get(tname, 0)
        if row["test_fns_estimated_total"] != acct_equivalent:
            errors.append(f"test count mismatch for {tname}: accountability {row['test_fns_estimated_total']} vs coverage "
                          f"{live_total} (- {live.expanded_by_target.get(tname, 0)} macro-expanded + "
                          f"{live.templates_by_target.get(tname, 0)} macro templates = {acct_equivalent})")
    for lane, key in (("sqlite", "targets_compiling_to_zero_tests_sqlite_estimate"),
                      ("redb", "targets_compiling_to_zero_tests_redb_estimate")):
        acct_zero = set(acct_summary[key])
        live_zero = {t["name"] for t in acct_targets if not t.get("required-features") and live.enabled_counts(t["name"], lane) == 0}
        if acct_zero != live_zero:
            errors.append(f"{lane} lane zero-runnable target sets differ: accountability {sorted(acct_zero)} vs coverage {sorted(live_zero)}")

    # Crate-level Redb-only classification agreement
    expected_rows, _stats, _infos = acct.build_expected_ledger_rows(root)
    acct_redb_only = {r["target"] for r in expected_rows if r["gate_scope"] == "target" and r["category"] == "redb-only"}
    live_rows = live.target_rows()
    live_redb_only = {t for t, r in live_rows.items() if r["crate_level_backend_gate"] and r["runnable_sqlite"] == 0 and r["runnable_redb"] > 0}
    if acct_redb_only != live_redb_only:
        errors.append(f"crate-level redb-only target sets differ: accountability {sorted(acct_redb_only)} vs coverage {sorted(live_redb_only)}")
    return errors, stats


def adapter_summary(live: Discovery) -> dict:
    rows = live.target_rows()
    return {
        "cargo_test_targets": len(live.targets),
        "tests_discovered": len(live.tests),
        "tests_from_macro_expansion": sum(live.expanded_by_target.values()),
        "macro_template_tests": sum(live.templates_by_target.values()),
        "unresolved_macro_names": sum(1 for lt in live.tests if "$" in lt.name),
        "macro_errors": live.macro_errors,
        "gating_counts": live.gating_counts(),
        "crate_level_backend_gates": {t: r["crate_level_backend_gate"] for t, r in sorted(rows.items()) if r["crate_level_backend_gate"]},
        "targets_zero_runnable_sqlite": sorted(t for t, r in rows.items() if not r["required_features"] and r["runnable_sqlite"] == 0),
        "targets_zero_runnable_redb": sorted(t for t, r in rows.items() if not r["required_features"] and r["runnable_redb"] == 0),
    }


# ---------------------------------------------------------------------------
# Compiled nextest manifest reconciliation (P1-12: executable names per lane)
# ---------------------------------------------------------------------------

MANIFEST_IGNORED_LINE_RE = re.compile(
    r"^\d+\s+(?:tests?|benchmarks?)(?:\s*,\s*\d+\s+(?:tests?|benchmarks?))*$"
    r"|^(?:Running|Finished|Compiling|Doc-tests|Building|Blocking)\b")
LIBTEST_LIST_RE = re.compile(r"^(.+?):\s+(test|benchmark)$")
NEXTEST_TERSE_RE = re.compile(r"^([A-Za-z0-9_.\-]+):\s+(.+)$")
NEXTEST_ONELINE_QUALIFIED_RE = re.compile(
    r"^([A-Za-z0-9_.\-]+)::([A-Za-z0-9_.\-/]+)\s+((?:r#)?[A-Za-z_][A-Za-z0-9_]*(?:::(?:r#)?[A-Za-z_][A-Za-z0-9_]*)*)$"
)
NEXTEST_ONELINE_LIB_RE = re.compile(
    r"^([A-Za-z0-9_.\-]+)\s+((?:r#)?[A-Za-z_][A-Za-z0-9_]*::(?:r#)?[A-Za-z_][A-Za-z0-9_]*(?:::(?:r#)?[A-Za-z_][A-Za-z0-9_]*)*)$"
)


def parse_test_list(text: str) -> Tuple[List[Tuple[str, str]], List[str]]:
    """Parse `cargo nextest list --message-format oneline` (`<pkg>::<binary> <path>`,
    `<pkg> <path>`), legacy `terse` (`<binary>: <path>`), or `cargo test -- --list`
    (`<path>: test`, binary unknown) output into `(binary or "", test path)` entries
    plus format errors (duplicate / unparseable / placeholder lines)."""
    entries: List[Tuple[str, str]] = []
    errors: List[str] = []
    seen: Set[Tuple[str, str]] = set()
    for lineno, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not stripped or MANIFEST_IGNORED_LINE_RE.match(stripped):
            continue
        if "$" in stripped:
            errors.append(f"manifest line {lineno} carries a macro template placeholder: {stripped!r}")
            continue
        m_lib = LIBTEST_LIST_RE.match(stripped)
        if m_lib:
            entry = ("", m_lib.group(1).strip())
        else:
            m_nx = NEXTEST_TERSE_RE.match(stripped)
            if m_nx:
                entry = (m_nx.group(1), m_nx.group(2).strip())
            else:
                m_q = NEXTEST_ONELINE_QUALIFIED_RE.match(stripped)
                if m_q:
                    entry = (f"{m_q.group(1)}::{m_q.group(2)}", m_q.group(3).strip())
                else:
                    m_ol = NEXTEST_ONELINE_LIB_RE.match(stripped)
                    if not m_ol:
                        errors.append(
                            f"manifest line {lineno} is neither nextest terse/oneline nor libtest --list output: {stripped!r}"
                        )
                        continue
                    entry = (m_ol.group(1), m_ol.group(2).strip())
        if entry in seen:
            errors.append(f"duplicate manifest entry {entry[0] + ': ' if entry[0] else ''}{entry[1]}")
            continue
        seen.add(entry)
        entries.append(entry)
    return entries, errors


def _package_name(repo_root: Path) -> str:
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.is_file():
        return "libra"
    in_package = False
    for line in cargo_toml.read_text(encoding="utf-8", errors="replace").splitlines():
        stripped = line.strip()
        m_sec = re.match(r"^\[([^\]]+)\]\s*(?:#.*)?$", stripped)
        if m_sec:
            in_package = m_sec.group(1).strip() == "package"
            continue
        if in_package:
            m_name = re.match(r'^name\s*=\s*"([^"]+)"', stripped)
            if m_name:
                return m_name.group(1)
    return "libra"


def _resolve_manifest_os(target_os: str) -> str:
    if target_os != "auto":
        return target_os
    if sys.platform == "darwin":
        return "macos"
    if sys.platform.startswith("win"):
        return "windows"
    return "linux"


def _parse_full_cfg(tokens: Sequence[str], pos: int = 0) -> Tuple[Tuple[str, object], int]:
    if pos >= len(tokens):
        return ("bare", ""), pos
    tok = tokens[pos]
    if tok == "(":
        node, nxt = _parse_full_cfg(tokens, pos + 1)
        if nxt < len(tokens) and tokens[nxt] == ")":
            nxt += 1
        return node, nxt
    if pos + 1 < len(tokens) and tokens[pos + 1] == "(":
        children = []
        pos += 2
        while pos < len(tokens) and tokens[pos] != ")":
            child, pos = _parse_full_cfg(tokens, pos)
            children.append(child)
            if pos < len(tokens) and tokens[pos] == ",":
                pos += 1
        if pos < len(tokens) and tokens[pos] == ")":
            pos += 1
        return (tok, children), pos
    if pos + 2 < len(tokens) and tokens[pos + 1] == "=":
        return ("kv", (tok, tokens[pos + 2].strip('"'))), pos + 3
    return ("bare", tok), pos + 1


def _eval_full_cfg(node: Tuple[str, object], active_features: Set[str], target_os: str) -> Optional[bool]:
    kind, val = node
    if kind == "kv":
        k, v = val  # type: ignore[misc]
        if k == "feature":
            return v in active_features
        if k == "target_os":
            return v == target_os
        return None
    if kind == "bare":
        if val == "unix":
            return target_os in ("macos", "linux")
        if val == "windows":
            return target_os == "windows"
        if val in ("debug_assertions", "test"):
            return True
        return None
    if kind == "not":
        children = val  # type: ignore[assignment]
        r = _eval_full_cfg(children[0], active_features, target_os) if children else None
        return None if r is None else (not r)
    if kind == "all":
        rs = [_eval_full_cfg(ch, active_features, target_os) for ch in val]  # type: ignore[attr-defined]
        if any(r is False for r in rs):
            return False
        if any(r is None for r in rs):
            return None
        return True
    if kind == "any":
        rs = [_eval_full_cfg(ch, active_features, target_os) for ch in val]  # type: ignore[attr-defined]
        if any(r is True for r in rs):
            return True
        if any(r is None for r in rs):
            return None
        return False
    return None


def _eval_manifest_pred(pred: str, active_features: Set[str], target_os: str) -> Optional[bool]:
    toks = acct.tokenize_cfg(pred)
    if not toks:
        return True
    node, _ = _parse_full_cfg(toks, 0)
    return _eval_full_cfg(node, active_features, target_os)


def _cargo_feature_table(cargo_text: str) -> Dict[str, List[str]]:
    """`name -> [dependencies...]` of the `[features]` table in Cargo.toml (comments
    stripped; multi-line arrays supported; other tables ignored)."""
    table: Dict[str, List[str]] = {}
    in_features = False
    pending: Optional[Tuple[str, List[str]]] = None
    for raw_line in cargo_text.splitlines():
        line = acct._strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if pending is not None:
            pending[1].append(line)
            if line.endswith("]"):
                table[pending[0]] = re.findall(r'"([^"]+)"', " ".join(pending[1]))
                pending = None
            continue
        m_sec = re.match(r"^\[([^\]]+)\]\s*$", line)
        if m_sec:
            in_features = m_sec.group(1).strip() == "features"
            continue
        if not in_features:
            continue
        m = re.match(r"^([A-Za-z0-9_.-]+)\s*=\s*(.*)$", line)
        if not m:
            continue
        name, val = m.group(1), m.group(2).strip()
        if val.startswith("[") and not val.endswith("]"):
            pending = (name, [val])
        elif val.startswith("["):
            table[name] = re.findall(r'"([^"]+)"', val)
        else:
            table[name] = []
    return table


def _expand_cargo_features(repo_root: Path, seeds: Set[str]) -> Set[str]:
    """Transitive closure of the local Cargo features enabled by `seeds` through the
    `[features]` table (`keyring-all = ["keyring", ...]`, `default = [...]`, ...).
    External / optional-dependency syntax (`dep:x`, `dep?/feat`, `crate/feat`) is ignored
    cleanly; names that are not local features are kept as given (they never match a
    `required-features` entry unless they are features)."""
    cargo_toml = repo_root / "Cargo.toml"
    table = _cargo_feature_table(cargo_toml.read_text(encoding="utf-8", errors="replace")) if cargo_toml.is_file() else {}
    known = set(table)
    closure: Set[str] = set()
    stack = sorted(seeds)
    while stack:
        feat = stack.pop()
        if feat in closure:
            continue
        closure.add(feat)
        if feat not in table:
            continue
        for dep in table[feat]:
            if "/" in dep or dep.startswith("dep:"):  # optional-dependency feature syntax
                continue
            if dep in known and dep not in closure:
                stack.append(dep)
            elif dep not in known:
                closure.add(dep)
    return closure


def _target_enabled_in_lane(target: dict, lane: str, active_features: Optional[Set[str]] = None,
                            known_features: Optional[Set[str]] = None) -> Optional[bool]:
    """True when cargo builds `target` in `lane` (`required-features` satisfied), False
    when a required (known) feature is missing, None when a required feature is unknown
    to the manifest so lane membership cannot be decided statically. `active_features`
    is the lane feature set expanded through the Cargo `[features]` closure; when it
    is omitted the storage lane set plus the storage features as universe are used."""
    req = set(target.get("required-features", []))
    if not req:
        return True
    active = set(LANES[lane]) if active_features is None else set(active_features)
    known = set(STORAGE_FEATURES) if known_features is None else set(known_features)
    if req <= active:
        return True
    if req <= known:
        return False
    return None


def reconcile_manifest(
    live: Discovery,
    lane: str,
    entries: List[Tuple[str, str]],
    target_os: str = "auto",
    extra_features: Sequence[str] = (),
) -> List[str]:
    """Fail closed on any difference between the tests compiled in `lane` (static
    discovery evaluated for `target_os` + `extra_features`) and the executable names a
    runner listed for that lane. Tests are matched by their full module-qualified
    `test_path` (never the leaf function name). Crate unit-test binaries (`<pkg>` /
    `<pkg>::bin/*`) not matching a `[[test]]` target are skipped from target
    reconciliation after format/placeholder/duplicate checks; targets disabled in
    `lane` (required-features evaluated against the expanded lane feature closure) fail
    closed if listed, and bare libtest manifests fail closed on ambiguous cross-target
    paths."""
    errors: List[str] = []
    idx = LANE_ORDER.index(lane)
    resolved_os = _resolve_manifest_os(target_os)
    active_features = _expand_cargo_features(live.repo_root, set(LANES[lane]) | set(extra_features))
    known_features = active_features | set(_cargo_feature_table(live.cargo_text))
    required_by_target: Dict[str, Set[str]] = collections.defaultdict(set)
    optional_by_target: Dict[str, Set[str]] = collections.defaultdict(set)
    for lt in live.tests:
        if not lt.lanes[idx]:
            continue
        vals = [_eval_manifest_pred(p, active_features, resolved_os) for p in lt.preds]
        if any(v is False for v in vals):
            continue
        if any(v is None for v in vals):
            optional_by_target[lt.target].add(lt.test_path)
        else:
            required_by_target[lt.target].add(lt.test_path)
    targets = {t["name"]: t for t in live.targets}
    enabled = {tname: _target_enabled_in_lane(t, lane, active_features, known_features) for tname, t in targets.items()}
    pkg = _package_name(live.repo_root)
    listed_by_binary: Dict[str, Set[str]] = collections.defaultdict(set)
    unknown_binary = any(b == "" for b, _p in entries)
    for binary, path in entries:
        test_path = path.strip()
        if unknown_binary:
            if binary:
                errors.append(f"manifest mixes binary-qualified and bare entries: {binary}: {path}")
                continue
            owners = sorted(
                tname for tname in targets
                if test_path in required_by_target.get(tname, ()) or test_path in optional_by_target.get(tname, ())
            )
            if not owners:
                errors.append(f"lane {lane}: compiled test {test_path} is not discovered or enabled in any target (extra executable test)")
                continue
            enabled_owners = [t for t in owners if enabled[t] is not False]
            if not enabled_owners:
                reqs = "; ".join(f"{t} requires {sorted(targets[t].get('required-features', []))}" for t in owners)
                errors.append(f"lane {lane}: compiled test {test_path} belongs only to target(s) disabled in this lane ({reqs})")
                continue
            if len(enabled_owners) > 1:
                errors.append(f"lane {lane}: compiled test {test_path} belongs to {len(enabled_owners)} targets enabled in the lane "
                              f"({', '.join(enabled_owners)}): ambiguous cross-target collision")
            for owner in enabled_owners:
                listed_by_binary[owner].add(test_path)
            continue
        if (binary == pkg and binary not in targets) or binary.startswith(f"{pkg}::bin/"):
            continue
        if binary.startswith(f"{pkg}::"):
            binary = binary[len(pkg) + 2:]
        if binary not in targets:
            errors.append(f"lane {lane}: manifest lists unknown test binary {binary!r} (lane / target mismatch)")
            continue
        listed_by_binary[binary].add(test_path)
    if unknown_binary:
        listed = {p.strip() for _b, p in entries}
        for tname in sorted(targets):
            if enabled[tname] is not True:
                continue
            required = required_by_target.get(tname, set())
            missing = sorted(required - listed)
            if missing:
                errors.append(f"lane {lane}: target {tname} is missing {len(missing)} compiled test(s) in the manifest: "
                              f"{missing[:5]}{' ...' if len(missing) > 5 else ''}")
        return errors
    for tname, target in targets.items():
        required = required_by_target.get(tname, set())
        known = required | optional_by_target.get(tname, set())
        listed = listed_by_binary.get(tname, set())
        state = enabled[tname]
        if state is not True:
            if listed and state is False:
                errors.append(f"lane {lane}: target {tname} requires features missing from the lane {sorted(target.get('required-features', []))} "
                              f"yet the manifest lists {len(listed)} test(s)")
            elif listed and state is None:
                errors.append(f"lane {lane}: target {tname} requires non-storage features the lane runner never enables yet the manifest lists {len(listed)} test(s)")
            continue
        if not listed and required:
            errors.append(f"lane {lane}: target {tname} compiles {len(required)} test(s) but the manifest lists none")
        missing = sorted(required - listed)
        if missing:
            errors.append(f"lane {lane}: target {tname} is missing {len(missing)} compiled test(s) in the manifest: "
                          f"{missing[:5]}{' ...' if len(missing) > 5 else ''}")
        extra = sorted(listed - known)
        if extra:
            errors.append(f"lane {lane}: target {tname} lists {len(extra)} compiled test(s) that static discovery does not expect: "
                          f"{extra[:5]}{' ...' if len(extra) > 5 else ''}")
    return errors


def verify_manifests(
    live: Discovery,
    manifests: "Dict[str, Path]",
    target_os: str = "auto",
    extra_features: Sequence[str] = (),
) -> Tuple[List[str], Dict[str, int]]:
    errors: List[str] = []
    counts: Dict[str, int] = {}
    for lane, path in manifests.items():
        text = path.read_text(encoding="utf-8", errors="replace")
        entries, parse_errors = parse_test_list(text)
        errors.extend(f"nextest manifest {lane}={path}: {e}" for e in parse_errors)
        counts[lane] = len(entries)
        errors.extend(
            f"nextest manifest {lane}={path}: {e}"
            for e in reconcile_manifest(live, lane, entries, target_os=target_os, extra_features=extra_features)
        )
    return errors, counts


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def format_summary(status: str, live: Discovery, baseline_path: Optional[Path], result: Optional[dict],
                   adapter_errors: Optional[List[str]], manifest_counts: Optional[Dict[str, int]] = None,
                   adapter_stats: Optional[Dict[str, int]] = None) -> str:
    lines = [f"status: {status}", f"cargo_test_targets: {len(live.targets)}", f"tests_discovered: {len(live.tests)}"]
    lines.append(f"tests_from_macro_expansion: {sum(live.expanded_by_target.values())}")
    lines.append(f"macro_template_tests: {sum(live.templates_by_target.values())}")
    lines.append(f"unresolved_macro_names: {sum(1 for lt in live.tests if '$' in lt.name)}")
    lines.append(f"macro_errors: {len(live.macro_errors)}")
    lines.append("gating_counts: " + json.dumps(live.gating_counts(), sort_keys=True))
    if manifest_counts:
        lines.append("nextest_manifest_entries: " + json.dumps(manifest_counts, sort_keys=True))
    if baseline_path is not None:
        lines.append(f"baseline: {baseline_path}")
    if result is not None:
        rep = result["report"]
        lines.extend([
            f"tests_baseline: {rep['tests_baseline']}",
            f"tests_missing: {rep['tests_missing']}",
            f"tests_drift: {rep['tests_drift']}",
            f"tests_waived: {rep['tests_waived']}",
            f"unbaselined_new_tests: {rep['unbaselined_new_tests']}",
            "targets_zero_runnable: " + json.dumps(rep["targets_zero_runnable"], sort_keys=True),
            "targets_lane_zero_runnable: " + json.dumps(rep.get("targets_lane_zero_runnable", {}), sort_keys=True),
        ])
    if adapter_errors is not None:
        lines.append(f"adapter_errors: {len(adapter_errors)}")
        if adapter_stats is not None:
            lines.append(f"adapter_predicates_checked: {adapter_stats.get('predicates_checked', 0)}")
            lines.append(f"adapter_pure_storage_tests: {adapter_stats.get('tests_with_pure_storage_gates', 0)}")
    return "\n".join(lines)


def _validate_candidate_baseline(live: Discovery, candidate_doc: dict, baseline_path: Path) -> List[str]:
    """Every baseline-file error a freshly built candidate would produce once written:
    schema / row consistency plus the frozen-baseline verification (and strict findings)
    run against the candidate itself (a fresh candidate must self-verify cleanly)."""
    errors = check_baseline_doc(candidate_doc, baseline_path)
    result = verify(live, candidate_doc)
    errors.extend(result["errors"])
    errors.extend(strict_findings(live, result))
    return errors


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    # This script lives at tests/check_storage_coverage.py: parents[1] (= HERE.parent) is the repo root.
    default_root = HERE.parent
    parser.add_argument("--repo-root", type=Path, default=default_root,
                        help="Repository root (default: parent of the tests/ directory holding this script)")
    parser.add_argument("--baseline", type=Path, default=None, help=f"Frozen baseline JSON (default: <repo-root>/{DEFAULT_BASELINE_REL})")
    parser.add_argument("--write-baseline", action="store_true",
                        help="Write the baseline deterministically from live discovery (atomically, only when every check "
                             "passes: macro expansion, adapter contract, manifests and the candidate's self-verification), "
                            "then verify the written file")
    parser.add_argument("--strict", action="store_true", help="Also reject waivers, unbaselined new tests and unresolved module declarations")
    parser.add_argument("--adapter-baseline", action="store_true",
                        help="Verify contract self-consistency with check_backend_test_accountability.py (baseline file not required)")
    parser.add_argument("--nextest-manifest", action="append", default=None, metavar="LANE=PATH",
                        help="Compiled test list for a storage lane (`cargo nextest list --tests --run-ignored all "
                             "--message-format oneline`, `terse`, or `cargo test -- --list` output); repeatable, "
                             "e.g. --nextest-manifest sqlite=/p --nextest-manifest redb=/q. Reconciles executable "
                             "names per lane against static discovery (fails closed on missing or extra tests)")
    parser.add_argument("--manifest-os", choices=("auto", "macos", "linux", "windows"), default="auto",
                        help="Target OS assumed when evaluating platform cfg gates for --nextest-manifest (default: host OS)")
    parser.add_argument("--manifest-feature", action="append", default=[], metavar="FEAT",
                        help="Extra non-storage Cargo feature enabled during --nextest-manifest generation (expanded through the "
                             "Cargo [features] closure together with the lane); repeatable")
    parser.add_argument("--summary", action="store_true", help="Print human-readable summary")
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON report to stdout")
    args = parser.parse_args(argv)

    root = args.repo_root.resolve()
    if not (root / "Cargo.toml").is_file():
        print(f"ERROR: --repo-root {root} has no Cargo.toml", file=sys.stderr)
        return 2
    manifests: "Dict[str, Path]" = {}
    manifest_errors: List[str] = []
    for spec in args.nextest_manifest or []:
        lane, sep, path_text = spec.partition("=")
        lane = lane.strip()
        path = Path(path_text.strip()).expanduser()
        if not sep or lane not in LANE_ORDER:
            print(f"ERROR: --nextest-manifest {spec!r}: expected LANE=PATH with LANE one of {', '.join(LANE_ORDER)}", file=sys.stderr)
            return 2
        if not path.is_file():
            print(f"ERROR: --nextest-manifest {spec!r}: manifest file {path} is missing", file=sys.stderr)
            return 2
        if lane in manifests:
            print(f"ERROR: --nextest-manifest {spec!r}: lane {lane} given twice", file=sys.stderr)
            return 2
        manifests[lane] = path
    live = Discovery(root).build()
    errors: List[str] = []
    adapter_errors: Optional[List[str]] = None
    adapter_stats: Dict[str, int] = {}
    result: Optional[dict] = None
    baseline_path: Optional[Path] = args.baseline or (root / DEFAULT_BASELINE_REL)
    errors.extend(live.macro_errors)  # unresolved macro expansion / `$` placeholders fail closed

    if args.adapter_baseline:
        adapter_errors, adapter_stats = adapter_check_detail(live)
        errors.extend(adapter_errors)
        if not args.write_baseline and args.baseline is None:
            baseline_path = None  # pure adapter mode: no baseline file is required
    manifest_counts: Dict[str, int] = {}
    if manifests:
        manifest_errors, manifest_counts = verify_manifests(
            live, manifests, target_os=args.manifest_os, extra_features=tuple(args.manifest_feature)
        )
        errors.extend(manifest_errors)
    if args.write_baseline and baseline_path is not None:
        # P1-10: build and validate the candidate in memory, evaluate EVERY error source
        # (macro expansion, unresolved modules, adapter contract, manifests, candidate
        # schema / self-verification) and only then replace the file atomically. Any
        # failing check leaves the previous baseline untouched byte-for-byte.
        candidate_doc = live.baseline_document()
        candidate_errors = _validate_candidate_baseline(live, candidate_doc, baseline_path)
        unresolved = [f"unresolved module declaration: {u}" for u in live.unresolved]
        blockers = list(errors) + unresolved + candidate_errors
        if blockers:
            print(f"ERROR: refusing to --write-baseline: {len(blockers)} unresolved error(s); "
                  f"{baseline_path} left untouched", file=sys.stderr)
            errors.extend(unresolved)
            errors.extend(candidate_errors)
        else:
            write_baseline(candidate_doc, baseline_path)
    if baseline_path is not None:
        doc, read_errors = read_baseline(baseline_path)
        errors.extend(read_errors)
        if doc is not None:
            result = verify(live, doc)
            errors.extend(result["errors"])
            if args.strict:
                errors.extend(strict_findings(live, result))
    status = "PASS" if not errors else "FAIL"
    if args.json:
        print(json.dumps({"ok": not errors, "errors": errors, "adapter_errors": adapter_errors,
                          "adapter_stats": adapter_stats or None,
                          "manifest": {"lanes": sorted(manifests), "entries": manifest_counts, "errors": manifest_errors},
                          "result": result, "discovery": adapter_summary(live)}, indent=2, sort_keys=True))
    else:
        if args.summary or not errors:
            print(format_summary(status, live, baseline_path, result, adapter_errors, manifest_counts, adapter_stats))
        for e in errors:
            print(f"ERROR: {e}", file=sys.stderr)
    return 0 if not errors else 1


if __name__ == "__main__":
    sys.exit(main())
