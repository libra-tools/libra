"""Production 4-arm Harbor benchmark adapter for Libra Memory (DEP-BM-04 / #983).

Keeps `benchmark/memory/platform_spike/` frozen as historical Milestone-1 spike
artifacts and provides the production consumer layer for:
  - M0: Memory off, no history mount
  - H0: Sealed raw ancestor Git history queries
  - H1: Same-source BM25 baseline over sealed ancestor commits
  - M1: Production Libra Memory (`libra revision import` + `libra memory rebuild`
        + read-only `libra memory status/recall/search --json`)

Never duplicates Memory storage and never restores or invokes the retired
competition API.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from .arms import (
    ArmQueryResult,
    DocumentUnit,
    H0ArmProvider,
    H1ArmProvider,
    M0ArmProvider,
    M1ArmProvider,
    StaleProjectionError,
)
from .config import (
    ARM_ORDER,
    HARBOR_PIN,
    ArmJobConfig,
    ArmKind,
    BudgetPolicy,
    build_four_arm_job_configs,
    diff_arm_job_configs,
)
from .evaluation import (
    BidirectionalPytestQualifier,
    PilotEvaluationReceipt,
    QualificationAccounting,
    TamperRejectedError,
    evaluate_four_arm_pilot,
)
from .harbor_agent import (
    HARBOR_AVAILABLE,
    HarborSeparateVerifierGate,
    LibraFourArmHarborAgent,
)
from .manifest import (
    MAX_IMPORT_COMMITS,
    MAX_IMPORT_OBJECTS,
    MAX_IMPORT_SOURCES,
    SourceCutoffLimitExceeded,
    build_history_manifest_from_libra_repo,
)

__all__ = [
    "ARM_ORDER",
    "HARBOR_AVAILABLE",
    "HARBOR_PIN",
    "MAX_IMPORT_COMMITS",
    "MAX_IMPORT_OBJECTS",
    "MAX_IMPORT_SOURCES",
    "ArmJobConfig",
    "ArmKind",
    "ArmQueryResult",
    "BidirectionalPytestQualifier",
    "BudgetPolicy",
    "DocumentUnit",
    "H0ArmProvider",
    "H1ArmProvider",
    "HarborSeparateVerifierGate",
    "LibraFourArmHarborAgent",
    "M0ArmProvider",
    "M1ArmProvider",
    "PilotEvaluationReceipt",
    "QualificationAccounting",
    "SourceCutoffLimitExceeded",
    "StaleProjectionError",
    "TamperRejectedError",
    "build_four_arm_job_configs",
    "build_history_manifest_from_libra_repo",
    "diff_arm_job_configs",
    "evaluate_four_arm_pilot",
]
