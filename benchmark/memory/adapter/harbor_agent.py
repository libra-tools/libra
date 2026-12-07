"""Harbor 0.25.0 (`@f6cf2e2e`) native BaseAgent & separate-verifier integration."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import json
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .config import HARBOR_PIN, ArmJobConfig, ArmKind, BudgetPolicy

try:
    import harbor  # type: ignore
    from harbor.agents.base import BaseAgent as _HarborBaseAgent  # type: ignore
    from harbor.models.task.config import TaskConfig as _HarborTaskConfig  # type: ignore
    from harbor.models.task.config import VerifierConfig as _HarborVerifierConfig  # type: ignore

    HARBOR_AVAILABLE = True
    HARBOR_VERSION = getattr(harbor, "__version__", "unknown")
except Exception:  # pragma: no cover - fallback when harbor venv is not activated
    HARBOR_AVAILABLE = False
    HARBOR_VERSION = "unavailable"

    class _HarborBaseAgent:  # type: ignore[no-redef]
        def __init__(self, logs_dir: Path, model_name: str | None = None, **kwargs: Any) -> None:
            self.logs_dir = Path(logs_dir)
            self.model_name = model_name

    _HarborTaskConfig = None  # type: ignore[assignment]
    _HarborVerifierConfig = None  # type: ignore[assignment]


class HarborSeparateVerifierGate:
    """Validates Harbor task & job configs enforce `verifier.environment_mode='separate'`."""

    @staticmethod
    def validate_job_config(job_cfg: ArmJobConfig) -> dict[str, Any]:
        payload = job_cfg.to_harbor_dict()
        if payload["harbor_ref"] != HARBOR_PIN:
            raise ValueError(f"unexpected harbor_ref: {payload['harbor_ref']}")
        verifier = payload["verifier"]
        if verifier.get("environment_mode") != "separate" or verifier.get("mode") != "separate":
            raise ValueError("Harbor verifier must enforce separate environment_mode")
        if verifier.get("shared_fallback_allowed", True):
            raise ValueError("Harbor verifier must forbid shared_fallback_allowed")
        if payload["telemetry"].get("enabled", True):
            raise ValueError("telemetry must remain disabled")
        if payload["viewer"].get("bind_host") != "127.0.0.1" or payload["viewer"].get("public_bind", True):
            raise ValueError("Harbor viewer must bind strictly to 127.0.0.1")
        if payload["agent"]["arm_inputs"].get("label_only_spike", True):
            raise ValueError("production adapter must set label_only_spike=False")
        return payload

    @staticmethod
    def build_native_harbor_verifier_config(timeout_sec: float = 1800.0) -> Any:
        """Construct and validate a real Harbor `VerifierConfig` when harbor is installed."""
        if not HARBOR_AVAILABLE or _HarborVerifierConfig is None:
            return {
                "environment_mode": "separate",
                "network_mode": "no-network",
                "timeout_sec": timeout_sec,
            }
        cfg = _HarborVerifierConfig(
            environment_mode="separate",
            network_mode="no-network",
            timeout_sec=timeout_sec,
        )
        if str(cfg.environment_mode).split(".")[-1].lower() != "separate":
            raise ValueError(f"failed to enforce separate verifier mode: {cfg.environment_mode}")
        return cfg

    @staticmethod
    def resolve_harbor_cli() -> Path | None:
        sibling = Path(sys.executable).parent / "harbor"
        if sibling.is_file():
            return sibling
        found = shutil.which("harbor")
        return Path(found) if found else None

    @staticmethod
    def run_harbor_lint(task_dir: Path, harbor_cli: Path | None = None) -> tuple[int, list[dict[str, Any]]]:
        """Run the real `harbor lint --json <task_dir>` verifier-isolation linter."""
        cli = harbor_cli or HarborSeparateVerifierGate.resolve_harbor_cli()
        if cli is None:
            raise FileNotFoundError("harbor CLI binary not found in venv or PATH")
        proc = subprocess.run(
            [str(cli), "lint", "--json", str(task_dir)],
            capture_output=True,
            text=True,
            check=False,
        )
        findings = json.loads(proc.stdout) if proc.stdout.strip().startswith("[") else []
        return proc.returncode, findings


class LibraFourArmHarborAgent(_HarborBaseAgent):
    """Production Harbor `BaseAgent` wiring the same agent across M0/H0/H1/M1."""

    def __init__(
        self,
        logs_dir: Path,
        model_name: str | None = None,
        *,
        arm: str | ArmKind = ArmKind.M1,
        storage_backend: str = "sqlite",
        budget: BudgetPolicy | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=Path(logs_dir), model_name=model_name, **kwargs)
        self.arm = ArmKind(arm) if isinstance(arm, str) else arm
        self.storage_backend = storage_backend
        self.budget = budget or BudgetPolicy(model_name=model_name, max_model_requests=0)
        self.model_requests_made = 0

    @staticmethod
    def name() -> str:
        return "libra-four-arm-memory-agent"

    def version(self) -> str | None:
        return "0.30.806"

    async def setup(self, environment: Any) -> None:
        # Setup is strictly side-effect-free on the evaluator side and never touches
        # Gold patches or hidden tests.
        Path(self.logs_dir).mkdir(parents=True, exist_ok=True)
        meta = {
            "agent": self.name(),
            "arm": self.arm.value,
            "storage_backend": self.storage_backend,
            "harbor_available": HARBOR_AVAILABLE,
            "harbor_version": HARBOR_VERSION,
            "harbor_pin": HARBOR_PIN,
            "model_requests_budget": self.budget.max_model_requests,
        }
        (Path(self.logs_dir) / "agent_setup.json").write_text(
            json.dumps(meta, indent=2) + "\n", encoding="utf-8"
        )

    async def run(self, instruction: str, environment: Any, context: Any) -> None:
        # In model-free Milestone-1 mode (`max_model_requests == 0`), emit an empty
        # candidate patch without issuing any network or LLM requests.
        if self.budget.max_model_requests == 0:
            trace = {
                "arm": self.arm.value,
                "mode": "model_free_milestone_1",
                "model_requests": 0,
                "instruction_sha256": __import__("hashlib")
                .sha256(instruction.encode("utf-8"))
                .hexdigest(),
                "candidate_patch_bytes": 0,
            }
            (Path(self.logs_dir) / "candidate.patch").write_bytes(b"")
            (Path(self.logs_dir) / "agent_trace.json").write_text(
                json.dumps(trace, indent=2) + "\n", encoding="utf-8"
            )
            return

        missing = self.budget.missing_live_prerequisites()
        if missing:
            raise RuntimeError(
                f"fail-closed live 4-arm evaluation gate: missing prerequisites {missing}"
            )
        raise RuntimeError(
            "live LLM driver execution requires explicit runtime orchestration with approved model endpoint"
        )
