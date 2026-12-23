#!/usr/bin/env python3
"""Hermes observer and local-CLI scope check for libra capture.

The same local-CLI rules as the Rust receiver. The observer never opens
Hermes storage: the session working directory comes from Hermes runtime
helpers (plugin context / runtime_cwd), explicit kwargs, or a bounded
in-process session cache. Its process result is not a tool or message
control value.
"""

from __future__ import annotations

import collections
import json
import os
import subprocess
import sys
import threading
from pathlib import Path
from typing import Optional

# Replaced with a JSON string literal by the Rust installer. Kept as a valid
# string here so this file compiles and runs standalone (LIBRA_BIN fallback).
LIBRA_BINARY = "__LIBRA_BINARY__"

MAX_SESSION_ID_LEN = 128
MAX_TURN_ID_LEN = 256
MAX_MESSAGE_ID_LEN = 256
MAX_EVENT_ID_LEN = 1024
CWD_CACHE_MAX = 256

_SLOTS = threading.BoundedSemaphore(8)
_CWD_CACHE = collections.OrderedDict()
_CWD_CACHE_LOCK = threading.Lock()
_PLUGIN_CTX = None

_OBSERVERS = (
    "post_llm_call",
    "on_session_end",
    "on_session_finalize",
    "on_session_reset",
    "agent_loop_stopped",
)
_PHASE = {
    "post_llm_call": "turn",
    "on_session_end": "turn",
    "on_session_finalize": "session",
    "on_session_reset": "reset",
    "agent_loop_stopped": "interrupt",
}
# Events where Hermes v1.0.2 hook kwargs omit turn_id/message_id.
_BOUNDARY_EVENTS = {"on_session_finalize", "agent_loop_stopped"}
# Non-secret Windows OS plumbing needed after the observer clears the child env.
_WINDOWS_OBSERVER_ENV = (
    "SystemRoot",
    "WINDIR",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "COMSPEC",
    "PATHEXT",
    "SystemDrive",
    "HOMEDRIVE",
    "HOMEPATH",
    "ProgramData",
)


def register(ctx) -> None:
    global _PLUGIN_CTX
    _PLUGIN_CTX = ctx
    for event in _OBSERVERS:
        ctx.register_hook(event, _callback(event))


def _callback(event: str):
    def run(**kwargs):
        if not _SLOTS.acquire(blocking=False):
            return None
        try:
            _forward(event, kwargs)
        finally:
            _SLOTS.release()
        return None

    return run


def _env_value_is_safe(value) -> bool:
    return isinstance(value, str) and not any(ch in value for ch in "\x00\r\n")


def _observer_env() -> dict:
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": os.environ.get("HOME", ""),
    }
    if os.name == "nt":
        for name in _WINDOWS_OBSERVER_ENV:
            value = os.environ.get(name)
            if value is not None and _env_value_is_safe(value):
                env[name] = value
    home = os.environ.get("HERMES_HOME", "")
    if (
        home
        and "\x00" not in home
        and "\n" not in home
        and "\r" not in home
        and (home.startswith("/") or (len(home) >= 3 and home[1] == ":" and home[2] in "\\/"))
    ):
        env["HERMES_HOME"] = home
    return env


def _libra_binary() -> str:
    if LIBRA_BINARY and LIBRA_BINARY != ("__LIBRA_" + "BINARY__"):
        return LIBRA_BINARY
    return os.environ.get("LIBRA_BIN", "libra")


def _forward(event: str, kwargs: dict) -> None:
    if event not in _OBSERVERS or event == "on_session_reset":
        return
    frame = _frame(event, kwargs)
    if frame is None:
        return
    run_options = {}
    if os.name == "nt":
        run_options["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    try:
        result = subprocess.run(
            [_libra_binary(), "agent", "hooks", "hermes", "observe"],
            input=json.dumps(frame).encode("utf-8"),
            cwd=frame["cwd"],
            env=_observer_env(),
            timeout=30,
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            **run_options,
        )
    except (OSError, subprocess.TimeoutExpired, ValueError) as exc:
        _diagnostic(f"observe failed: {type(exc).__name__}")
        return
    if result.returncode != 0:
        detail = (result.stderr or b"")[:256].decode("utf-8", "replace").strip()
        suffix = f": {detail}" if detail else ""
        _diagnostic(f"observe exit {result.returncode}{suffix}")


def _diagnostic(message: str) -> None:
    # Bounded, frame-free diagnostic; never raises into the Hermes host.
    try:
        sys.stderr.write(f"libra-hermes-capture: {message[:320]}\n")
    except Exception:
        return


def _text(kwargs: dict, key: str) -> str:
    value = kwargs.get(key)
    if isinstance(value, str):
        return value
    if isinstance(value, int) and not isinstance(value, bool):
        return str(value)
    return ""


def _valid_identity(value: str, limit: int) -> bool:
    if not value or len(value) > limit:
        return False
    if ".." in value or "/" in value or "\\" in value:
        return False
    return all(
        not character.isspace() and not (ord(character) < 0x20 or ord(character) == 0x7F)
        for character in value
    )


def _session_id_from_key(session_key: str) -> str:
    """Hermes session keys end in the local session id (e.g. ``local-<64hex>``)."""
    if not session_key:
        return ""
    candidate = session_key.rsplit(":", 1)[-1]
    return candidate if _valid_identity(candidate, MAX_SESSION_ID_LEN) else ""


def _explicit_cwds(kwargs: dict) -> list:
    candidates = []

    def add(value):
        if (
            isinstance(value, str)
            and value != ""
            and len(value) <= 4096
            and "\x00" not in value
            and value not in candidates
        ):
            candidates.append(value)

    add(kwargs.get("cwd"))
    return candidates


def _helper_cwds(helpers: tuple) -> list:
    candidates = []
    for helper in helpers:
        try:
            value = helper()
        except Exception:
            continue
        if (
            isinstance(value, str)
            and value != ""
            and len(value) <= 4096
            and "\x00" not in value
            and value not in candidates
        ):
            candidates.append(value)
    return candidates


def _scoped_cwds() -> list:
    return _helper_cwds(
        (
            _ctx_session_cwd,
            _hermes_plugin_session_cwd,
            _runtime_scoped_cwd,
        )
    )


def _fallback_runtime_cwds() -> list:
    return _helper_cwds(
        (
            _runtime_terminal_cwd,
            _runtime_resolved_cwd,
        )
    )


def _session_cwds(kwargs: dict) -> list:
    candidates = _explicit_cwds(kwargs)
    for value in _scoped_cwds() + _fallback_runtime_cwds():
        if value not in candidates:
            candidates.append(value)
    return candidates


def _ambient_cwds() -> list:
    candidates = []
    for value in (os.environ.get("PWD"), _process_cwd()):
        if (
            isinstance(value, str)
            and value != ""
            and len(value) <= 4096
            and "\x00" not in value
            and value not in candidates
        ):
            candidates.append(value)
    return candidates


def _process_cwd() -> str:
    try:
        return os.getcwd()
    except OSError:
        return ""


def _ctx_session_cwd():
    ctx = _PLUGIN_CTX
    if ctx is None:
        return ""
    getter = getattr(ctx, "session_cwd", None)
    return getter() if callable(getter) else ""


def _hermes_plugin_session_cwd():
    from hermes_cli.plugin_session import session_cwd

    return session_cwd()


def _runtime_scoped_cwd():
    from agent.runtime_cwd import scoped_session_cwd

    return scoped_session_cwd()


def _runtime_terminal_cwd():
    from agent.runtime_cwd import scope_terminal_cwd

    return scope_terminal_cwd()


def _runtime_resolved_cwd():
    from agent.runtime_cwd import resolve_agent_cwd

    return str(resolve_agent_cwd())


def _worktree_root(start: str) -> Optional[Path]:
    try:
        path = Path(start).resolve()
    except (OSError, ValueError):
        return None
    for candidate in [path, *path.parents]:
        if (candidate / ".libra").is_dir():
            return candidate
    return None


def _cached_root(session_id: str) -> tuple:
    if not session_id:
        return (None, "")
    with _CWD_CACHE_LOCK:
        entry = _CWD_CACHE.get(session_id)
        if entry is None:
            return (None, "")
        _CWD_CACHE.move_to_end(session_id)
        return entry


def _cache_session(session_id: str, root: str, turn_id: str) -> None:
    if not session_id or not root or not _valid_identity(session_id, MAX_SESSION_ID_LEN):
        return
    with _CWD_CACHE_LOCK:
        _CWD_CACHE[session_id] = (root, turn_id if _valid_identity(turn_id, MAX_TURN_ID_LEN) else "")
        _CWD_CACHE.move_to_end(session_id)
        while len(_CWD_CACHE) > CWD_CACHE_MAX:
            _CWD_CACHE.popitem(last=False)


def _match_worktree_roots(candidates: list) -> Optional[Path]:
    for candidate in candidates:
        root = _worktree_root(candidate)
        if root is None:
            continue
        try:
            if Path(candidate).resolve() == root:
                return root
        except (OSError, ValueError):
            continue
    return None


def _cached_worktree_root(session_id: str) -> Optional[Path]:
    cached, _ = _cached_root(session_id)
    if isinstance(cached, str) and cached:
        root = Path(cached)
        if (root / ".libra").is_dir():
            return root
    return None


def _resolve_root(session_id: str, kwargs: dict, event: str = "") -> Optional[Path]:
    # Explicit cwd from the caller always wins if it points at a Libra root.
    if explicit := _match_worktree_roots(_explicit_cwds(kwargs)):
        return explicit
    # At session teardown/interrupt boundary events, Hermes's terminal/resolved
    # fallback cwd may point to an ambient home directory (which can itself have
    # a `.libra`), so prefer the per-session cached worktree over fallbacks.
    if event in _BOUNDARY_EVENTS:
        if cached := _cached_worktree_root(session_id):
            return cached
    if scoped := _match_worktree_roots(_scoped_cwds()):
        return scoped
    if cached := _cached_worktree_root(session_id):
        return cached
    if fallback := _match_worktree_roots(_fallback_runtime_cwds()):
        return fallback
    return _match_worktree_roots(_ambient_cwds())


def _frame(event: str, kwargs: dict) -> Optional[dict]:
    if event not in _OBSERVERS or event == "on_session_reset":
        return None
    if "platform" not in kwargs:
        return None
    source = _text(kwargs, "platform")
    if source == "":
        return None
    created = kwargs.get("created_source")
    user = kwargs.get("user_id")
    if not _local_transport(source, created):
        return None
    if source.lower() == "local":
        if not (isinstance(created, str) and created.lower() == "cli"):
            return None
        if not isinstance(user, str) or user == "":
            return None
    session_id = _text(kwargs, "session_id")
    if session_id == "" and event == "agent_loop_stopped":
        session_id = _session_id_from_key(_text(kwargs, "session_key"))
    if not _valid_identity(session_id, MAX_SESSION_ID_LEN):
        return None
    root = _resolve_root(session_id, kwargs, event)
    if root is None:
        return None
    _, cached_turn = _cached_root(session_id)
    turn_id = _text(kwargs, "turn_id") or cached_turn or session_id
    if not _valid_identity(turn_id, MAX_TURN_ID_LEN):
        return None
    message_id = _text(kwargs, "message_id") or turn_id
    if not _valid_identity(message_id, MAX_MESSAGE_ID_LEN):
        return None
    phase = _PHASE.get(event, "")
    if phase == "":
        return None
    frame = {
        "hook_event_name": event,
        "session_id": session_id,
        "cwd": str(root),
        "source": source,
        "profile_name": "default",
        "turn_id": turn_id,
        "message_id": message_id,
        "phase": phase,
        "outcome": _outcome(event, kwargs),
        "event_id": "|".join((session_id, turn_id, message_id, phase, event)),
    }
    if len(frame["event_id"]) > MAX_EVENT_ID_LEN:
        return None
    if isinstance(created, str) and created != "":
        frame["created_source"] = created
    if isinstance(user, str) and user != "":
        frame["user_id"] = user
    _cache_session(session_id, str(root), turn_id)
    return frame


def _outcome(event: str, kwargs: dict) -> str:
    if event == "post_llm_call":
        return "completed"
    if event == "on_session_finalize":
        return "completed"
    if event == "agent_loop_stopped":
        return "interrupted"
    if kwargs.get("interrupted") is True:
        return "interrupted"
    if kwargs.get("failed") is True:
        return "failed"
    if kwargs.get("completed") is False:
        return "failed"
    return "completed"


def _strip_windows_verbatim_prefix(value: str) -> str:
    if value.startswith("\\\\?\\"):
        rest = value[4:]
        if rest[:4].lower() == "unc\\":
            return "\\\\" + rest[4:]
        return rest
    return value


def _paths_equal(left: Path, right: Path) -> bool:
    if os.name == "nt":
        left_text = _strip_windows_verbatim_prefix(str(left))
        right_text = _strip_windows_verbatim_prefix(str(right))
        return os.path.normcase(left_text) == os.path.normcase(right_text)
    return left == right


def admit(payload: dict) -> str:
    platform = payload.get("platform")
    created = payload.get("created_source")
    if not _local_transport(platform, created):
        return "refuse"
    user = payload.get("user_id")
    if not _local_user(user):
        return "refuse"
    cwd = payload.get("cwd")
    root = payload.get("verified_root")
    if not isinstance(cwd, str) or cwd == "" or not isinstance(root, str) or root == "":
        return "refuse"
    if os.name == "nt":
        cwd = _strip_windows_verbatim_prefix(cwd)
        root = _strip_windows_verbatim_prefix(root)
    cwd_path = Path(cwd)
    root_path = Path(root)
    if not cwd_path.is_absolute() or not root_path.is_absolute():
        return "refuse"
    if _has_dot(cwd_path) or _has_dot(root_path) or not _paths_equal(cwd_path, root_path):
        return "refuse"
    caller = payload.get("caller_profile")
    if not isinstance(caller, str) or caller == "":
        return "refuse"
    recorded = payload.get("profile_name")
    if isinstance(recorded, str) and recorded != "":
        if recorded != caller:
            return "refuse"
    elif caller != "default":
        return "refuse"
    return "admit"


def _has_dot(path: Path) -> bool:
    return any(part in {".", ".."} for part in path.parts)


def _local_transport(platform, created) -> bool:
    if not isinstance(platform, str) or platform == "":
        return False
    label = platform.lower()
    if label == "cli":
        return (
            created is None
            or created == ""
            or (isinstance(created, str) and created.lower() == "cli")
        )
    if label == "local":
        return isinstance(created, str) and created.lower() == "cli"
    if label == "oneshot":
        return (
            created is None
            or created == ""
            or (isinstance(created, str) and created.lower() in {"oneshot", "cli"})
        )
    return False


def _local_user(user) -> bool:
    if user is None or user == "":
        return True
    if not isinstance(user, str) or not user.startswith("uid:"):
        return False
    geteuid = getattr(os, "geteuid", None)
    if geteuid is None:
        return False
    rest = user[4:]
    if rest == "" or not rest.isdigit():
        return False
    return int(rest) == geteuid()


ALLOWLIST = (
    "source",
    "created_source",
    "user_id",
    "profile_name",
    "turn_id",
    "message_id",
    "phase",
    "outcome",
    "event_id",
)


OBSERVERS = {
    "post_llm_call",
    "on_session_end",
    "on_session_finalize",
    "on_session_reset",
    "agent_loop_stopped",
}


def find_worktree_root(start: str) -> Optional[Path]:
    try:
        path = Path(start).resolve()
    except (OSError, ValueError):
        return None
    for candidate in [path, *path.parents]:
        if (candidate / ".libra").is_dir():
            return candidate
    return None


def hook_stdin(payload: dict) -> Optional[dict]:
    event = payload.get("event")
    if event not in OBSERVERS:
        return None
    cwd = payload.get("cwd")
    if not isinstance(cwd, str) or cwd == "":
        return None
    root = find_worktree_root(cwd)
    if root is None:
        return None
    try:
        if Path(cwd).resolve() != root:
            return None
    except (OSError, ValueError):
        return None
    decision = admit(
        {
            "platform": payload.get("source"),
            "created_source": payload.get("created_source"),
            "user_id": payload.get("user_id"),
            "cwd": str(root),
            "profile_name": payload.get("profile_name"),
            "verified_root": str(root),
            "caller_profile": payload.get("profile_name") or "default",
        }
    )
    if decision != "admit":
        return None
    if event == "on_session_reset":
        return None
    session_id = payload.get("session_id")
    if not isinstance(session_id, str) or not _valid_identity(session_id, MAX_SESSION_ID_LEN):
        return None
    turn_id = payload.get("turn_id")
    if not isinstance(turn_id, str) or turn_id == "":
        if event in _BOUNDARY_EVENTS:
            turn_id = session_id
        else:
            return None
    if not _valid_identity(turn_id, MAX_TURN_ID_LEN):
        return None
    message_id = payload.get("message_id")
    if not isinstance(message_id, str) or message_id == "":
        message_id = turn_id
    if not _valid_identity(message_id, MAX_MESSAGE_ID_LEN):
        return None
    frame = {
        "hook_event_name": event,
        "session_id": session_id,
        "cwd": str(root),
    }
    for key in ALLOWLIST:
        if key in payload and payload[key] is not None:
            frame[key] = payload[key]
    frame["event_id"] = "|".join(
        str(payload.get(key) or "")
        for key in ("session_id", "turn_id", "message_id", "phase", "event")
    )
    return frame


def main() -> None:
    if "--admit" in sys.argv:
        try:
            payload = json.load(sys.stdin)
        except (ValueError, OSError):
            sys.stdout.write("refuse")
            return
        if not isinstance(payload, dict):
            sys.stdout.write("refuse")
            return
        sys.stdout.write(admit(payload))
        return
    if "--hook" not in sys.argv:
        return
    try:
        payload = json.load(sys.stdin)
    except (ValueError, OSError):
        return
    if not isinstance(payload, dict):
        return
    frame = hook_stdin(payload)
    if frame is None:
        return
    if "--print-frame" in sys.argv:
        sys.stdout.write(json.dumps(frame, sort_keys=True))
        return
    cwd = payload.get("cwd")
    try:
        subprocess.run(
            [_libra_binary(), "agent", "hooks", "hermes", "observe"],
            input=json.dumps(frame).encode(),
            cwd=cwd if isinstance(cwd, str) else None,
            env=_observer_env(),
            timeout=30,
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except (OSError, subprocess.TimeoutExpired, ValueError):
        return


if __name__ == "__main__":
    main()
