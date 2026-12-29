#!/usr/bin/env python3
"""Per-command Rust launcher isolation audit (GC-14 Wave 1 ER-05 Round 2, P1-07).

The earlier lexical check in ``gc14_preflight.py`` only inspected lines that
contained ``env_clear()`` and accepted any ``HOME`` / ``gc14::`` text anywhere in
the enclosing ``fn``.  That model cannot tell two sibling commands apart: a
function whose first command sets a private ``HOME`` and whose second command
inherits the host environment passed the audit.  This module replaces it with
an engine that tracks **every** Rust ``Command::new(...)`` expression in the
``*.rs`` files under a scan root and judges each command on its own evidence.

This conservative static hygiene guard fails closed on unrecognized mutation,
aliasing and shadowing patterns without attempting to interpret rustc MIR.
Runtime isolation checks live in tests/sqr470_identity_isolation_test.rs
and tests/compat/sqr92_isolation.rs.

What is tracked
---------------
* Every ``<path>::Command::new(...)`` / ``CommandBuilder::new(...)`` site and
  every ``gc14::`` launch helper call (``repo_command``, ``run_probe``, ...)
  is a launch site (``stats["entries"]``).
* A site is either *fluent* (the ``Command::new`` expression is consumed by its
  own method chain: ``Command::new(x).env(..).output()``) or *bound* (``let [mut]
  cmd = Command::new(x);`` followed by ``cmd.env(..)``, ``cmd.output()`` or a
  helper call receiving ``&mut cmd`` inside the binding's block).  The binding
  lifetime ends at the end of its block **or** at the next ``let [mut] cmd`` that
  shadows the name, so satisfaction is never shared between sibling commands.
* A program is a *Libra launch* when its expression targets
  ``env!("CARGO_BIN_EXE_libra")`` / ``option_env!("CARGO_BIN_EXE_libra")``, the
  ``"libra"`` string, an accessor named ``libra_bin`` / ``libra_exe`` / ``libra``
  (directly or through a local ``let``/``const`` resolved from those), whether or
  not ``env_clear()`` is called.
* Every ``env_clear()`` on any command (Libra, git, python, node, ...) is a
  checked isolation site.

Isolation evidence for one command (evaluated in source order on that command
only): ``.env("HOME", <private>)`` / ``.envs([...("HOME", <private>)...])`` whose
value is not a system temp directory call or root literal (``/tmp``, ``/private/tmp``, ``/var/tmp``,
``/var/folders``, ``/dev/shm`` or a sub-directory of them), not empty and not a
copy of the ambient ``HOME``; or delegation of that command to an approved
helper (``gc14::`` helpers, ``apply_isolated_env``, ``libra_command``,
``run_libra_command``, ``with_isolated_home``) or to a local function in the
same file whose ``&mut Command`` parameter it isolates.  At each execution (or at builder exit), every
reaching path must isolate HOME. Both env_clear() and env_remove("HOME")
discard earlier evidence. Unknown environment keys also discard isolation evidence.
An omitted HOME requires an absent or empty USERPROFILE and a complete test-home bundle.

Findings are ``file:line: reason`` strings.  The audit fails closed when no
Libra launch or ``env_clear()`` site was inspected at all.

CLI::

    python3 -B tests/gc14_launcher_audit.py [scan_root] [--json]

Exit codes: 0 = clean (and something was inspected), 2 = usage error,
3 = findings (or nothing inspected), 4 = input error.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from bisect import bisect_right
from pathlib import Path
from typing import Dict, Iterable, List, NamedTuple, Optional, Sequence, Set, Tuple

EXIT_OK, EXIT_USAGE, EXIT_FAILED, EXIT_INPUT = 0, 2, 3, 4
SKIP_PARTS = ("target", ".libra", "node_modules", ".git", "__pycache__")
SYSTEM_TEMP_ROOTS = ("/tmp", "/private/tmp", "/var/tmp", "/var/folders", "/dev/shm")
LIBRA_MACRO = "CARGO_BIN_EXE_libra"
# Identifiers that are, by name, the Libra executable (directly or as accessors).
LIBRA_NAMES = frozenset({"libra", "libra_bin", "libra_exe", "libra_binary", "libra_path", "libra_executable"})
# Identifiers that resolve to the Libra executable when they name a local binding.
LIBRA_BINDING_HINTS = ("bin", "binary", "exe", "executable", "path", "cmd", "libra")
# Helpers that are known to isolate the ``&mut Command`` they receive.
APPROVED_HELPERS = ("apply_isolated_env", "libra_command", "run_libra_command", "with_isolated_home", "gc14")
# ``gc14::<name>(...)`` calls that launch Libra through the shared isolated identity.
GC14_LAUNCHERS = frozenset({"repo_command", "run_probe", "command", "probe", "spawn"})
EXEC_METHODS = {"spawn", "status", "output", "exec"}
# Explicit exports only. An arbitrary *_ENV identifier can still name HOME.
EXPORTED_KEYS = {
    "libra::utils::pager::LIBRA_TEST_ENV": "LIBRA_TEST",
    "libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV": "LIBRA_NO_AUTO_MAINTENANCE",
    "libra::storage::LIBRA_CONFIG_GLOBAL_DB_ENV": "LIBRA_CONFIG_GLOBAL_DB",
    "libra::storage::LIBRA_CONFIG_SYSTEM_DB_ENV": "LIBRA_CONFIG_SYSTEM_DB",
    "libra::storage::LIBRA_STORAGE_BACKEND_ENV": "LIBRA_STORAGE_BACKEND",
    "libra::internal::operation::COMMIT_EDITOR_REENTRY_TOKEN_ENV": "LIBRA_INTERNAL_COMMIT_EDITOR_REENTRY_TOKEN",
}
COMMAND_TYPES = frozenset({"Command", "CommandBuilder", "TokioCommand"})

# --------------------------------------------------------------------------- #
# Lexer
# --------------------------------------------------------------------------- #

MASTER_RE = re.compile(
    r"(?P<ws>\s+)"
    r"|(?P<line>//[^\n]*)"
    r"|(?P<block>/\*)"
    r"|(?P<rawident>r#[A-Za-z_]\w*)"
    r"|(?P<raw>b?r(?P<h>#{0,16})\".*?\"(?P=h))"
    r"|(?P<str>b?\"(?:[^\"\\]|\\.)*\")"
    r"|(?P<char>b?'(?:\\u\{[0-9a-fA-F]+\}|\\x[0-9a-fA-F]{2}|\\.|[^'\\]))'"
    r"|(?P<life>'[A-Za-z_]\w*)"
    r"|(?P<num>\d(?:[\d_]*\.)?[\d_]*(?:[eE][+-]?\d[\d_]*)?[a-zA-Z][\w]*|\d[\d_]*)"
    r"|(?P<ident>[A-Za-z_]\w*)"
    r"|(?P<punct>->|=>|::|==|!=|<=|>=|&&|\|\||<<|>>|\.\.=|\.\.\.|\.\.|[{}()\[\];,.&|?:<>=!+\-*/%^@#$~'`])",
    re.S,
)

# A token is ``(kind, start, end, text)``; offsets index the original source.
Token = Tuple[str, int, int, str]
OPENERS, CLOSERS = "([{", ")]}"


def strip_raw(text: str) -> str:
    return text[2:] if text.startswith("r#") else text


def string_value(text: str) -> str:
    """Return the decoded body of a Rust string/byte-string token."""
    body = text[1:] if text[:1] == "b" else text
    if body[:1] == "r":
        match = re.match(r'r(#*)"(.*?)"\1$', body, re.S)
        return match.group(2) if match else body
    body = body[1:-1]
    body = body.replace("\\\\", "\x00").replace('\\"', '"').replace("\\n", "\n").replace("\\t", "\t")
    return body.replace("\x00", "\\")


def lex(src: str) -> List[Token]:
    """Tokenize Rust source.  Comments are dropped; literals become single tokens."""
    tokens: List[Token] = []
    length = len(src)
    skip_until = 0
    for match in MASTER_RE.finditer(src):
        start = match.start()
        if start < skip_until:
            continue
        kind = match.lastgroup or ""
        end = match.end()
        if kind in ("ws", "line"):
            continue
        if kind == "block":
            # Block comments nest in Rust.
            depth, pos = 1, end
            while pos < length and depth:
                opener = src.find("/*", pos)
                closer = src.find("*/", pos)
                if closer < 0:
                    pos = length
                    break
                if 0 <= opener < closer:
                    depth += 1
                    pos = opener + 2
                else:
                    depth -= 1
                    pos = closer + 2
            skip_until = pos
            continue
        tokens.append((kind, start, end, match.group()))
    return tokens


# --------------------------------------------------------------------------- #
# Structure
# --------------------------------------------------------------------------- #


class Let:
    """``let [mut] NAME [: Type] = expr;`` (also ``const``/``static`` items)."""

    __slots__ = ("name", "idx", "name_idx", "eq_idx", "expr_start", "expr_end", "block_open")

    def __init__(self, name: str, idx: int, name_idx: int, eq_idx: int, expr_start: int, expr_end: int, block_open: int) -> None:
        self.name, self.idx, self.name_idx = name, idx, name_idx
        self.eq_idx, self.expr_start, self.expr_end = eq_idx, expr_start, expr_end
        self.block_open = block_open


class FnDef:
    """A ``fn`` item with a body and its (name, normalized type) parameters."""

    __slots__ = ("name", "idx", "body_open", "body_close", "params")

    def __init__(self, name: str, idx: int, body_open: int, body_close: int, params: List[Tuple[str, str]]) -> None:
        self.name, self.idx, self.body_open, self.body_close, self.params = name, idx, body_open, body_close, params

    def command_params(self) -> Set[str]:
        return {pname for pname, ptype in self.params if ptype in COMMAND_TYPES}


class Method:
    __slots__ = ("name", "args_start", "args_end", "idx")

    def __init__(self, name: str, args_start: int, args_end: int, idx: int) -> None:
        self.name, self.args_start, self.args_end, self.idx = name, args_start, args_end, idx


class Delegation:
    """A call ``callee(..., [&mut] NAME, ...)`` that received the command."""

    __slots__ = ("path", "simple", "argpos", "method_call", "idx")

    def __init__(self, path: List[str], simple: str, argpos: int, method_call: bool, idx: int) -> None:
        self.path, self.simple, self.argpos, self.method_call, self.idx = path, simple, argpos, method_call, idx


class Site:
    """One tracked launch: ``Command::new`` expression or ``gc14::`` launcher call."""

    __slots__ = ("idx", "program_text", "binding", "chain_end", "events", "is_libra", "is_gc14")

    def __init__(self, idx: int, program_text: str, binding: Optional[Let], chain_end: int, is_gc14: bool) -> None:
        self.idx, self.program_text, self.binding, self.chain_end = idx, program_text, binding, chain_end
        self.events: List[Tuple[int, str, object]] = []
        self.is_libra = is_gc14
        self.is_gc14 = is_gc14


class FileModel:
    def __init__(self, src: str, tokens: List[Token]) -> None:
        self.src = src
        self.tokens = tokens
        self.newlines = [0] + [m.end() for m in re.finditer(r"\n", src)]
        n = len(tokens)
        self.pairs: Dict[int, int] = {}
        self.enc_block = [-1] * n  # innermost enclosing ``{`` token index
        self.inner_open = [-1] * n  # innermost enclosing ``(`/``[``/``{`` token index
        self._build_pairs()
        self.patterns = None
        self.pattern_declarations = set()
        self.temp_imports = None
        # A reference can move through several immutable aliases before a write.
        self.deref_targets = {strip_raw(self.text(i)) for i in range(1, n)
                              if self.text(i - 1) == "*" and self.is_ident(i)}
        self.lets: List[Let] = self._find_lets()
        self.declarations = {binding.name_idx for binding in self.lets}
        self.fns: List[FnDef] = self._find_fns()
        self.fn_ends = {fn.idx: fn.body_close for fn in self.fns if fn.body_open >= 0}
        self.fn_by_name: Dict[str, List[FnDef]] = {}
        for fn in self.fns:
            self.fn_by_name.setdefault(fn.name, []).append(fn)
        self.neutral_calls: Set[Tuple[Tuple[str, ...], str, int]] = set()
        self.isolation: Dict[Tuple[int, str], bool] = {}

    # -- helpers -----------------------------------------------------------
    def text(self, idx: int) -> str:
        return self.tokens[idx][3] if 0 <= idx < len(self.tokens) else ""

    def kind(self, idx: int) -> str:
        return self.tokens[idx][0] if 0 <= idx < len(self.tokens) else ""

    def line(self, offset: int) -> int:
        return bisect_right(self.newlines, offset)

    def line_of_token(self, idx: int) -> int:
        return self.line(self.tokens[idx][1])

    def is_ident(self, idx: int, text: Optional[str] = None) -> bool:
        if not (0 <= idx < len(self.tokens)) or self.tokens[idx][0] not in ("ident", "rawident"):
            return False
        return text is None or strip_raw(self.tokens[idx][3]) == text

    def _build_pairs(self) -> None:
        pairs = self.pairs
        block_stack: List[int] = []
        open_stack: List[int] = []
        for i, tok in enumerate(self.tokens):
            if tok[0] == "punct":
                ch = tok[3]
                if ch in OPENERS:
                    self.enc_block[i] = block_stack[-1] if block_stack else -1
                    self.inner_open[i] = open_stack[-1] if open_stack else -1
                    open_stack.append(i)
                    if ch == "{":
                        block_stack.append(i)
                    continue
                if ch in CLOSERS:
                    self.enc_block[i] = block_stack[-1] if block_stack else -1
                    self.inner_open[i] = open_stack[-1] if open_stack else -1
                    if open_stack:
                        opener = open_stack.pop()
                        if OPENERS.index(self.tokens[opener][3]) == CLOSERS.index(ch):
                            pairs[opener] = i
                            pairs[i] = opener
                    if ch == "}" and block_stack:
                        block_stack.pop()
                    continue
            self.enc_block[i] = block_stack[-1] if block_stack else -1
            self.inner_open[i] = open_stack[-1] if open_stack else -1

    def block_ancestors(self, idx: int) -> Set[int]:
        """Token indexes of every ``{`` block enclosing ``idx`` (innermost first)."""
        seen: Set[int] = set()
        block = self.enc_block[idx] if idx < len(self.tokens) else -1
        while block != -1 and block not in seen:
            seen.add(block)
            block = self.enc_block[block]
        return seen

    def find_eq(self, start: int, limit: int) -> Optional[int]:
        """First ``=`` at nesting depth 0 in ``[start, limit)``."""
        depth = 0
        for j in range(start, min(limit, len(self.tokens))):
            if self.tokens[j][0] != "punct":
                continue
            ch = self.tokens[j][3]
            if ch in OPENERS:
                depth += 1
            elif ch in CLOSERS:
                if depth == 0:
                    return None
                depth -= 1
            elif ch == "=" and depth == 0:
                return j
        return None

    def statement_end(self, start: int, limit: int) -> int:
        """Index of the ``;``/block end that terminates the statement starting at ``start``."""
        depth = 0
        for j in range(start, min(limit, len(self.tokens))):
            if self.tokens[j][0] != "punct":
                continue
            ch = self.tokens[j][3]
            if ch in OPENERS:
                depth += 1
            elif ch in CLOSERS:
                if depth == 0:
                    return j
                depth -= 1
            elif ch == ";" and depth == 0:
                return j
        return min(limit, len(self.tokens)) - 1

    # -- items -------------------------------------------------------------
    def _find_lets(self) -> List[Let]:
        lets: List[Let] = []
        n = len(self.tokens)
        for i, tok in enumerate(self.tokens):
            if tok[0] != "ident" or tok[3] not in ("let", "const", "static"):
                continue
            if tok[3] == "let" and self.text(i - 1) in ("if", "while", "&&"):
                continue
            j = i + 1
            while self.text(j) == "mut":
                j += 1
            if not self.is_ident(j) or self.text(j + 1) not in (":", "=", ";"):
                continue
            name = strip_raw(self.text(j))
            name_idx = j
            block_open = self.enc_block[i]
            limit = self.pairs.get(block_open, n)
            end = self.statement_end(j + 1, limit)
            if self.text(end) != ";":
                continue
            eq = self.find_eq(j + 1, end)
            if eq is None:
                # A deferred initializer must not consume the next statement.
                if tok[3] == "let":
                    lets.append(Let(name, i, name_idx, end, end, end, block_open))
            else:
                lets.append(Let(name, i, name_idx, eq, eq + 1, end, block_open))
        return lets

    def _split_top_level(self, start: int, end: int) -> List[List[int]]:
        chunks: List[List[int]] = [[]]
        depth = 0
        for j in range(start, end):
            if self.tokens[j][0] == "punct":
                ch = self.tokens[j][3]
                if ch in OPENERS:
                    depth += 1
                elif ch in CLOSERS:
                    depth -= 1
                elif ch == "," and depth == 0:
                    chunks.append([])
                    continue
            chunks[-1].append(j)
        return chunks

    @staticmethod
    def _normalize_type(tokens: Sequence[Token], idxs: Sequence[int]) -> str:
        text = "".join(strip_raw(tokens[j][3]) for j in idxs)
        text = text.replace("&", "").replace("mut", "")
        for prefix in ("std::process::", "tokio::process::", "core::process::", "portable_pty::", "crate::process::"):
            if text.startswith(prefix):
                text = text[len(prefix):]
        return text

    def _find_fns(self) -> List[FnDef]:
        fns: List[FnDef] = []
        n = len(self.tokens)
        for i, tok in enumerate(self.tokens):
            if tok[0] != "ident" or tok[3] != "fn" or not self.is_ident(i + 1):
                continue
            name = strip_raw(self.text(i + 1))
            params: List[Tuple[str, str]] = []
            body_open = -1
            depth = 0
            paren = None
            for j in range(i + 2, n):
                ch = self.text(j)
                if self.tokens[j][0] != "punct":
                    continue
                if ch in OPENERS:
                    if ch == "{" and depth == 0:
                        body_open = j
                        break
                    if ch == "(" and paren is None and depth == 0:
                        paren = j
                    depth += 1
                elif ch in CLOSERS:
                    depth -= 1
                elif depth == 0 and ch == ";":
                    break
            if paren is not None and paren in self.pairs:
                for chunk in self._split_top_level(paren + 1, self.pairs[paren]):
                    if not chunk:
                        continue
                    colon_at = next((p for p, k in enumerate(chunk) if self.text(k) == ":"), None)
                    if colon_at is None:
                        # ``self`` / ``&self`` / ``&mut self`` (or a bare pattern).
                        names = [k for k in chunk if self.is_ident(k) and self.text(k) != "mut"]
                        pname = strip_raw(self.text(names[-1])) if names else ""
                        params.append((pname, "self" if pname == "self" else self._normalize_type(self.tokens, chunk)))
                        continue
                    name_part = chunk[:colon_at]
                    pnames = [k for k in name_part if self.is_ident(k) and self.text(k) != "mut"]
                    params.append((strip_raw(self.text(pnames[-1])) if pnames else "", self._normalize_type(self.tokens, chunk[colon_at + 1 :])))
            body_close = self.pairs.get(body_open, n - 1) if body_open != -1 else -1
            fns.append(FnDef(name, i, body_open, body_close, params))
        return fns

    # -- program resolution ------------------------------------------------
    def _expr_is_libra(self, idxs: Sequence[int], depth: int = 0) -> bool:
        """Whether a program expression clearly targets the Libra executable."""
        for k in idxs:
            tok = self.tokens[k]
            if LIBRA_MACRO in tok[3]:
                return True
            if tok[0] == "str":
                if os.path.basename(string_value(tok[3])) == "libra":
                    return True
            elif tok[0] in ("ident", "rawident"):
                name = strip_raw(tok[3])
                if name in LIBRA_NAMES:
                    return True
                # A plain local variable resolved through its own binding.
                if depth < 4 and self.text(k + 1) != "(" and self.text(k - 1) not in ("::", "."):
                    binding = self._binding_for(name, k)
                    if binding is not None and self._expr_is_libra(range(binding.expr_start, binding.expr_end), depth + 1):
                        return True
        return False
    def _binding_for(self, name: str, use_idx: int) -> Optional[Let]:
        """The local ``let``/``const`` of ``name`` visible at ``use_idx`` (last declaration wins)."""
        best: Optional[Let] = None
        ancestors = self.block_ancestors(use_idx)
        for let in self.lets:
            if let.name != name or let.expr_end >= use_idx:
                continue
            if let.block_open == -1 or let.block_open in ancestors:
                if best is None or let.idx > best.idx:
                    best = let
        return best

    def resolve_program(self, idxs: Sequence[int]) -> bool:
        if not idxs:
            return False
        if self._expr_is_libra(idxs):
            return True
        # ``let bin = env!("CARGO_BIN_EXE_libra"); Command::new(bin)`` style indirection.
        for k in idxs:
            tok = self.tokens[k]
            if tok[0] != "ident" or self.text(k + 1) == "(" or self.text(k - 1) in ("::", "."):
                continue
            name = strip_raw(tok[3])
            if name.lower() not in LIBRA_BINDING_HINTS:
                continue
            binding = self._binding_for(name, k)
            if binding is not None and self._expr_is_libra(range(binding.expr_start, binding.expr_end)):
                return True
        return False

    def enclosing_fn(self, idx: int) -> Optional[FnDef]:
        """Innermost ``fn`` whose body encloses token ``idx``."""
        best = None
        for fn in self.fns:
            if fn.body_open != -1 and fn.body_open < idx < fn.body_close and (best is None or fn.body_open > best.body_open):
                best = fn
        return best

    def libra_parameter_program(self, site_idx: int, program: Sequence[int]) -> bool:
        """``fn run_libra(binary: &Path) { Command::new(binary) }``: a single identifier
        parameter of a function whose name says it runs Libra is a Libra launch."""
        names = [strip_raw(self.tokens[j][3]) for j in program if self.tokens[j][0] in ("ident", "rawident")]
        if len(names) != 1 or any(self.tokens[j][0] == "str" for j in program):
            return False
        fn = self.enclosing_fn(site_idx)
        return fn is not None and "libra" in fn.name and any(pname == names[0] for pname, _ in fn.params)

    # -- helpers -----------------------------------------------------------
    def helper_isolates(self, fn: FnDef, param: str, visiting: Set[int]) -> bool:
        key = (fn.idx, param)
        if fn.body_open == -1 or fn.idx in visiting:
            return False
        if key not in self.isolation:
            flow = evaluate_events(self, self.parameter_events(fn, param), fn.body_open + 1,
                                   fn.body_close, visiting | {fn.idx})
            self.isolation[key] = flow.isolates()
        return self.isolation[key]

    def parameter_events(self, fn: FnDef, param: str) -> List[Tuple[int, str, object]]:
        events = []
        for k in range(fn.body_open + 1, fn.body_close):
            if not self.is_ident(k, param) or self.text(k - 1) in (".", "::") or self.text(k + 1) == "::":
                continue
            binding = self._binding_for(param, k)
            if binding is not None and binding.idx > fn.body_open:
                continue
            if self.enclosing_fn(k) is fn:
                self._collect_usage(k, events)
        return events

    def chain_methods(self, start: int, events: List[Tuple[int, str, object]]) -> int:
        """Follow ``x.m1(..).m2(..)?...`` from the token before the first ``.``; record every method."""
        j = start
        while True:
            if self.text(j + 1) == "." and self.is_ident(j + 2) and self.text(j + 3) == "(":
                self._record_method(j + 2, events)
                close = self.pairs.get(j + 3)
                if close is None:
                    return j + 3
                if self.text(j + 2) in EXEC_METHODS:
                    return close
                j = close
                continue
            if self.text(j + 1) == "." and self.is_ident(j + 2, "await"):
                j += 2
                continue
            if self.text(j + 1) == "?":
                j += 1
                continue
            return j

    def _collect_usage(self, k: int, events: List[Tuple[int, str, object]]) -> None:
        """Record the evidence carried by one use of a command variable at ``k``."""
        end = self.chain_methods(k, events)
        self.argument(k, end, events)

    def argument(self, k: int, end: int, events: List[Tuple[int, str, object]]) -> None:
        """A helper receives the command after its argument chain has run."""
        opener = self.inner_open[k]
        if opener < 0 or self.text(opener) != "(" or not self.is_ident(opener - 1):
            return
        if events and events[-1][1] == "exec" and events[-1][0] >= k:
            return  # the argument is the result of an execution
        callee = opener - 1
        for pos, chunk in enumerate(self._split_top_level(opener + 1, self.pairs.get(opener, opener))):
            if not chunk or chunk[-1] != end or k not in chunk:
                continue
            path = []
            cursor = callee - 1
            while self.text(cursor) in ("::", ".") and self.is_ident(cursor - 1):
                path.append(strip_raw(self.text(cursor - 1)))
                cursor -= 2
            call = Delegation(path[::-1], strip_raw(self.text(callee)), pos, self.text(callee - 1) == ".", callee)
            events.append((end, "delegate", call))
            return

    def _pattern_scopes(self):
        """Index pattern bindings by their actual scope, including unbraced arms."""
        scopes = {}
        flow = Flow(self, (), set())
        n = len(self.tokens)

        def record(first, stop, start, end, iterator=None, source=None):
            for k in range(first, stop):
                if self.kind(k) not in ("ident", "rawident") or self.text(k) in ("mut", "ref", "_"):
                    continue
                if self.text(k - 1) == "::" or self.text(k + 1) in ("::", "(", "{"):
                    continue
                if self.text(k + 1) == ":" and k + 1 < stop:
                    continue  # struct field label
                self.pattern_declarations.add(k)
                scopes.setdefault(strip_raw(self.text(k)), []).append((k, start, end, iterator, source))

        for i, tok in enumerate(self.tokens):
            word = tok[3]
            if word not in ("let", "for", "match"):
                continue
            end = self.pairs.get(self.enc_block[i], n)
            if word == "let" and i + 1 + int(self.text(i + 1) == "mut") in self.declarations:
                continue
            if word == "match":
                body = flow.body_open(i, end)
                if body < end and body in self.pairs:
                    for first, arrow, stop in flow.arm_ranges(body + 1, self.pairs[body]):
                        guard = next((k for k in flow.top_level(first, arrow) if self.text(k) == "if"), arrow)
                        record(first, guard, guard, stop)
                continue
            sep = "in" if word == "for" else "="
            split = next((k for k in flow.top_level(i + 1, end)
                          if self.text(k) in (sep, ";", ":")), end)
            if word == "for" and self.text(split) != "in":
                continue
            if word == "for" or self.text(i - 1) in ("if", "while", "&&"):
                body = flow.body_open(split, end)
                if body < end and body in self.pairs:
                    iterator = (i + 1, split, body) if word == "for" else None
                    start = body + 1
                    if word == "let":
                        start = next((k for k in flow.top_level(split + 1, body)
                                      if self.text(k) == "&&"), start)
                    record(i + 1, split, start, self.pairs[body], iterator)
                else:
                    # An ambiguous body must never expose an outer constant.
                    record(i + 1, split, split + 1, end)
            elif split < end:
                stop = self.statement_end(split, end)
                eq = self.find_eq(split, stop)
                source = (i + 1, split, eq + 1, stop) if eq is not None else None
                record(i + 1, split, stop + 1, end, source=source)
        return scopes

    def _pattern_for(self, name, use, binding):
        if self.patterns is None:
            self.patterns = self._pattern_scopes()
        return max((scope for scope in self.patterns.get(name, ())
                    if scope[1] <= use < scope[2] and (not binding or scope[0] > binding.name_idx)),
                   default=None)

    def key_list(self, start, end, column, depth):
        """Resolve an immutable literal slice used by a for loop."""
        if depth > 12:
            return None
        start += int(self.text(start) == "&")
        if [self.text(j) for j in range(end - 4, end)] == [".", "iter", "(", ")"]:
            end -= 4
        if end == start + 1 and self.is_ident(start):
            binding = self._binding_for(strip_raw(self.text(start)), start)
            if binding and not self._pattern_for(binding.name, start, binding) and self.text(binding.idx + 1) != "mut":
                return self.key_list(binding.expr_start, binding.expr_end, column, depth + 1)
        if self.text(start) != "[" or self.pairs.get(start) != end - 1:
            return None
        keys = set()
        for item in self._split_top_level(start + 1, end - 1):
            if not item:
                continue
            if column is not None:
                if self.text(item[0]) != "(" or self.pairs.get(item[0]) != item[-1]:
                    return None
                fields = self._split_top_level(item[0] + 1, item[-1])
                if column >= len(fields):
                    return None
                item = fields[column]
            values = self.env_keys(item, depth + 1)
            if values is None:
                return None
            keys.update(values)
        return keys

    def env_keys(self, args, depth=0):
        if not args or depth > 12:
            return None
        if len(args) != 1:
            path = "".join(self.text(j) for j in args)
            return {EXPORTED_KEYS[path]} if path in EXPORTED_KEYS else None
        i = args[0]
        if self.kind(i) in ("str", "raw"):
            key = string_value(self.text(i))
            return {key} if "\\" not in key else None
        if not self.is_ident(i):
            return None
        name = strip_raw(self.text(i))
        binding = self._binding_for(name, i)
        pattern = self._pattern_for(name, i, binding)
        if pattern:
            k, _, _, iterator, _ = pattern
            if iterator is None:
                return None
            first, split, body = iterator
            first += int(self.text(first) == "&")
            column = None
            if self.text(first) == "(" and self.pairs.get(first) == split - 1:
                fields = self._split_top_level(first + 1, split - 1)
                column = next((j for j, field in enumerate(fields) if field in ([k], [k - 1, k])
                               and (len(field) == 1 or self.text(k - 1) in ("&", "ref"))), None)
                if column is None or any(self.text(j) == ".." for j in range(first, split)):
                    return None
            elif first != k or split != k + 1:
                return None
            keys = self.key_list(split + 1, body, column, depth + 1)
            if column is not None and keys and any(key.upper() in TRACKED_KEYS for key in keys):
                return None
            return keys
        if binding:
            if self.text(binding.idx + 1) != "mut":
                return self.env_keys(range(binding.expr_start, binding.expr_end), depth + 1)
            return None
        if any(path.endswith("::" + name) for path in EXPORTED_KEYS):
            for j in range(i):
                if self.text(j) == "use" and self.text(j + 1) == "libra":
                    for path in self.import_paths(j + 1, self.statement_end(j + 1, i)):
                        if path.endswith("::" + name) and path in EXPORTED_KEYS:
                            return {EXPORTED_KEYS[path]}
        return None

    def import_paths(self, start, end, aliases=False):
        """Expand grouped use trees, excluding glob imports and optionally aliases."""
        for item in self._split_top_level(start, end):
            if not item:
                continue
            if self.text(item[-1]) == "}" and item[-1] in self.pairs:
                group = self.pairs[item[-1]]
                prefix = "".join(self.text(j) for j in range(item[0], group))
                for suffix in self.import_paths(group + 1, item[-1], aliases):
                    yield prefix + suffix
            elif aliases and len(item) >= 3 and self.text(item[-2]) == "as":
                yield "".join(self.text(j) for j in item[:-2]) + " as " + self.text(item[-1])
            elif all(self.text(j) not in ("as", "*") for j in item):
                yield "".join(self.text(j) for j in item)

    def _record_env_kv(self, idx, key, val_idxs, events):
        # A mixed-case spelling overwrites its uppercase counterpart only on Windows.
        if key != key.upper():
            changes = []
            self._record_env_kv(idx, key.upper(), val_idxs, changes)
            events.extend((idx, "windows", (kind, value)) for _, kind, value in changes)
            return
        if val_idxs is None:
            if key in CONFIG_BITS:
                events.append((idx, "env_remove_cfg", CONFIG_BITS[key]))
            elif key == "HOME":
                events.append((idx, "env_remove_home", None))
            elif key == "USERPROFILE":
                events.append((idx, "userprofile", "env_remove"))
            elif key in ("LIBRA_TEST", "LIBRA_TEST_HOME"):
                events.append((idx, "env_remove_" + key[6:].lower(), None))
            return
        if key == "HOME":
            events.append((idx, "home", self.env_var_value(val_idxs)))
        elif key == "USERPROFILE":
            events.append((idx, "userprofile", self.env_var_value(val_idxs)))
        elif key == "LIBRA_TEST":
            lits = self._string_literals(self.tokens, val_idxs)
            raw = self.src[self.tokens[val_idxs[0]][1]:self.tokens[val_idxs[-1]][2]].strip() if val_idxs else ""
            events.append((idx, "libra_test", lits == ["1"] and raw == '"1"'))
        elif key == "LIBRA_TEST_HOME":
            events.append((idx, "libra_test_home", self.env_var_value(val_idxs)))
        elif key in CONFIG_BITS:
            events.append((idx, "libra_cfg", (CONFIG_BITS[key], self.env_var_value(val_idxs) == "private")))

    def _record_method(self, name_idx: int, events: List[Tuple[int, str, object]]) -> None:
        name = strip_raw(self.text(name_idx))
        open_paren = name_idx + 1
        close = self.pairs.get(open_paren)
        if close is None:
            return
        if name in EXEC_METHODS:
            events.append((name_idx, "exec", None))
        elif name == "env_clear":
            events.append((name_idx, "env_clear", None))
        elif name in ("env", "env_remove"):
            args = self._split_top_level(open_paren + 1, close)
            keys = self.env_keys(args[0])
            if keys is None:
                events.append((name_idx, "dynamic_key", None))
            elif name == "env_remove" or len(args) >= 2:
                changes = []
                for key in keys:
                    self._record_env_kv(name_idx, key, None if name == "env_remove" else args[1], changes)
                if len(keys) > 1 and changes:
                    # An iteration can select any key, so no single write is guaranteed.
                    events.extend((idx, "optional", (kind, value)) for idx, kind, value in changes)
                else:
                    events.extend(changes)
        elif name == "envs":
            start = open_paren + 1
            end = close - int(self.text(close - 1) == ",")
            if self.text(start) == "&":
                start += 1
            if self.text(start) == "vec" and self.text(start + 1) == "!":
                start += 2
            literal = self.text(start) == "[" and self.pairs.get(start) == end - 1
            # Record known pairs even in mixed lists. Only a complete literal
            # list can rule out a later overwrite by an unknown key.
            known = set()
            for j in range(start, end):
                if literal and self.inner_open[j] != start:
                    continue
                if self.text(j) != "(" or self.kind(j + 1) not in ("str", "raw"):
                    continue
                stop = self.pairs.get(j)
                if stop is None or stop >= end or self.text(j + 2) != ",":
                    continue
                parts = self._split_top_level(j + 1, stop)
                if not parts[-1]:
                    parts.pop()
                if len(parts) != 2 or not parts[1]:
                    continue
                key = string_value(self.text(j + 1))
                self._record_env_kv(name_idx, key, parts[1], events)
                if self.inner_open[j] == start and not self.text(j + 1).startswith("b") and "\\" not in key:
                    known.add(j)
            if literal:
                elements = self._split_top_level(start + 1, end - 1)
                if not elements[-1]:
                    elements.pop()
                literal = all(e and e[0] in known and self.pairs[e[0]] == e[-1] for e in elements)
            if not literal:
                events.append((name_idx, "bulk_envs", None))

    @staticmethod
    def _string_literals(tokens: Sequence[Token], idxs) -> List[str]:
        return [string_value(tokens[j][3]) for j in idxs if tokens[j][0] in ("str", "raw")]

    def projected_path(self, target, pattern, expr, seen, depth=0):
        """Follow one field of a literal destructuring, never its siblings."""
        if not expr or not pattern or depth > 12:
            return "unknown"
        text = self.text
        while pattern and text(pattern[0]) in ("&", "ref", "mut"):
            pattern = pattern[1:]
        if pattern == [target]:
            return self.env_var_value(expr, seen, strict=True)
        if not pattern:
            return "unknown"
        if len(expr) == 1 and self.is_ident(expr[0]):
            name = strip_raw(text(expr[0]))
            alias = self._binding_for(name, expr[0])
            if alias and text(alias.idx + 1) != "mut" and not self._pattern_for(name, expr[0], alias):
                return self.projected_path(target, pattern, list(range(alias.expr_start, alias.expr_end)),
                                           seen, depth + 1)
            return "unknown"
        left = self.pairs.get(pattern[-1])
        right = self.pairs.get(expr[-1])
        if left is None or right is None or text(left) != text(right):
            return "unknown"
        if [text(j) for j in pattern if j < left] != [text(j) for j in expr if j < right]:
            return "unknown"
        fields = self._split_top_level(left + 1, pattern[-1])
        values = self._split_top_level(right + 1, expr[-1])
        for column, field in enumerate(fields):
            if target not in field:
                continue
            if text(left) == "{":
                label = next((text(j) for j in field if text(j) not in ("mut", "ref")), None)
                value = next((v for v in values if v and text(v[0]) == label), [])
                if len(field) > 1 and text(field[1]) == ":":
                    field = field[2:]
                if len(value) > 1 and text(value[1]) == ":":
                    value = value[2:]
            elif column < len(values) and not any(text(j) == ".." for j in pattern):
                value = values[column]
            else:
                return "unknown"
            return self.projected_path(target, field, value, seen, depth + 1)
        return "unknown"

    def pattern_path(self, pattern, use, seen):
        target, start, _, _, source = pattern
        if not source or target in seen or len(seen) >= 48:
            return "unknown"
        first, split, rhs, stop = source
        # A successful let-else unwraps a newly allocated private directory.
        if ([self.text(j) for j in range(first, split)] == ["Ok", "(", self.text(target), ")"]
                and [self.text(j) for j in range(rhs, rhs + 6)] == ["tempfile", "::", "tempdir", "(", ")", "else"]):
            return "private"
        seen = seen | {target}
        initial = self.projected_path(target, list(range(first, split)), list(range(rhs, stop)), seen)
        name = strip_raw(self.text(target))
        if self.text(target - 1) != "mut" and name not in self.deref_targets:
            return initial
        return self.path_writes(name, start, pattern[2], use, initial, seen, pattern=pattern)

    def path_binding(self, binding, use, seen, strict):
        if binding.idx in seen or len(seen) >= 48:
            return "unknown"
        seen = seen | {binding.idx}
        deferred = binding.expr_start == binding.expr_end
        initial = "unknown" if deferred else self.env_var_value(range(binding.expr_start, binding.expr_end), seen, strict)
        # Even an immutable name may hold a writable reference.
        if not deferred and binding.name not in self.deref_targets and self.text(binding.idx + 1) != "mut":
            return initial
        end = self.pairs.get(binding.block_open, len(self.tokens))
        return self.path_writes(binding.name, binding.expr_end + 1, end, use, initial, seen, binding=binding)

    def projected_path_field(self, binding, use):
        """Distinguish a mutable aggregate from its owned PathBuf field."""
        text = self.text
        if not binding or text(use + 1) != "." or text(use + 3) == "(":
            return None
        start = binding.expr_start
        if [text(i) for i in range(start + 1, binding.expr_end)] != ["::", "new", "(", ")"]:
            return None
        owner, field = text(start), text(use + 2)
        bodies = [i + 2 for i, tok in enumerate(self.tokens)
                  if tok[3] == "struct" and text(i + 1) == owner and text(i + 2) == "{"]
        if len(bodies) != 1 or bodies[0] not in self.pairs:
            return None
        fields = {}
        for item in self._split_top_level(bodies[0] + 1, self.pairs[bodies[0]]):
            if len(item) >= 3 and text(item[1]) == ":":
                fields[text(item[0])] = "".join(text(j) for j in item[2:])
        if fields.get(field) in ("PathBuf", "std::path::PathBuf"):
            return owner, field, fields
        return None

    def shared_receiver(self, owner, method):
        candidates = []
        for fn in self.fn_by_name.get(method, ()):
            block = self.enc_block[fn.idx]
            if self.text(block - 2) == "impl" and self.text(block - 1) == owner:
                candidates.append(fn.idx)
        if len(candidates) != 1:
            return False
        i = candidates[0]
        return ([self.text(j) for j in range(i + 2, i + 5)] == ["(", "&", "self"]
                and self.text(i + 5) in (",", ")"))

    def readonly_path_use(self, i, projection=None):
        text = self.text
        if projection and text(i + 1) == ".":
            owner, field, fields = projection
            member = text(i + 2)
            if text(i + 3) == "(":
                return self.shared_receiver(owner, member)
            if member != field:
                return member in fields  # distinct owned struct fields
            # Apply the same allowlist to the selected field itself.
            if text(i + 3) != ".":
                return text(i - 1) == "&" and text(i + 3) in (",", ")", ";")
            i += 2
        if text(i + 1) == ".":
            method = text(i + 2)
            close = self.pairs.get(i + 3)
            if text(i + 3) != "(" or close is None:
                return False
            if method == "join":
                if self.kind(i + 4) not in ("str", "raw") or close != i + 5:
                    return False
                part = string_value(text(i + 4))
                return bool(part and not re.match(r"[/\\]|[a-zA-Z]:", part)
                            and ".." not in re.split(r"[/\\]", part))
            return close == i + 4 and method in (
                "path", "as_path", "to_path_buf", "clone", "display", "to_str",
                "to_string_lossy", "as_os_str", "as_ref", "into",
            )
        if text(i - 1) == "&":
            return True
        opener = self.inner_open[i]
        if text(i - 1) not in ("(", "[", "{", ",") or text(i + 1) not in (")", "]", "}", ","):
            return False
        if text(opener - 1) == "!":
            return text(opener - 2).startswith("assert")
        return text(opener) == "(" and (
            (text(opener - 2) == "." and text(opener - 1) in ("env", "current_dir"))
            or text(opener - 1).startswith("assert")
        )

    def path_writes(self, name, start, end, use, initial, seen, binding=None, pattern=None):
        # Replay only writes to this binding. Branch joins and loop back edges
        # use the same control flow as command execution.
        flow = PathFlow(self, use)
        projection = self.projected_path_field(binding, use)
        for j in range(start, end):
            if j in self.declarations or not self.is_ident(j, name) or self.text(j - 1) in (".", "::"):
                continue
            local = self._binding_for(name, j)
            if binding and local is not binding:
                continue
            if self._pattern_for(name, j, local) != pattern or j in self.pattern_declarations:
                continue
            if self.text(j + 1) == "=" and self.text(j - 1) in (";", "{", "}"):
                stop = flow.expression_end(j + 2, end)
                if self.text(stop) == ";":
                    flow.writes[j] = self.env_var_value(range(j + 2, stop), seen, strict=True)
                    continue
            if not self.readonly_path_use(j, projection):
                if j == use:
                    return "unknown"
                flow.writes[j] = "unknown"
        if not flow.writes:
            return initial
        flow.walk(start, end, {State(home=initial)})
        return next(iter(flow.values)) if len(flow.values) == 1 else "unknown"

    def env_var_value(self, idxs, seen=frozenset(), strict=False) -> str:
        """Follow path provenance through aliases, references and conversions."""
        idxs = list(idxs)
        if not idxs:
            return "empty"
        # A fresh TempDir owns its new directory. The parent passed to
        # tempfile::Builder::tempdir_in is not the resulting profile path.
        if [self.text(i) for i in idxs[:5]] == ["tempfile", "::", "Builder", "::", "new"]:
            for i in idxs:
                if (self.text(i) == "tempdir_in" and self.text(i - 1) == "."
                        and self.inner_open[i] == self.inner_open[idxs[0]] and i + 1 in self.pairs):
                    idxs = [j for j in idxs if not (i + 1 < j < self.pairs[i + 1])]
                    break
        # The GC-14 helper creates a private identity for the supplied repo.
        if [self.text(i) for i in idxs[:6]] == ["crate", "::", "command", "::", "test_home_dir", "("]:
            close = self.pairs.get(idxs[5])
            if close is not None:
                idxs = [j for j in idxs if not (idxs[5] < j < close)]
        values = set()
        for i in idxs:
            if not self.is_ident(i):
                continue
            if self.system_temp_producer(i):
                values.add("system_temp")
            if self.text(i - 1) == ".":
                continue
            if self.text(i) in ("var", "var_os", "vars", "vars_os") and self.text(i + 1) == "(":
                return "inherited"
            if self.text(i - 1) == "::" or self.text(i + 1) == "::":
                continue
            name = strip_raw(self.text(i))
            binding = self._binding_for(name, i)
            pattern = self._pattern_for(name, i, binding)
            if pattern:
                values.add(self.pattern_path(pattern, i, seen))
            elif binding:
                values.add(self.path_binding(binding, i, seen, strict))
            elif strict and self.text(i + 1) != "(" and name not in ("mut", "home", "tmp"):
                fn = self.enclosing_fn(i)
                if not fn or not any(p == name and t in ("Path", "PathBuf", "TempDir") for p, t in fn.params):
                    values.add("unknown")
        literals = self._string_literals(self.tokens, idxs)
        for literal in literals:
            if re.match(r"(?i)^[a-z]:/users/public(?:/|$)", literal.replace("\\", "/")):
                values.add("shared_profile")
            elif is_system_temp(literal):
                values.add("system_temp")
            elif not literal.strip():
                values.add("empty")
        for reason in ("inherited", "shared_profile", "system_temp", "unknown", "empty"):
            if reason in values:
                return reason
        # A new opaque producer cannot establish that a reassignment is safe.
        if strict:
            for i in idxs:
                if not self.is_ident(i) or self.text(i + 1) != "(":
                    continue
                if self.text(i - 1) == "." and self.text(i) in (
                    "path", "as_path", "to_path_buf", "clone", "to_owned", "into", "join",
                    "to_string", "as_os_str", "to_os_string", "unwrap", "expect",
                ):
                    continue
                if self.text(i - 1) == "::" and (
                    (self.text(i) in ("from", "new") and self.text(i - 2) in ("Path", "PathBuf", "OsString", "String", "TempDir"))
                    or (self.text(i) == "tempdir" and self.text(i - 2) == "tempfile")
                ):
                    continue
                return "unknown"
        return "private" if literals or self._has_ident(idxs) else "unknown"

    def system_temp_producer(self, i):
        # Function values carry the same provenance as calls, including
        # through module aliases, glob imports and local callable bindings.
        name = strip_raw(self.text(i))
        if name == "temp_dir":
            return self.text(i - 1) == "::" or name not in self.fn_by_name
        if self.temp_imports is None:
            self.temp_imports = set()
            for j, token in enumerate(self.tokens):
                if token[3] != "use":
                    continue
                for path in self.import_paths(j + 1, self.statement_end(j + 1, len(self.tokens)), aliases=True):
                    original, _, alias = path.partition(" as ")
                    if original.split("::")[-1] == "temp_dir":
                        self.temp_imports.add(alias or "temp_dir")
        return name in self.temp_imports

    def _has_ident(self, idxs) -> bool:
        return any(self.tokens[j][0] in ("ident", "rawident") and strip_raw(self.tokens[j][3]) not in ("&", "mut") for j in idxs)


def is_system_temp(value: str) -> bool:
    value = value.strip()
    if value == "":
        return False
    for root in SYSTEM_TEMP_ROOTS:
        if value == root or value.startswith(root + "/") or value.startswith(root + "\\") or value.startswith(root + "\\"):
            return True
    return False


CONFIG_BITS = {
    "XDG_CONFIG_HOME": 1,
    "LIBRA_CONFIG_GLOBAL_DB": 2,
    "LIBRA_CONFIG_SYSTEM_DB": 4,
}


TRACKED_KEYS = {"HOME", "USERPROFILE", "LIBRA_TEST", "LIBRA_TEST_HOME", *CONFIG_BITS}


class State(NamedTuple):
    home: str = "ambient"
    userprofile: str = "ambient"
    # Provenance for auditing non-Libra commands, never proof of isolation.
    clear_idx: Optional[int] = None
    test_home: str = "unset"
    libra_test_ok: bool = False
    config_mask: int = 0
    windows: bool = False


States = Set[State]
SAFE_PROFILES = ("cleared", "env_remove", "empty")
OMITTED_HOME = ("cleared", "env_remove_home", "empty")


def _state_safe(st: State, *, windows_only: bool = False) -> bool:
    if st.home == "private":
        return True
    if windows_only and st.windows and st.home in OMITTED_HOME and st.userprofile == "private" and st.config_mask == 7:
        return True
    return (
        st.home in OMITTED_HOME
        and st.userprofile in SAFE_PROFILES
        and st.libra_test_ok
        and st.test_home == "private"
        and st.config_mask == 7
    )


class Flow:
    """Forward may-analysis. A launch is safe only if every reaching state is safe."""

    def __init__(self, model: FileModel, events, visiting: Set[int], *, windows_only: bool = False):
        self.model = model
        self.visiting = visiting
        self.windows_only = windows_only
        self.events = {}
        for idx, kind, payload in events:
            self.events.setdefault(idx, []).append((kind, payload))
        self.executions: Dict[int, States] = {}
        self.exits: States = set()
        self.delegated = False
        self.calls = {}

    def isolates(self) -> bool:
        return bool(self.exits) and all(
            _state_safe(st, windows_only=self.windows_only)
            for states in [self.exits, *self.executions.values()]
            for st in states
        )

    def execute(self, idx: int, states: States) -> None:
        self.executions.setdefault(idx, set()).update(states)

    def delegate(self, call: Delegation, states: States) -> States:
        # Prefer inspectable bodies even when a local name resembles a trusted helper.
        results = set()
        for fn in self.model.fn_by_name.get(call.simple, []):
            pos = call.argpos + int(call.method_call and bool(fn.params) and fn.params[0][1] == "self")
            if fn.body_open < 0 or pos >= len(fn.params):
                continue
            param, typ = fn.params[pos]
            if typ not in COMMAND_TYPES:
                continue
            if fn.idx in self.visiting:
                self.execute(call.idx, states)
                results.update(states)
                continue
            child = evaluate_events(self.model, self.model.parameter_events(fn, param),
                                    fn.body_open + 1, fn.body_close, self.visiting | {fn.idx}, states,
                                    windows_only=self.windows_only)
            for idx, reaching in child.executions.items():
                self.execute(idx, reaching)
            results.update(child.exits)
            self.delegated |= child.isolates()
        if results:
            return results
        if call.path[:1] == ["gc14"] or any(
            call.simple == name or call.simple.startswith(name + "_") for name in APPROVED_HELPERS
        ):
            self.delegated = True
            return {st._replace(home="private", userprofile="private") for st in states}
        if (tuple(call.path), call.simple, call.argpos) in self.model.neutral_calls:
            return states
        # Without a local definition we cannot rule out a launch at this call.
        self.execute(call.idx, states)
        return states

    def top_level(self, start: int, end: int):
        """Yield tokens at this depth, skipping paired contents."""
        i = start
        while i < end:
            yield i
            i = max(i, self.model.pairs.get(i, i)) + 1

    def body_open(self, i, end):
        # Braces in a struct pattern precede the condition or iterator.
        text = self.model.text
        if text(i) == "for" or text(i + 1) == "let":
            separator = "in" if text(i) == "for" else "="
            i = next((j for j in self.top_level(i + 1, end) if text(j) == separator), end)
        pairs = self.model.pairs
        j = i + 1
        while j < end:
            token = text(j)
            if token in (";", "=>"):
                return end
            if token in ("if", "match", "loop", "while", "for"):
                # Consume the entire initializer, including every else-if arm.
                nested = self.body_open(j, end)
                if nested >= end or nested not in pairs:
                    return end
                j = pairs[nested] + 1
                if token == "if" and text(j) == "else":
                    j += 1
                    if text(j) == "if":
                        continue
                    if text(j) != "{" or j not in pairs:
                        return end
                    j = pairs[j] + 1
                continue
            if token == "{":
                if text(j - 1) == ":":
                    return end  # unresolved labeled block
                if text(i) in ("unsafe", "async", "const") or text(j - 1) not in (
                        "=", "in", "if", "while", "match", "&&", "||",
                        "unsafe", "async", "move", "const", "!"):
                    return j
            j = max(j, pairs.get(j, j)) + 1
        return end

    def expression_end(self, start: int, end: int) -> int:
        # A closure parameter list may itself contain top-level commas.
        text = self.model.text
        i = start
        while i < end and text(i) in ("async", "static", "move"):
            i += 1
        if i < end and text(i) in ("|", "||"):
            span = self.closure_span(i, start, end)
            if span is not None:
                return span[2]
        return next((j for j in self.top_level(start, end)
                     if text(j) in (";", ",", ")", "]", "}")), end)

    def arm_ranges(self, start: int, end: int):
        text = self.model.text
        i = start
        while i < end:
            arrow = next((j for j in self.top_level(i, end) if text(j) == "=>"), None)
            if arrow is None:
                break
            pattern = i
            first = arrow + 1
            # Rust permits omission of the comma after a block arm.
            if text(first) in ("{", "if", "match", "while", "loop", "for", "unsafe", "async", "const"):
                body = first if text(first) == "{" else self.body_open(first, end)
                i = self.model.pairs.get(body, end - 1) + 1 if body < end else end
                while text(i) == "else" and i < end:
                    body = i + 1 if text(i + 1) == "{" else self.body_open(i + 1, end)
                    i = self.model.pairs.get(body, end - 1) + 1 if body < end else end
            else:
                i = self.expression_end(first, end)
            yield pattern, arrow, i
            i += int(text(i) == ",")

    def match_arms(self, start: int, end: int, states: States, loop) -> States:
        joined = set()
        for pattern, arrow, stop in self.arm_ranges(start, end):
            entry = self.walk(pattern, arrow, states, loop)
            joined.update(self.walk(arrow + 1, stop, entry, loop))
        return joined

    def conditional(self, body: int, end: int, states: States, loop) -> Tuple[int, States]:
        """Only the untaken paths enter the next else-if condition."""
        joined = set()
        text = self.model.text
        while True:
            close = self.model.pairs[body]
            joined.update(self.walk(body + 1, close, states, loop))
            if text(close + 1) != "else":
                return close + 1, joined | states
            other = close + 2
            if text(other) == "{" and other in self.model.pairs:
                close = self.model.pairs[other]
                return close + 1, joined | self.walk(other + 1, close, states, loop)
            body = self.body_open(other, end)
            if body >= end or body not in self.model.pairs:
                return other, joined | states
            states = self.walk(other + 1, body, states, loop)

    def closure_span(self, i: int, start: int, end: int) -> Optional[Tuple[int, int, int]]:
        """Return the body bounds and resume position, excluding binary OR."""
        text = self.model.text
        prefix = i
        while prefix > start and text(prefix - 1) in ("move", "async", "static"):
            prefix -= 1
        if prefix > start and text(prefix - 1) not in (
            "=", "(", "[", "{", ",", ";", "return", "=>", ":", "..", "..=", "?", "!"
        ):
            return None
        if prefix > start and text(prefix - 1) == "?" and (
            self.model.is_ident(prefix - 2) or text(prefix - 2) in (")", "]", "}", "?")
        ):
            return None  # postfix try operator on the left operand
        body = i + 1
        if text(i) == "|":
            pipe = next((j for j in self.top_level(body, end)
                         if text(j) in ("|", "||", ";", "=>", ")", "]", "}")), end)
            if pipe == end or text(pipe) != "|":
                return None
            body = pipe + 1
        if text(body) == "->":
            body = next((j for j in self.top_level(body + 1, end) if text(j) == "{"), end)
        if body >= end:
            return None
        if text(body) == "{":
            close = self.model.pairs.get(body, end)
            return (body + 1, close, close + 1) if close < end else None
        stop = self.expression_end(body, end)
        return (body, stop, stop) if body < stop else None

    def repeat(self, start: int, end: int, states: States, closure: bool) -> States:
        # Include zero iterations and feed the back edge into every execution
        # until no new state reaches the loop header.
        breaks, continues = set(), set()
        header = states.copy()
        while True:
            returns = self.exits
            if closure:
                self.exits = set()
            tail = self.walk(start, end, header, (breaks, continues))
            if closure:
                tail = tail | self.exits
                self.exits = returns
            updated = header | tail | continues
            if updated == header:
                return header | breaks
            header = updated

    def run_body(self, start, end, states):
        # Returns and ? inside a closure/future return to its caller.
        outer = self.exits
        self.exits = set()
        tail = self.walk(start, end, states) | self.exits
        self.exits = outer
        return tail

    def polled(self, start, stop):
        text = self.model.text
        return (text(stop) == "." and text(stop + 1) == "await") or (
            text(start - 2) == "block_on" and text(start - 1) == "("
            and self.model.pairs.get(start - 1) == stop + int(text(stop) == ",")
        )

    def bind_body(self, start, body, stop, resume, future):
        """Only replay a local initializer when all uses are direct calls or polls."""
        m = self.model
        binding = next((b for b in m.lets if b.expr_start == start and b.expr_end == resume), None)
        if binding is None or binding.name == "_":
            return False
        calls = []
        for j in range(resume + 1, m.pairs.get(binding.block_open, resume)):
            if not m.is_ident(j, binding.name) or m.text(j - 1) in (".", "::"):
                continue
            if m._binding_for(binding.name, j) is not binding:
                continue
            if future:
                if m.text(j - 2) == "drop" and m.text(j - 1) == "(" and m.text(j + 1) == ")":
                    continue
                if not self.polled(j, j + 1):
                    return False
                calls.append(j)
            elif m.text(j + 1) == "(" and j + 1 in m.pairs:
                calls.append(m.pairs[j + 1])
            else:
                return False
        for j in calls:
            self.calls[j] = (body, stop)
        # An unused local future cannot be polled. Unused closures are
        # still inspected for embedded launches under the existing audit.
        return future or bool(calls)

    def step(self, i, states):
        for kind, value in self.events.get(i, ()):
            skipped = set()
            if kind == "optional":
                kind, value = value
                skipped.update(states)
            if kind == "windows":
                kind, value = value
                skipped.update(st for st in states if not st.windows)
                states = {st for st in states if st.windows}
            if kind == "exec":
                self.execute(i, states)
            elif kind == "delegate":
                states = self.delegate(value, states)
            elif kind == "env_clear":
                states = {State("cleared", "cleared", i, windows=st.windows) for st in states}
            elif kind in ("bulk_envs", "dynamic_key"):
                states = {State(kind, kind, st.clear_idx, windows=st.windows) for st in states}
            elif kind == "userprofile":
                states = {st._replace(userprofile=value) for st in states}
            elif kind in ("libra_test", "env_remove_test"):
                states = {st._replace(libra_test_ok=bool(value)) for st in states}
            elif kind in ("libra_test_home", "env_remove_test_home"):
                states = {st._replace(test_home=value or "unset") for st in states}
            elif kind in ("libra_cfg", "env_remove_cfg"):
                bit, ok = value if kind == "libra_cfg" else (value, False)
                states = {st._replace(config_mask=st.config_mask | bit if ok else st.config_mask & ~bit)
                          for st in states}
            elif kind == "approved":
                self.delegated = True
                states = {st._replace(home="private", userprofile="private") for st in states}
            else:
                states = {st._replace(home=value if kind == "home" else kind) for st in states}
            states |= skipped

        return states

    def walk(self, start: int, end: int, states: States, loop=None) -> States:
        text = self.model.text
        pairs = self.model.pairs
        i = start
        while i < end and states:
            # A nested function item runs only through a call. Its returns
            # and same-named parameters must not affect the enclosing path.
            if i in self.model.fn_ends:
                i = self.model.fn_ends[i] + 1
                continue
            token = text(i)
            states = self.step(i, states)

            if i in self.calls:
                states = self.run_body(*self.calls[i], states)
            if token == "async":
                body = i + 1 + int(text(i + 1) == "move")
                if text(body) == "{" and body in pairs:
                    stop = pairs[body]
                    if self.polled(i, stop + 1):
                        states = self.run_body(body + 1, stop, states)
                    elif not self.bind_body(i, body + 1, stop, stop + 1, True):
                        # An escaping future may be polled, but setup is not guaranteed.
                        states = states | self.run_body(body + 1, stop, states)
                    i = stop + 1
                    continue
            if token in ("|", "||"):
                span = self.closure_span(i, start, end)
                if span is not None:
                    prefix = i - int(text(i - 1) == "move")
                    body, stop, i = span
                    if not self.bind_body(prefix, body, stop, i, False):
                        states = self.repeat(body, stop, states, True)
                    continue
            if token in ("&&", "||"):
                stop = self.expression_end(i + 1, end)
                states = states | self.walk(i + 1, stop, states, loop)
                i = stop
                continue
            if token in ("return", "break", "continue") and (token == "return" or loop):
                stop = self.expression_end(i + 1, end)
                target = self.exits if token == "return" else loop[int(token == "continue")]
                target.update(self.walk(i + 1, stop, states, loop))
                return set()
            if token == "?":
                self.exits.update(states)
            if token in ("if", "match", "while", "for", "loop"):
                body = self.body_open(i, end)
                if body < end and body in pairs and pairs[body] < end:
                    close = pairs[body]
                    if token == "while":
                        # A later iteration can execute in the condition itself.
                        states = self.repeat(i + 1, close + 1, states, False)
                        i = close + 1
                        continue
                    states = self.walk(i + 1, body, states, loop)
                    if token == "if":
                        i, states = self.conditional(body, end, states, loop)
                        continue
                    elif token == "match":
                        states = self.match_arms(body + 1, close, states, loop)
                    else:
                        states = self.repeat(body + 1, close, states, False)
                    i = close + 1
                    continue
            # Ordinary if/else chains are consumed by conditional(). A
            # let-else failure diverges, while success skips its block.
            if token == "else" and text(i + 1) == "{" and i + 1 in pairs:
                close = pairs[i + 1]
                self.walk(i + 2, close, states, loop)
                i = close + 1
                continue
            if token == "{" and i in pairs and pairs[i] < end:
                states = self.walk(i + 1, pairs[i], states, loop)
                i = pairs[i] + 1
                continue
            i += 1
        return states


class PathFlow(Flow):
    """Collect the possible classifications reaching one path use."""

    def __init__(self, model, use):
        super().__init__(model, (), set())
        self.use = use
        self.writes = {}
        self.values = set()

    def step(self, i, states):
        if i == self.use:
            self.values.update(st.home for st in states)
        if i in self.writes:
            return {State(home=self.writes[i])}
        return states


def evaluate_events(model: FileModel, events, start: int, end: int, visiting: Set[int],
                    initial: Optional[States] = None, *, windows_only: bool = False) -> Flow:
    flow = Flow(model, events, visiting, windows_only=windows_only)
    flow.exits.update(flow.walk(start, end, initial if initial is not None else {State(), State(windows=True)}))
    return flow


# --------------------------------------------------------------------------- #
# Per-file audit
# --------------------------------------------------------------------------- #


def collect_sites(model: FileModel) -> List[Site]:
    tokens = model.tokens
    sites: List[Site] = []
    n = len(tokens)
    for i, tok in enumerate(tokens):
        if tok[0] != "ident":
            continue
        name = strip_raw(tok[3])
        # ``gc14::repo_command(...)`` and friends launch Libra through the shared identity.
        if model.text(i + 1) != "::" or model.text(i + 3) != "(":
            continue
        method = strip_raw(model.text(i + 2))
        gc14 = name == "gc14" and method in GC14_LAUNCHERS
        if not gc14 and (method != "new" or (name not in COMMAND_TYPES and not name.endswith("Command"))):
            continue
        open_paren = i + 3
        close = model.pairs.get(open_paren)
        if close is None:
            continue
        program = model._split_top_level(open_paren + 1, close)[0]
        program_text = " ".join(model.src[tokens[program[0]][1] : tokens[program[-1]][2]].split()) if program else ""
        binding = None
        for let in model.lets:
            if let.expr_start <= i <= let.expr_end and (binding is None or let.expr_start > binding.expr_start):
                # Only ``let cmd = Command::new(..)`` binds the command itself; when the
                # site is nested in a call (``let out = run(&mut Command::new(..))``) the
                # command is a fluent argument, not the value of the binding.
                prefix = range(let.expr_start, i)
                if let.name == "_" or any(model.text(j) not in ("&", "mut", "::") and model.kind(j) != "ident" for j in prefix):
                    continue
                binding = let
        if gc14:
            program_text = f"gc14::{method}(..)"
            if method not in ("repo_command", "command"):
                binding = None
        site = Site(i, program_text, binding, close, gc14)
        site.is_libra = gc14 or model.resolve_program(program) or model.libra_parameter_program(i, program)
        sites.append(site)
    return sites


def gather_evidence(model: FileModel, site: Site) -> None:
    """Attach the evidence that belongs to ``site`` alone."""
    events: List[Tuple[int, str, object]] = []

    if site.is_gc14:
        events.append((site.idx, "approved", None))
    site.chain_end = model.chain_methods(site.chain_end, events)
    if site.binding is None:
        model.argument(site.idx, site.chain_end, events)
    elif not any(kind == "exec" for _, kind, _ in events):
        binding = site.binding
        name = binding.name
        region_end = model.pairs.get(binding.block_open, len(model.tokens) - 1) if binding.block_open != -1 else len(model.tokens) - 1
        owner_fn = model.enclosing_fn(binding.idx)
        for k in range(binding.expr_end + 1, region_end):
            if not model.is_ident(k, name):
                continue
            if model.text(k - 1) in (".", "::") or model.text(k + 1) == "::":
                continue
            owner = model._binding_for(name, k)
            if owner is not binding or model.enclosing_fn(k) is not owner_fn:
                continue
            model._collect_usage(k, events)
    site.events = events


def neutral_parameters(src: str) -> Set[Tuple[str, int]]:
    """Recognize parent-module setup functions without trusting helper names.

    Only accept unused parameters or direct env writes with no tracked effects.
    Passing the parameter onward, chaining, or executing defeats this proof.
    """
    model = FileModel(src, lex(src))
    result = set()
    for fn in model.fns:
        if fn.body_open < 0 or model.enc_block[fn.idx] != -1 or len(model.fn_by_name[fn.name]) != 1:
            continue
        for pos, (name, typ) in enumerate(fn.params):
            if typ not in COMMAND_TYPES or model.parameter_events(fn, name):
                continue
            for i in range(fn.body_open + 1, fn.body_close):
                if not model.is_ident(i, name):
                    continue
                if model.text(i - 1) == "=" and model.text(i - 2) == "_" and model.text(i + 1) == ";":
                    continue
                if (model.text(i + 1) == "." and model.text(i + 2) == "env"
                        and i + 3 in model.pairs and model.text(model.pairs[i + 3] + 1) == ";"):
                    continue
                break
            else:
                result.add((fn.name, pos))
    return result


def _file_is_windows_only(model: FileModel) -> bool:
    """Return True only for an exact crate-level ``#![cfg(windows)]`` attribute."""
    target = ("#", "!", "[", "cfg", "(", "windows", ")", "]")
    tokens = model.tokens
    limit = len(tokens) - len(target) + 1
    for i in range(max(0, limit)):
        if model.enc_block[i] != -1 or model.inner_open[i] != -1:
            continue
        if (
            all(model.enc_block[i + offset] == -1 for offset in range(len(target)))
            and all(model.inner_open[i + offset] == -1 for offset in range(3))
            and all(tokens[i + offset][0] in ("punct", "ident", "rawident") for offset in range(len(target)))
            and tuple(tokens[i + offset][3] for offset in range(len(target))) == target
        ):
            return True
    return False


def audit_source(rel: str, src: str, parent_helpers=()) -> Tuple[List[str], Dict[str, int]]:
    """Audit one Rust source text; ``rel`` prefixes findings."""
    tokens = lex(src)
    model = FileModel(src, tokens)
    windows_only = _file_is_windows_only(model)
    initial_states: Optional[States] = {State(windows=True)} if windows_only else None
    for name, pos in parent_helpers:
        model.neutral_calls.add((("super",), name, pos))
        model.neutral_calls.add((("crate", *Path(rel).parts[1:-1]), name, pos))
    findings: List[str] = []
    stats = {"entries": 0, "libra_launches_checked": 0, "env_clear_sites_checked": 0, "helper_delegations": 0}
    sites = collect_sites(model)
    handled_env_clear: Set[int] = set()
    reported = set()

    def check(events, start, end, origin, program, where, libra):
        clears = {idx for idx, kind, _ in events if kind == "env_clear"}
        handled_env_clear.update(clears)
        flow = evaluate_events(
            model,
            events,
            start,
            end,
            set(),
            initial=initial_states,
            windows_only=windows_only,
        )
        stats["entries"] += 1
        stats["libra_launches_checked"] += int(libra)
        stats["env_clear_sites_checked"] += int(bool(clears))
        stats["helper_delegations"] += int(flow.delegated)
        for point, states in (flow.executions or {None: flow.exits}).items():
            unsafe = [
                st for st in states
                if not _state_safe(st, windows_only=windows_only) and (libra or st.clear_idx is not None)
            ]
            if not unsafe:
                continue
            bad = min(unsafe, key=lambda st: (st.clear_idx is None, st.home, st.clear_idx, st.userprofile))
            reason, clear = bad.home, bad.clear_idx
            idx = point if point is not None else (clear if clear is not None else origin)
            if idx in reported:
                continue
            reported.add(idx)
            if clear is not None:
                message = "env_clear() without a private HOME"
                if reason == "system_temp":
                    message = f"env_clear() HOME points at a system temp root ({SYSTEM_TEMP_ROOTS})"
                elif reason == "inherited":
                    message = "env_clear() HOME is copied from the ambient environment"
                message += where
            else:
                message = f"direct Libra launch Command::new({program})"
                if reason == "system_temp":
                    message += f" with HOME at a system temp root ({SYSTEM_TEMP_ROOTS})"
                elif reason == "inherited":
                    message += " with HOME copied from the ambient environment"
                else:
                    message += " without a private HOME"
                    if reason == "ambient":
                        message += " (inherits the ambient environment)"
            if reason == "shared_profile":
                message += " (shared Windows Public profile)"
            if reason == "env_remove_home":
                message += ' after env_remove("HOME")'
            if reason == "dynamic_key":
                message += " after dynamic environment key; set private HOME afterward"
            if reason == "bulk_envs" or (reason in OMITTED_HOME and bad.userprofile == "bulk_envs"):
                message += " after dynamic .envs(...) restoration; set private HOME afterward"
            if reason in OMITTED_HOME and bad.userprofile not in SAFE_PROFILES:
                message += f"; unsafe USERPROFILE ({bad.userprofile}) can override LIBRA_TEST_HOME; remove it or set it to empty"
            findings.append(f"{rel}:{model.line_of_token(idx)}: {message}")

    for site in sites:
        gather_evidence(model, site)
        end = site.chain_end + 1
        where = ""
        if site.binding:
            binding = site.binding
            end = model.pairs.get(binding.block_open, len(tokens))
            end = next((let.idx for let in model.lets if let.idx > binding.idx
                        and let.name == binding.name and let.block_open == binding.block_open), end)
            where = f" (command `{binding.name}` bound from line {model.line_of_token(binding.idx)})"
        program = site.program_text or "<expression>"
        check(site.events, site.idx, end, site.idx, program[:57] + "..." if len(program) > 60 else program,
              where, site.is_libra)

    # Catch parameter-receiver and non-Command-literal `.env_clear()` sites not anchored to `Command::new`.
    for k, tok in enumerate(tokens):
        if k in handled_env_clear or tok[0] not in ("ident", "rawident") or strip_raw(tok[3]) != "env_clear":
            continue
        if model.text(k - 1) != "." or model.text(k + 1) != "(":
            continue
        events: List[Tuple[int, str, object]] = []
        fn = model.enclosing_fn(k)
        recv_idx = k - 2
        # Recover the receiver even for cmd.arg(...).env_clear().
        while model.text(recv_idx) == ")" and recv_idx in model.pairs:
            opener = model.pairs[recv_idx]
            if model.text(opener - 2) != ".":
                break
            recv_idx = opener - 3
        where = ""
        pname: Optional[str] = None
        if (
            fn is not None
            and recv_idx >= 0
            and tokens[recv_idx][0] in ("ident", "rawident")
            and model.text(recv_idx - 1) not in (".", "::")
        ):
            cand = strip_raw(tokens[recv_idx][3])
            binding = model._binding_for(cand, recv_idx)
            if any(pn == cand for pn, _ in fn.params) and (binding is None or binding.idx <= fn.body_open):
                pname = cand
        if fn is not None and pname is not None:
            events = model.parameter_events(fn, pname)
            start, end = fn.body_open + 1, fn.body_close
            where = f" (parameter `{pname}` of fn `{fn.name}`)"
        else:
            start = max(0, k - 2)
            end = model.chain_methods(start, events) + 1
        if not any(idx == k and kind == "env_clear" for idx, kind, _ in events):
            events.append((k, "env_clear", None))
        check(events, start, end, k, "", where, False)
    findings.sort(key=lambda f: int(f.split(":", 2)[1]))
    return findings, stats


def iter_rust_files(scan_root: Path) -> Iterable[Path]:
    for dirpath, dirnames, filenames in os.walk(str(scan_root), followlinks=False):
        dirnames[:] = sorted(d for d in dirnames if d not in SKIP_PARTS and not os.path.islink(os.path.join(dirpath, d)))
        for filename in sorted(filenames):
            if not filename.endswith(".rs"):
                continue
            path = Path(dirpath) / filename
            if path.is_symlink() or not path.is_file():
                continue
            yield path


def audit_launchers(scan_root: Path) -> Tuple[List[str], Dict[str, int]]:
    """Audit every Rust launcher under ``scan_root``.

    Returns ``(findings, stats)``.  ``findings`` are ``file:line: reason``
    strings (empty = clean).  ``stats`` has the integer keys ``entries``,
    ``libra_launches_checked``, ``env_clear_sites_checked`` and
    ``helper_delegations``.  When nothing was inspected the audit fails closed
    with a finding instead of returning a vacuous pass.
    """
    scan_root = Path(scan_root)
    if not scan_root.is_dir():
        raise RuntimeError(f"launcher scan root {scan_root} is not a directory")
    root_label = scan_root.name or str(scan_root)
    findings: List[str] = []
    total = {"entries": 0, "libra_launches_checked": 0, "env_clear_sites_checked": 0, "helper_delegations": 0}
    parent_helpers = {}
    for path in iter_rust_files(scan_root):
        rel = f"{root_label}/{path.relative_to(scan_root)}"
        try:
            src = path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            findings.append(f"{rel}:0: unreadable ({exc})")
            continue
        if "Command" not in src and "env_clear" not in src and "gc14::" not in src:
            continue
        try:
            parent = path.parent / "mod.rs"
            helpers = ()
            if path != parent and ("super::" in src or "crate::" in src):
                if parent not in parent_helpers:
                    parent_helpers[parent] = (neutral_parameters(parent.read_text(encoding="utf-8", errors="replace"))
                                              if not parent.is_symlink() and parent.is_file() else set())
                helpers = parent_helpers[parent]
            file_findings, file_stats = audit_source(rel, src, helpers)
        except Exception as exc:  # a crashing analysis is a finding, never a pass
            findings.append(f"{rel}:0: analysis error: {type(exc).__name__}: {exc}")
            continue
        findings.extend(file_findings)
        for key in total:
            total[key] += file_stats[key]
    if total["libra_launches_checked"] + total["env_clear_sites_checked"] == 0:
        findings.append(f"{root_label}:0: no Libra launch or env_clear() site was inspected under {scan_root}; an empty scan is not a pass")
    def sort_key(finding: str) -> Tuple[str, int]:
        parts = finding.split(":", 2)
        return (parts[0], int(parts[1]) if len(parts) == 3 and parts[1].isdigit() else 0)

    findings.sort(key=sort_key)
    return findings, total


def run(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(prog="gc14_launcher_audit.py", description="Per-command Rust launcher isolation audit (GC-14 P1-07).")
    parser.add_argument("scan_root", nargs="?", default=str(Path(__file__).resolve().parent), help="directory scanned for *.rs launchers (default: this script's directory)")
    parser.add_argument("--json", action="store_true", help="print a JSON report {scan_root, findings, stats, ok}")
    args = parser.parse_args(argv)
    try:
        findings, stats = audit_launchers(Path(args.scan_root))
    except RuntimeError as exc:
        print(f"input error: {exc}", file=sys.stderr)
        return EXIT_INPUT
    except OSError as exc:
        print(f"input error: {exc}", file=sys.stderr)
        return EXIT_INPUT
    ok = not findings
    if args.json:
        print(json.dumps({"scan_root": args.scan_root, "ok": ok, "findings": findings, "stats": stats}, sort_keys=True))
    else:
        for finding in findings:
            print(finding)
        print(
            f"{'PASS' if ok else 'FAIL'} launcher-audit scan={args.scan_root} entries={stats['entries']} "
            f"libra_launches={stats['libra_launches_checked']} env_clear_sites={stats['env_clear_sites_checked']} "
            f"helper_delegations={stats['helper_delegations']} findings={len(findings)}"
        )
    return EXIT_OK if ok else EXIT_FAILED


if __name__ == "__main__":
    sys.exit(run())
