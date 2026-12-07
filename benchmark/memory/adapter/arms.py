"""Production 4-arm retrieval providers: M0 (off), H0 (raw git), H1 (BM25), M1 (Libra Memory)."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import json
import math
import os
import re
import subprocess
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .config import ArmKind

_TOKEN_RE = re.compile(r"[a-z0-9_]+")


def tokenize_text(text: str) -> list[str]:
    return _TOKEN_RE.findall(text.lower())


class StaleProjectionError(RuntimeError):
    """Raised fail-closed when `libra memory` returns `LBR-MEMORY-001`."""

    def __init__(self, detail: str, error_code: str = "LBR-MEMORY-001") -> None:
        super().__init__(detail)
        self.error_code = error_code


@dataclass(frozen=True)
class DocumentUnit:
    """Shared sealed ancestor commit unit used by H1 BM25 and aligned with M1 Memory."""

    commit_oid: str
    subject: str
    body: str
    touched_paths: tuple[str, ...]
    committed_at_ms: int = 0

    def full_text(self) -> str:
        return "\n".join([self.subject, self.body, *self.touched_paths])


@dataclass(frozen=True)
class ArmQueryResult:
    arm: str
    operation: str
    available: bool
    hits: list[dict[str, Any]] = field(default_factory=list)
    error_code: str | None = None
    backend: str | None = None
    history_mounted: bool = True
    raw_envelope: dict[str, Any] | None = None


class M0ArmProvider:
    """Arm M0: Memory off, no history mount."""

    arm = ArmKind.M0

    def status(self) -> ArmQueryResult:
        return ArmQueryResult(
            arm=self.arm.value,
            operation="status",
            available=True,
            hits=[],
            history_mounted=False,
        )

    def recall(self, path: str, limit: int = 10) -> ArmQueryResult:
        return ArmQueryResult(
            arm=self.arm.value,
            operation="recall",
            available=True,
            hits=[],
            history_mounted=False,
        )

    def search(self, query: str, limit: int = 10) -> ArmQueryResult:
        return ArmQueryResult(
            arm=self.arm.value,
            operation="search",
            available=True,
            hits=[],
            history_mounted=False,
        )


class H0ArmProvider:
    """Arm H0: Read-only queries over a sealed ancestor Git repository."""

    arm = ArmKind.H0

    def __init__(
        self,
        history_git_dir: Path,
        *,
        allowed_commit_oids: set[str] | None = None,
        git_bin: str = "/usr/bin/git",
    ) -> None:
        self.history_git_dir = Path(history_git_dir)
        self.allowed_commit_oids = set(allowed_commit_oids) if allowed_commit_oids else None
        self.git_bin = git_bin

    def _run_git(self, args: list[str]) -> str:
        proc = subprocess.run(
            [self.git_bin, f"--git-dir={self.history_git_dir}", *args],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
        return proc.stdout

    def _filter_allowed(self, hits: list[dict[str, Any]]) -> list[dict[str, Any]]:
        if self.allowed_commit_oids is None:
            return hits
        return [h for h in hits if h["commit_oid"] in self.allowed_commit_oids]

    def recall(self, path: str, limit: int = 10) -> ArmQueryResult:
        raw = self._run_git(
            ["log", f"-n{limit}", "--format=%H%x1f%s%x1f%ct", "--", path]
        )
        hits: list[dict[str, Any]] = []
        for line in raw.splitlines():
            if not line.strip():
                continue
            oid, subject, ts = line.split("\x1f", 2)
            hits.append(
                {
                    "commit_oid": oid,
                    "subject": subject,
                    "committed_at_ms": int(ts) * 1000 if ts.isdigit() else 0,
                    "path": path,
                }
            )
        return ArmQueryResult(
            arm=self.arm.value,
            operation="recall",
            available=True,
            hits=self._filter_allowed(hits)[:limit],
            history_mounted=True,
        )

    def search(self, query: str, limit: int = 10) -> ArmQueryResult:
        raw = self._run_git(
            [
                "log",
                "--regexp-ignore-case",
                "--fixed-strings",
                f"--grep={query}",
                f"-n{limit}",
                "--format=%H%x1f%s%x1f%ct",
            ]
        )
        hits: list[dict[str, Any]] = []
        for line in raw.splitlines():
            if not line.strip():
                continue
            oid, subject, ts = line.split("\x1f", 2)
            hits.append(
                {
                    "commit_oid": oid,
                    "subject": subject,
                    "committed_at_ms": int(ts) * 1000 if ts.isdigit() else 0,
                }
            )
        return ArmQueryResult(
            arm=self.arm.value,
            operation="search",
            available=True,
            hits=self._filter_allowed(hits)[:limit],
            history_mounted=True,
        )


class H1ArmProvider:
    """Arm H1: Deterministic Okapi BM25 over the exact same sealed document units as M1."""

    arm = ArmKind.H1

    def __init__(self, documents: list[DocumentUnit], *, k1: float = 1.2, b: float = 0.75) -> None:
        self.documents = list(documents)
        self.k1 = k1
        self.b = b
        self._doc_tokens: list[list[str]] = [tokenize_text(doc.full_text()) for doc in self.documents]
        self._doc_tf: list[Counter[str]] = [Counter(toks) for toks in self._doc_tokens]
        self._df: Counter[str] = Counter()
        for tf in self._doc_tf:
            for term in tf:
                self._df[term] += 1
        total_len = sum(len(t) for t in self._doc_tokens)
        self._avgdl = (total_len / len(self.documents)) if self.documents else 1.0

    @classmethod
    def from_sealed_git_repo(
        cls,
        history_git_dir: Path,
        *,
        allowed_commit_oids: set[str] | None = None,
        git_bin: str = "/usr/bin/git",
    ) -> "H1ArmProvider":
        proc = subprocess.run(
            [
                git_bin,
                f"--git-dir={history_git_dir}",
                "log",
                "--format=%x1e%H%x1f%s%x1f%b%x1f%ct%x1f",
                "--name-only",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        docs: list[DocumentUnit] = []
        for chunk in proc.stdout.split("\x1e"):
            if not chunk.strip():
                continue
            parts = chunk.split("\x1f")
            if len(parts) < 5:
                continue
            oid = parts[0].strip()
            if allowed_commit_oids is not None and oid not in allowed_commit_oids:
                continue
            subject = parts[1].strip()
            body = parts[2].strip()
            ts_raw = parts[3].strip()
            paths = tuple(p.strip() for p in parts[4].splitlines() if p.strip())
            docs.append(
                DocumentUnit(
                    commit_oid=oid,
                    subject=subject,
                    body=body,
                    touched_paths=paths,
                    committed_at_ms=int(ts_raw) * 1000 if ts_raw.isdigit() else 0,
                )
            )
        return cls(docs)

    def recall(self, path: str, limit: int = 10) -> ArmQueryResult:
        hits = [
            {
                "commit_oid": doc.commit_oid,
                "subject": doc.subject,
                "touched_paths": list(doc.touched_paths),
                "committed_at_ms": doc.committed_at_ms,
            }
            for doc in self.documents
            if path in doc.touched_paths
        ]
        hits.sort(key=lambda h: (-h["committed_at_ms"], h["commit_oid"]))
        return ArmQueryResult(
            arm=self.arm.value,
            operation="recall",
            available=True,
            hits=hits[:limit],
            history_mounted=True,
        )

    def search(self, query: str, limit: int = 10) -> ArmQueryResult:
        terms = tokenize_text(query)
        if not terms or not self.documents:
            return ArmQueryResult(
                arm=self.arm.value,
                operation="search",
                available=True,
                hits=[],
                history_mounted=True,
            )
        n_docs = len(self.documents)
        scored: list[tuple[float, str, DocumentUnit]] = []
        for doc, toks, tf in zip(self.documents, self._doc_tokens, self._doc_tf):
            dl = len(toks)
            score = 0.0
            for term in terms:
                f = tf.get(term, 0)
                if f == 0:
                    continue
                df = self._df[term]
                idf = math.log((n_docs - df + 0.5) / (df + 0.5) + 1.0)
                denom = f + self.k1 * (1.0 - self.b + self.b * (dl / self._avgdl))
                score += idf * (f * (self.k1 + 1.0)) / denom
            if score > 0.0:
                scored.append((score, doc.commit_oid, doc))
        scored.sort(key=lambda item: (-item[0], item[1]))
        hits = [
            {
                "commit_oid": doc.commit_oid,
                "subject": doc.subject,
                "score": round(score, 6),
                "touched_paths": list(doc.touched_paths),
            }
            for score, _, doc in scored[:limit]
        ]
        return ArmQueryResult(
            arm=self.arm.value,
            operation="search",
            available=True,
            hits=hits,
            history_mounted=True,
        )


class M1ArmProvider:
    """Arm M1: Production Libra Memory CLI consumer (SQLite + pure-Redb).

    Strictly invokes:
      - Setup: `libra --json revision import --manifest <FILE>` + `libra --json memory rebuild`
      - Read-only queries: `libra --json memory {status,recall,search}`

    Invariants:
      - NEVER passes `--allow-stale`; fails closed on `LBR-MEMORY-001`.
      - Handles pure-Redb `LBR-MEMORY-004` (`MemoryFtsUnavailable`) on `memory search`
        cleanly by returning `available=False, error_code='LBR-MEMORY-004', hits=[]`
        without fabricating adapter-side recall.
      - NEVER duplicates Memory storage or calls the retired competition API.
    """

    arm = ArmKind.M1

    def __init__(
        self,
        repo_dir: Path,
        libra_bin: str | Path,
        *,
        storage_backend: str = "sqlite",
        extra_env: dict[str, str] | None = None,
    ) -> None:
        if storage_backend not in ("sqlite", "redb"):
            raise ValueError(f"unsupported storage_backend: {storage_backend}")
        self.repo_dir = Path(repo_dir)
        self.libra_bin = Path(libra_bin)
        self.storage_backend = storage_backend
        self.extra_env = dict(extra_env or {})

    def _env(self) -> dict[str, str]:
        env = os.environ.copy()
        env.pop("RUST_LOG", None)
        env["LIBRA_STORAGE_BACKEND"] = self.storage_backend
        env.update(self.extra_env)
        return env

    def _run_json(self, args: list[str]) -> tuple[int, dict[str, Any] | None, str, str]:
        proc = subprocess.run(
            [str(self.libra_bin), "--json", *args],
            cwd=str(self.repo_dir),
            env=self._env(),
            capture_output=True,
            text=True,
            check=False,
        )
        payload: dict[str, Any] | None = None
        for stream in (proc.stdout, proc.stderr):
            text = stream.strip()
            if text.startswith("{"):
                try:
                    parsed = json.loads(text)
                    if isinstance(parsed, dict):
                        payload = parsed
                        break
                except json.JSONDecodeError:
                    pass
        return proc.returncode, payload, proc.stdout, proc.stderr

    @staticmethod
    def _extract_error_code(payload: dict[str, Any] | None, stderr: str) -> str | None:
        if payload and isinstance(payload.get("error_code"), str):
            return payload["error_code"]
        for code in ("LBR-MEMORY-001", "LBR-MEMORY-004", "LBR-MEMORY-002", "LBR-MEMORY-003"):
            if code in stderr:
                return code
        return None

    def import_history_and_rebuild(self, manifest_path: Path) -> dict[str, Any]:
        rc_imp, imp_payload, imp_out, imp_err = self._run_json(
            ["revision", "import", "--manifest", str(manifest_path)]
        )
        if rc_imp != 0:
            raise RuntimeError(
                f"libra revision import failed (exit {rc_imp}): {imp_err.strip() or imp_out.strip()}"
            )
        rc_reb, reb_payload, reb_out, reb_err = self._run_json(["memory", "rebuild"])
        if rc_reb != 0:
            raise RuntimeError(
                f"libra memory rebuild failed (exit {rc_reb}): {reb_err.strip() or reb_out.strip()}"
            )
        return {
            "import": imp_payload or {"raw": imp_out.strip()},
            "rebuild": reb_payload or {"raw": reb_out.strip()},
        }

    def rebuild(self) -> dict[str, Any]:
        rc, payload, out, err = self._run_json(["memory", "rebuild"])
        if rc != 0:
            raise RuntimeError(
                f"libra memory rebuild failed (exit {rc}): {err.strip() or out.strip()}"
            )
        return payload or {"raw": out.strip()}

    def status(self) -> ArmQueryResult:
        rc, payload, out, err = self._run_json(["memory", "status"])
        err_code = self._extract_error_code(payload, err)
        if err_code == "LBR-MEMORY-001":
            raise StaleProjectionError(err.strip() or out.strip(), error_code="LBR-MEMORY-001")
        if rc != 0:
            raise RuntimeError(f"libra memory status failed (exit {rc}): {err.strip()}")
        return ArmQueryResult(
            arm=self.arm.value,
            operation="status",
            available=True,
            hits=[],
            backend=self.storage_backend,
            raw_envelope=payload,
        )

    def recall(self, path: str, limit: int = 10) -> ArmQueryResult:
        rc, payload, out, err = self._run_json(
            ["memory", "recall", "--path", path, "--limit", str(limit)]
        )
        err_code = self._extract_error_code(payload, err)
        if err_code == "LBR-MEMORY-001":
            raise StaleProjectionError(err.strip() or out.strip(), error_code="LBR-MEMORY-001")
        if rc != 0:
            raise RuntimeError(f"libra memory recall failed (exit {rc}): {err.strip()}")
        data = (payload or {}).get("data", {})
        hits = (
            data.get("hits", data.get("episodes", []))
            if isinstance(data, dict)
            else []
        )
        return ArmQueryResult(
            arm=self.arm.value,
            operation="recall",
            available=True,
            hits=hits if isinstance(hits, list) else [],
            backend=self.storage_backend,
            raw_envelope=payload,
        )

    def search(self, query: str, limit: int = 10) -> ArmQueryResult:
        rc, payload, out, err = self._run_json(
            ["memory", "search", query, "--limit", str(limit)]
        )
        err_code = self._extract_error_code(payload, err)
        if err_code == "LBR-MEMORY-001":
            raise StaleProjectionError(err.strip() or out.strip(), error_code="LBR-MEMORY-001")
        if err_code == "LBR-MEMORY-004":
            # Graceful pure-Redb degradation: return explicit unavailable status with ZERO fabricated hits.
            return ArmQueryResult(
                arm=self.arm.value,
                operation="search",
                available=False,
                hits=[],
                error_code="LBR-MEMORY-004",
                backend=self.storage_backend,
                raw_envelope=payload,
            )
        if rc != 0:
            raise RuntimeError(f"libra memory search failed (exit {rc}): {err.strip()}")
        data = (payload or {}).get("data", {})
        hits = data.get("hits", []) if isinstance(data, dict) else []
        return ArmQueryResult(
            arm=self.arm.value,
            operation="search",
            available=True,
            hits=hits if isinstance(hits, list) else [],
            backend=self.storage_backend,
            raw_envelope=payload,
        )
