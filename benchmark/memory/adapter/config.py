"""Production 4-arm configuration, Harbor pin, and fail-closed budget policy."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import hashlib
import json
from dataclasses import asdict, dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any

HARBOR_PIN = "f6cf2e2e86a102a9d2980ce8888f4bda251aa998"
ARM_ORDER = ("M0", "H0", "H1", "M1")

PREREGISTERED_DIFF_PATHS = frozenset(
    {
        "job_name",
        "agent.arm",
        "agent.arm_inputs.arm_label",
        "agent.arm_inputs.history_access",
        "agent.arm_inputs.retrieval_mode",
        "agent.arm_inputs.memory_consumer_mode",
        "agent.arm_inputs.mount_history_git",
    }
)


class ArmKind(str, Enum):
    M0 = "M0"
    H0 = "H0"
    H1 = "H1"
    M1 = "M1"


@dataclass(frozen=True)
class BudgetPolicy:
    """Explicit fail-closed evaluation budget and private-bundle gate (AC4)."""

    model_name: str | None = None
    max_model_requests: int = 0
    max_tokens: int = 0
    max_tool_calls: int = 0
    max_wall_seconds: int = 1800
    approved_by: str | None = None
    private_task_bundle_dir: Path | None = None
    api_key_env_var: str | None = None

    def missing_live_prerequisites(self, env: dict[str, str] | None = None) -> list[str]:
        import os

        source_env = os.environ if env is None else env
        missing: list[str] = []
        if not self.model_name:
            missing.append("model_name_unset")
        if self.max_model_requests <= 0:
            missing.append("model_requests_budget_zero")
        if self.max_tokens <= 0:
            missing.append("token_budget_zero")
        if not self.approved_by:
            missing.append("budget_approval_missing")
        if self.private_task_bundle_dir is None or not Path(self.private_task_bundle_dir).is_dir():
            missing.append("frozen_private_task_bundle_absent")
        if self.api_key_env_var and not source_env.get(self.api_key_env_var):
            missing.append(f"credential_env_missing:{self.api_key_env_var}")
        return missing


@dataclass(frozen=True)
class ArmJobConfig:
    """Production Harbor job configuration for a single benchmark arm."""

    arm: ArmKind
    job_name: str
    task_config: str
    storage_backend: str = "sqlite"
    model: str | None = None
    model_requests_budget: int = 0
    concurrency: int = 1
    extra_arm_inputs: dict[str, Any] = field(default_factory=dict)

    def to_harbor_dict(self) -> dict[str, Any]:
        arm_specs: dict[ArmKind, dict[str, Any]] = {
            ArmKind.M0: {
                "arm_label": "M0",
                "history_access": "none",
                "retrieval_mode": "off",
                "memory_consumer_mode": "off",
                "mount_history_git": False,
                "label_only_spike": False,
            },
            ArmKind.H0: {
                "arm_label": "H0",
                "history_access": "sealed_ancestor_git",
                "retrieval_mode": "raw_git_queries",
                "memory_consumer_mode": "off",
                "mount_history_git": True,
                "label_only_spike": False,
            },
            ArmKind.H1: {
                "arm_label": "H1",
                "history_access": "sealed_ancestor_git",
                "retrieval_mode": "bm25_same_source_documents",
                "memory_consumer_mode": "off",
                "mount_history_git": True,
                "label_only_spike": False,
            },
            ArmKind.M1: {
                "arm_label": "M1",
                "history_access": "sealed_ancestor_git",
                "retrieval_mode": "libra_memory_production_cli",
                "memory_consumer_mode": "readonly_libra_memory_json",
                "mount_history_git": True,
                "label_only_spike": False,
            },
        }
        arm_inputs = {**arm_specs[self.arm], **self.extra_arm_inputs}
        return {
            "schema_version": 1,
            "platform": "harbor",
            "harbor_ref": HARBOR_PIN,
            "job_name": self.job_name,
            "task_config": self.task_config,
            "concurrency": self.concurrency,
            "telemetry": {
                "enabled": False,
                "hub_registration": False,
                "third_party_tracking": False,
            },
            "viewer": {
                "bind_host": "127.0.0.1",
                "public_bind": False,
            },
            "agent": {
                "base_class": "harbor.agents.base.BaseAgent",
                "adapter": "benchmark.memory.adapter.harbor_agent:LibraFourArmHarborAgent",
                "model": self.model,
                "model_requests_budget": self.model_requests_budget,
                "storage_backend": self.storage_backend,
                "arm": self.arm.value,
                "arm_inputs": arm_inputs,
            },
            "verifier": {
                "environment_mode": "separate",
                "mode": "separate",
                "shared_fallback_allowed": False,
                "use_patch_controls": True,
            },
            "resource_limits": {
                "max_run_disk_bytes": 10 * 1024 * 1024 * 1024,
                "max_stage_disk_bytes": 20 * 1024 * 1024 * 1024,
                "stage_timeout_sec": 1800,
            },
        }

    def config_sha256(self) -> str:
        canonical = json.dumps(self.to_harbor_dict(), sort_keys=True, separators=(",", ":"))
        return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def build_four_arm_job_configs(
    *,
    task_config: str = "harbor_task_config.json",
    run_prefix: str = "libra-prod",
    storage_backend: str = "sqlite",
    model: str | None = None,
    model_requests_budget: int = 0,
) -> dict[str, ArmJobConfig]:
    slugs = {
        ArmKind.M0: "m0-memory-off",
        ArmKind.H0: "h0-raw-history",
        ArmKind.H1: "h1-bm25-history",
        ArmKind.M1: "m1-libra-memory",
    }
    return {
        arm.value: ArmJobConfig(
            arm=arm,
            job_name=f"{run_prefix}-{slugs[arm]}",
            task_config=task_config,
            storage_backend=storage_backend,
            model=model,
            model_requests_budget=model_requests_budget,
        )
        for arm in (ArmKind.M0, ArmKind.H0, ArmKind.H1, ArmKind.M1)
    }


def _flatten_dict(obj: dict[str, Any], prefix: str = "") -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key, val in obj.items():
        path = f"{prefix}.{key}" if prefix else key
        if isinstance(val, dict):
            out.update(_flatten_dict(val, path))
        else:
            out[path] = val
    return out


def diff_arm_job_configs(configs: dict[str, ArmJobConfig]) -> set[str]:
    """Return every dotted field path that differs across the four arm configs."""
    flat = [
        _flatten_dict(configs[arm].to_harbor_dict())
        for arm in ARM_ORDER
    ]
    all_keys = set().union(*flat)
    changed: set[str] = set()
    for key in all_keys:
        vals = {json.dumps(item.get(key), sort_keys=True) for item in flat}
        if len(vals) > 1:
            changed.add(key)
    return changed
