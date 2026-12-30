#!/usr/bin/env python3
"""Choose the base.yml test matrix from the event and exact changed paths."""

import json
import os
from pathlib import Path
import re
import subprocess

ALLOWLIST = frozenset((b"CONTRIBUTING.md", b"SECURITY.md", b"CODE_OF_CONDUCT.md"))
DIAGNOSTIC_REF = "refs/heads/ci/backend-agnostic-optimization"
SHA = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})")


def read_pr_diff(base, head):
    diff_cmd = ["git", "diff", "--no-renames", "--name-only", "-z", f"{base}...{head}", "--"]
    try:
        return subprocess.check_output(diff_cmd, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        # Recover exact PR commits only if checkout lacked merge-base ancestry;
        # never check out or execute the fetched commits.
        subprocess.run(
            ["git", "fetch", "--no-tags", "origin", base, head],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
        return subprocess.check_output(diff_cmd, stderr=subprocess.DEVNULL)


def plan(event_name, ref, dispatch_mode, event_path):
    if ref == "refs/heads/main" or ref.startswith("refs/heads/release/"):
        return "full", "protected_ref", "ci-gate"
    if event_name in ("push", "merge_group", "schedule"):
        return "full", "full_event", "ci-gate"
    if event_name == "workflow_dispatch":
        if dispatch_mode == "pr-fast" and ref == DIAGNOSTIC_REF:
            return "pr-fast", "dispatch_pr_fast", "ci-diag-gate"
        return "full", "dispatch_full", "ci-gate"
    if event_name != "pull_request":
        return "full", "unknown_event", "ci-gate"

    unavailable = ("full", "diff_unavailable", "ci-gate")
    try:
        pr = json.loads(Path(event_path).read_text(encoding="utf-8"))["pull_request"]
        labels = pr["labels"]
        if not isinstance(labels, list) or any(
                not isinstance(label, dict) or not isinstance(label.get("name"), str) for label in labels):
            return unavailable
        if any(label["name"] == "ci:full-matrix" for label in labels):
            return "full", "pr_label_full", "ci-gate"
        base, head = pr["base"]["sha"], pr["head"]["sha"]
        if not SHA.fullmatch(base) or not SHA.fullmatch(head):
            return unavailable
        changed = read_pr_diff(base, head)
    except (OSError, ValueError, TypeError, KeyError, subprocess.CalledProcessError):
        return unavailable
    if not changed or not changed.endswith(b"\0"):
        return unavailable
    if all(path in ALLOWLIST for path in changed[:-1].split(b"\0")):
        return "pr-fast", "pr_fast_allowlist", "ci-gate"
    return "full", "path_outside_allowlist", "ci-gate"


def main():
    values = plan(os.getenv("GITHUB_EVENT_NAME", ""), os.getenv("GITHUB_REF", ""),
                  os.getenv("DISPATCH_MODE", ""), os.getenv("GITHUB_EVENT_PATH", ""))
    fields = [f"{key}={value}" for key, value in zip(("matrix_mode", "matrix_reason", "gate_name"), values)]
    output = os.getenv("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as stream:
            stream.write("\n".join(fields) + "\n")
    print("ci_matrix " + " ".join(fields))


if __name__ == "__main__":
    main()
