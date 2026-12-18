# MEM16-02 根包高占比模块三轴反边与 CI/`libra-migrate` 契约只读审计报告（2026-12-04）

**基线提交:** `main` `b1586f6`（`0.30.806`）
**隶属计划:** [`plan-20261204-16g-default-test-ergonomics.md`](plan-20261204-16g-default-test-ergonomics.md)（任务卡 `MEM16-02`，门控 `DEP-MEM16-02`）
**审计性质:** 严格只读静态分析（零生产代码修改），覆盖 `prod`、`feature_lib`、`test` 三轴（同时解析直接 `crate::*` 与花括号 `use crate::{...}` 导入），并区分已抽离 workspace crate（`libra-core` / `libra-ai` / `libra-model`）与真实根包反边。

---

## 一、 核心架构发现（对 `MEM16-03..05` 收益与 DAG 的直接影响）

### 发现 1（关键）：`src/storage/migrate.rs`（81,887 行）在默认 features 下**不参与编译**
- `src/storage/mod.rs:5-6` 显式门控：
  ```rust
  #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
  pub mod migrate;
  ```
- **直接影响：**
  - 在默认 features（`default = ["storage-sqlite", "gui"]`）下，`src/storage/migrate.rs` 贡献 **0 字节**编译内存；扣除 `migrate.rs` 后剩余根 `src/` 源码行数为 `551,244 - 81,887 = 469,357` 行（注：该数字为源码行粗略近似，仍包含其他 `#[cfg(feature = ...)]` 门控代码与 `#[cfg(test)]` 单测代码，仅用于候选体量相对排序）。
  - 在 `--all-features`（`cargo clippy --workspace --all-targets --all-features`）及双存储 CI（`compat-redb-storage`：`--features storage-sqlite,storage-redb,storage-queue`）下，`migrate.rs`（81,887 行）完整编译，是全特性构建的第一大单文件瓶颈。
- **裁决建议：** **保留 `MEM16-03`（`crates/libra-migrate`）**——其解耦成本极低（仅 1 个纯 `libra-ai` 包装函数，0 行 `SRC_SERIAL_*`，0 doctest），可大幅降低 `--all-features` / `clippy` / `compat-redb-storage` 峰值内存；但**不得**指望 `MEM16-03` 单独拉低默认 features 下的根 `libra` 冷编 `maxrss`（`6.642 GiB`）。

### 发现 2：绝大多数 `crate::internal::*` 与 `crate::utils::*` 引用已归属 `libra-core` / `libra-ai`
- `src/internal/mod.rs` 已将 40 个核心模块透明 re-export 自 `libra_core::internal::*`，并将 `ai` re-export 自 `libra_ai`；根包仅余 `completion`、`protocol`、`repo_hooks`、`symbolic_ref`。
- `src/utils/mod.rs` 已将 50 个工具模块透明 re-export 自 `libra_core::utils::*`；根包仅余 `atomic_write`、`convert`、`git_color`、`index_tx`、`pack_install_lock`、`test`、`trace`、`versioncmp`。
- 因此三个候选模块的**真实根包反边远小于表面 `crate::` 计数**，拆离可行性高。

### 发现 3：`cloud` 在 `prod`/`feature_lib`/`test` 三轴均直接依赖 `internal::protocol::namespace`
- `src/command/cloud/{coverage,metadata,restore}.rs` 跨三轴共 8 处（`5 prod + 1 feature_lib + 2 test`）调用 `crate::internal::protocol::namespace::{REFS_NAMESPACES_PREFIX, list_namespace_refs_page_with_conn, parse_full_namespaced_refname, upsert_namespace_ref_with_conn, list_all_namespace_refs_with_conn}`。
- **精确 DAG 锁定：** `MEM16-05`（`crates/libra-cloud`）**必须依赖 `MEM16-04`（`crates/libra-protocol`）**（或在 `MEM16-05` 前先将 `namespace.rs` 下沉至 `libra-core`）。推荐直接锁定 **`MEM16-04 -> MEM16-05`**，由 `libra-cloud` 依赖 `libra-protocol`。

---

## 二、 根 `src/` 默认特性行数分布与候选收益排序

根 `src/` 总计 `551,244` 行，扣除 `migrate.rs` 后剩余 `469,357` 源码行（源码行近似口径，仍含其他 `#[cfg(feature = ...)]` 与 `#[cfg(test)]` 代码）。Top 候选子树如下：

| 候选模块 | 文件数 | 总行数 | 默认 features 编译？ | 占完整根 `src/`（`551,244` 行） | 占剔除 `migrate.rs` 后（`469,357` 源码行，含其他 feature/test 近似） | 真实根包 `prod` 反边 | 建议归属与优先级 |
| :--- | ---: | ---: | :---: | ---: | ---: | :--- | :--- |
| `src/storage/migrate.rs` | 1 | `81,887` | 否（需 `sqlite+redb`） | `14.9%` | `—`（已剔除） | **1 处**（`command::hooks::spool_replay_provider`，实际仅调用 `libra-ai`） | **`MEM16-03`（保留，P1：最低成本，治理 `--all-features`/clippy）** |
| `src/command/cloud.rs` + `src/command/cloud/**` | 12 | `51,216` | **是** | `9.3%` | **`10.9%`** | **3 组**（`protocol::namespace`、`command::maintenance` 2 函数、`command::restore::execute_checked` 1 回调） | **`MEM16-05`（保留，P1：最大单块，依赖 `MEM16-04`）** |
| `src/internal/protocol/**` (+ `git_protocol.rs` + `lfs_structs.rs`) | 29 (+2) | `28,697` (+`1,013`) | **是** | `5.4%` | **`6.3%`** | **5 组**（`bundle`、`ask_basic_auth`、`load_object`/`get_reachable_commits`、`PushRefUpdate`、`index_pack_v2`） | **`MEM16-04`（保留，P1：`MEM16-05` 前置）** |
| *(参考备选)* `src/command/agent/**` | 22 | `37,276` | **是** | `6.8%` | `7.9%` | 6 组（`repo_hooks`、`protocol::mega2_*`、`command::{restore,maintenance,hooks,mega2_traces}`） | 若 `MEM16-04 + MEM16-05` 后默认特性 `libra` 仍高于目标，作为可选扩展卡 `MEM16-05B` |

> **收益测算说明：** `MEM16-04` + `MEM16-05` 合计移出非 `migrate` 根 `src/` **`80,926` 源码行（约 `17.2%` 源码行近似占比）**。按线性保守估算，根 `libra` 默认特性冷编 `maxrss` 预计由 `6.642 GiB` 降至约 **`5.3–5.7 GiB`**（`cg_peak` 由 `8.164 GiB` 降至约 **`6.5–7.0 GiB`**）；若 `MEM16-05` 验收需硬性达到 `<= 4.5 GiB`，建议在 `DEP-MEM16-02` 裁决时将 `MEM16-05` 门槛调整为实测基准（例如 `<= 5.6 GiB`）或同步增设 `MEM16-05B`（`crates/libra-agent-cmd`）。

---

## 三、 三轴符号级反边清点与解耦 Seam 方案

### 1. 候选 A：`src/storage/migrate.rs` → `crates/libra-migrate`（`MEM16-03`）
- **规模与属性：** 1 文件，`81,887` 行（`prod=45,505`、`feature_lib=0`、`test=36,382`），`66` 个单元测试，`0` 个 doctest，**`2` 处编译期 SQL 资源 `include_str!`**，**`23` 处子进程 `--exact` 测试选择器**，`0` 行 `SRC_SERIAL_REGISTRY.tsv` / `SRC_SERIAL_CENSUS.tsv`。
- **三轴反边清单：**
  - **`prod`（1 处真实根包反边；其余 34 处为 `libra-core`、4 处为 `libra-ai`）：**
    - `src/storage/migrate.rs:16382` → `crate::command::hooks::spool_replay_provider(&raw.hook_name)`。
    - 经核查 `src/command/hooks.rs:598-622`，`spool_replay_provider` 函数体**100% 仅依赖 `libra_ai::{hooks::providers, observed_agents::live_capture::LiveCaptureBinding, capture::live_pipeline::SpoolReplayProvider}`**，不依赖任何根包类型。
  - **`feature_lib`：** `0` 处。
  - **`test`（1 处真实根包反边；其余 83 处为 `libra-core`、18 处为 `libra-ai`）：**
    - 同为 `crate::command::hooks::spool_replay_provider`（1 处）。
- **编译期资源与子进程测试选择器（必须同步处理）：**
  1. **2 处 SQL `include_str!`：** `src/storage/migrate.rs:52087`（生产）与 `src/storage/migrate.rs:80767`（测试）均包含 `include_str!("../../sql/migrations/2026090601_legacy_config_table.sql")`；迁入 `crates/libra-migrate/src/lib.rs` 后相对深度增加一层，**必须同步改为 `include_str!("../../../sql/migrations/2026090601_legacy_config_table.sql")`**。
  2. **23 处 `current_exe()` + `--exact storage::migrate::tests::...` 子进程测试选择器：** 分布于锁探测、内存预算、停电恢复与排他性测试（行 `53679`–`74557` 等共 23 处）。迁入 `crates/libra-migrate` 时须在 crate 内保留 `pub mod storage { pub mod migrate { ... } }` 路径结构或同步重写全部 23 处 `--exact` 选择器，确保子进程精确命中目标测试。
- **解耦方案：**
  - 将 `spool_replay_provider` 上移至 `crates/libra-ai`（例如 `libra_ai::hooks::providers::spool_replay_provider`），根 `src/command/hooks.rs` 改为薄 re-export；`crates/libra-migrate` 仅依赖 `libra-core` + `libra-ai` + `libra-model`，**零回调 trait、零根包依赖**。
- **既有 `[[bin]] name = "libra-migrate"` 与 CI/AST 契约盘点：**
  1. `Cargo.toml:215-218`：保留根包 `[[bin]] name = "libra-migrate"`、`path = "src/bin/libra_migrate.rs"`、`required-features = ["storage-sqlite", "storage-redb"]`，保证 `cargo build --bin libra-migrate`、`env!("CARGO_BIN_EXE_libra-migrate")` 及发布路径 100% 向后兼容。
  2. `src/storage/mod.rs`：保留 `#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))] pub use libra_migrate as migrate;` 与原有公开符号 re-export，确保 `src/bin/libra_migrate.rs` 与所有外部调用零破坏。
  3. **`.github/workflows/base.yml:385-387`（必须纳入 `MEM16-03` 写集）：** 第 385 行原为 `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite,storage-redb,storage-queue --lib -E 'test(/^storage::/)'`；保留 `[[bin]]` 仅保住第 386 行。拆分后**必须**将第 385 行拆为两条显式命令，确保新库全部 66 项迁移单测与根包任何保留的 `storage::` 单测均不被漏跑（且不依赖 `^storage::` 过滤器）：
     - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite,storage-redb,storage-queue -p libra-migrate --lib`（选中新库全部 66 项迁移单测）
     - `cargo nextest run --no-default-features --features storage-sqlite,storage-redb,storage-queue -p libra --lib -E 'test(/^storage::/)'`（保留覆盖根包内任何剩余 `storage::` 单测；若根包无剩余 `storage::` 单测则以显式 `-p libra-core --lib -E 'test(/^storage::/)'` 替代或按实际单测归属验收）。
  4. `tests/storage_concurrency_stress_test.rs:1108-1113`：`rb29b_ast_audit` 的存储层豁免前缀判断须增补 `|| rel.starts_with("crates/libra-migrate/src/")`。
  5. **Feature 启用与转发方案（解决 Cargo 无法直接表达 AND 条件的问题）：** Cargo `[features]` 不支持 `all(storage-sqlite, storage-redb) => dep:libra-migrate` 语法。因此根 `Cargo.toml` 将 `libra-migrate` 声明为无条件 workspace path 依赖（`default-features = false`），并在 `storage-sqlite` / `storage-redb` / `storage-queue` 下分别无条件转发 `libra-migrate/storage-sqlite`、`libra-migrate/storage-redb`、`libra-migrate/storage-queue`；在 `crates/libra-migrate/src/lib.rs` 内部对迁移实现体加 `#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]` 门控。由此保证：
     - **默认构型（仅 `storage-sqlite`）与纯 Redb（`storage-redb,storage-queue`）：** `libra-migrate` 编译为空壳（0 迁移代码、0 额外依赖开销）；
     - **双存储构型（`storage-sqlite,storage-redb`）：** `libra-migrate` 在独立 crate 内编译全部 81,887 行迁移引擎，根 `[[bin]] libra-migrate`（`required-features = ["storage-sqlite", "storage-redb"]`）与 `src/storage/mod.rs` re-export 行为 100% 不变。

### 2. 候选 B：`src/internal/protocol/**` → `crates/libra-protocol`（`MEM16-04`）
- **规模与属性：** 29 文件，`28,697` 行（`prod=15,218`、`feature_lib=84`、`test=13,395`），`322` 个单元测试，`0` 个 doctest，`0` 个资源宏，`24` 行 `SRC_SERIAL_REGISTRY.tsv`、`84` 行 `SRC_SERIAL_CENSUS.tsv`；外部调用方 `49` 文件。
- **随迁纯协议文件：** `src/git_protocol.rs`（651 行）与 `src/lfs_structs.rs`（362 行）均无根命令依赖，随迁入 `crates/libra-protocol` 并在根 `src/lib.rs` 保留 `pub use libra_protocol::{git_protocol, lfs_structs};`。
- **三轴反边清单（扣除 `libra-core` 87 处 `prod` / 4 处 `feature_lib` / 7 处 `test` 后）：**
  - **`prod` 真实根包反边（5 组）：**
    1. `src/internal/protocol/bundle_client.rs:16` → `crate::command::bundle::{BundleHeader, parse_header, read_bundle_bounded, validate_bundle_pack, verify_prerequisites}` → **Seam：** 将纯 bundle 解析函数迁入 `libra-protocol::bundle`（或 `libra-core`），`command::bundle` 复用。
    2. `src/internal/protocol/https_client.rs:15` & `lfs_client.rs:17` → `crate::command::ask_basic_auth` → **Seam：** 在 `libra-protocol` 注入 `BasicAuthPrompt` 回调 / trait（默认无交互，根包注入 `ask_basic_auth`）。
    3. `src/internal/protocol/local_client.rs:33` → `crate::command::{load_object, log::get_reachable_commits}` → **Seam：** `load_object` 改用 `libra_core::utils::object_ext` / `LocalProtocolHost` trait 注入。
    4. `src/internal/protocol/local_push.rs:20` & `local_push_git.rs:25..221` → `crate::command::push::{PushRefUpdate, PushRefUpdateKind}` → **Seam：** 将纯 DTO 枚举 `PushRefUpdate` / `PushRefUpdateKind` 定义下沉至 `libra-protocol`，`command::push` re-export。
    5. `src/internal/protocol/local_push_git.rs:19` → `crate::command::index_pack_v2` → **Seam：** 通过 `LocalPushHost` trait / 函数指针注入或将无 CLI 依赖的 pack 索引函数下沉至 `libra-core`。
  - **`feature_lib`：** `0` 处真实根包反边（4 处均为 `libra-core::utils::{media, util}`，需转发 `fastcdc` feature）。
  - **跨 Crate 可见性与存储 Feature 测试门控（必须同步处理，且满足根包公开 API 零新增泄漏）：**
    - `src/internal/protocol/local_push.rs:35` 原为 `pub(crate) async fn apply_local_push_to_libra(...)`，由根包 `src/command/push.rs:1856` 调用；拆分后须在内部 crate `libra-protocol`（`publish = false`）内提升为 `pub`，**但根包 `src/internal/mod.rs` 不得直接 `pub use libra_protocol as protocol;`**，而须通过薄兼容模块 `pub mod protocol` 仅重导出原有公开项，将 `apply_local_push_to_libra` 等跨 crate 内部项限定为 `pub(crate)` 重导出，确保根包对外稳定 `pub` API 零新增泄漏。
    - `src/internal/protocol/local_push.rs:566`（`#[cfg(all(test, feature = "storage-redb"))]`）与 `:987`（`#[cfg(all(test, feature = "storage-sqlite"))]`）含双存储门控单测；`crates/libra-protocol/Cargo.toml` 须声明并转发 `storage-sqlite`、`storage-redb`、`storage-queue`、`fastcdc` features，并纳入双后端测试矩阵。
  - **`test` 真实根包反边（35 处）：**
    - `git_client.rs:437,617,741,780` 与 `ssh_client.rs:3119,3285,3382,4614` 中的集成级命令测试调用 `crate::command::{clone, fetch, ls_remote, pull, push}` → 参照 `WSM-04` 的 `src/internal/ai_root_tests.rs` 范式，迁至根包 `src/internal/protocol_root_tests.rs`，保持 `(binary_id, test_name)` 双射审计可追踪。
    - `local_push.rs:996,1000`、`https_client.rs:791`、`local_client.rs:2237` 等测试使用 `crate::utils::test::{ChangeDirGuard, ConfigDbFixture, ScopedEnvVar, cwd_lock_guard, setup_with_new_libra_in}` → 将轻量测试护栏下沉至 `libra-core::utils::test_support` 或留在根 `protocol_root_tests.rs`。
- **受影响固定路径守卫与索引：**
  - `tests/compat/lfs_client_production_unwrap_guard.rs:22`（`src/internal/protocol/lfs_client.rs` → `crates/libra-protocol/src/lfs_client.rs`）
  - `tests/compat/compat_object_hash_parsing_guard.rs:20`（`src/internal/protocol/mod.rs` → `crates/libra-protocol/src/lib.rs`）
  - `tests/SRC_SERIAL_REGISTRY.tsv`（24 行）、`tests/SRC_SERIAL_CENSUS.tsv`（84 行）、`tests/INDEX.md`（lines 54-55, 79, 147, 194, 205-207）。

### 3. 候选 C：`src/command/cloud.rs` + `src/command/cloud/**` → `crates/libra-cloud`（`MEM16-05`）
- **规模与属性：** 12 文件，`51,216` 行（`prod=31,827`、`feature_lib=4,212`、`test=15,177`），`217` 个单元测试，`0` 个 doctest，`1` 个 `CARGO_MANIFEST_DIR` 命中（`src/command/cloud.rs:10789`），`92` 行 `SRC_SERIAL_REGISTRY.tsv`、`57` 行 `SRC_SERIAL_CENSUS.tsv`；外部调用方 `8` 文件（主要为 `src/cli.rs` 与 `tests/managed_cloud_*.rs`）。
- **三轴反边清单（扣除 `libra-core` 106+56+207 处与 `libra-ai` 13+4+34 处后）：**
  - **`prod` 真实根包反边（3 组）：**
    1. `cloud/{coverage,metadata,restore}.rs` → `crate::internal::protocol::namespace::*`（`REFS_NAMESPACES_PREFIX`、`list_namespace_refs_page_with_conn`、`parse_full_namespaced_refname`、`upsert_namespace_ref_with_conn`；5 处 `prod` + 1 处 `feature_lib` + 2 处 `test` 引用 `list_all_namespace_refs_with_conn` 于 `cloud/restore.rs:4668, 4788`）→ **由前置卡 `MEM16-04` 解决**（`libra-cloud` 直接依赖 `libra-protocol`）。
    2. `cloud.rs:1907` & `cloud/coverage.rs:9` → `crate::command::maintenance::{extend_object_references, parse_object_hash}` → **Seam：** 将这两个纯对象图遍历工具下沉至 `libra-core::utils::object_ext`（或 `libra-core::internal::object_graph`），`command::maintenance` 与 `libra-cloud` 共用。
    3. `cloud/restore.rs:24, 2593` → `crate::command::restore::{self as restore_cmd, RestoreArgs as RestoreWorktreeArgs}` 及 **`restore_cmd::execute_checked(restore_args).await`**（**非** `execute_safe`，由 Cloud 自行处理警告与输出渲染）→ **Seam：** 在 `libra-cloud` 定义 `WorktreeRestorePort` trait / 回调，由根 `src/command/cloud.rs` 薄包装注入 `crate::command::restore::execute_checked`，严格保持既有错误与输出语义。
  - **`feature_lib`：** 仅 1 处 `protocol::namespace::REFS_NAMESPACES_PREFIX`（`cloud/restore.rs:1344`），随 `MEM16-04` 自动解除。
  - **`test` 真实根包反边：**
    - `crate::utils::test::{ChangeDirGuard, ConfigDbFixture, ScopedEnvVar, setup_with_new_libra_in}`（含 `cloud.rs:3676`、`cloud/agent_capture.rs:297, 358` 的 `ConfigDbFixture`）及 `src/command/cloud.rs:10789` 的 `env!("CARGO_MANIFEST_DIR")`（需改为 workspace root 锚点）。
    - `cloud/restore.rs:4668, 4788` 的 `crate::internal::protocol::namespace::list_all_namespace_refs_with_conn`（随 `MEM16-04` 解除）。
- **对外公共模块与回调注入统一入口（必须保持一致）：**
  - 现有集成测试（`tests/managed_cloud_{snapshot,sync,restore,delete}.rs`、`tests/agent_cloud_tombstone_test.rs`、`tests/helpers/managed_storage_https_server.rs`、`tests/command/cloud_test.rs`）直接导入 `libra::command::cloud::{managed_snapshot, managed_sync, managed_restore, managed_delete, ...}`（注：`src/command/cloud.rs:49` 的 `mod agent_capture;` 原为私有模块，不对外公开重导出）。
  - 因此根包**保留 `src/command/cloud.rs` 薄包装模块**（而非直接 `pub use libra_cloud as cloud;` 别名）：
    1. 在 `src/command/cloud.rs` 中**仅重导出原有公开子模块与既有公开符号**（如 `managed_snapshot`, `managed_sync`, `managed_restore`, `managed_delete` 等；`agent_capture` 原为私有模块，保持不公开），逐项保留原有可见性，**不重导出新增的跨 crate seam 类型 `WorktreeRestorePort`**，保证外部集成测试的 `libra::command::cloud::*` 路径 100% 不变且根包公开 API 零新增泄漏；
    2. 在 `src/command/cloud.rs` 中保留 `execute` / `restore` 包装入口，构造并注入调用 `crate::command::restore::execute_checked` 的 `WorktreeRestorePort` 实现，使 CLI 调用点与公共模块路径完全一致。
- **受影响固定路径守卫与索引：**
  - `tests/storage_concurrency_stress_test.rs:1000`（`EXEMPT_FILES`: `"src/command/cloud/managed_restore.rs"` → `"crates/libra-cloud/src/managed_restore.rs"`）
  - `tests/agent_capture_migration_test.rs:1014`（`include_str!("../src/command/cloud/sync.rs")` → `"../crates/libra-cloud/src/sync.rs"`）
  - `tests/command/restore_test.rs:3376`（`"src/command/cloud/restore.rs"` → `"crates/libra-cloud/src/restore.rs"`）
  - `tests/compat/agent_architecture_guard.rs:349, 367, 11246`（`"src/command/cloud/agent_capture.rs"` → `"crates/libra-cloud/src/agent_capture.rs"`）
  - `tests/compat/compat_object_hash_parsing_guard.rs:30`（`"src/command/cloud.rs"` → `"crates/libra-cloud/src/lib.rs"`）
  - `tests/SRC_SERIAL_REGISTRY.tsv`（92 行）、`tests/SRC_SERIAL_CENSUS.tsv`（57 行）、`tests/INDEX.md`（lines 40-43, 241-242）。
- **Feature 转发矩阵：** `libra-cloud` 需转发 `storage-sqlite`、`storage-redb`、`storage-queue`、`test-live-cloud`。

---

## 四、 锁定后的 Phase 2 无环 DAG 与串行合并窗口

```mermaid
flowchart LR
    M01["MEM16-01: 默认并发兜底"] --> M06["MEM16-06: 16G 端到端验收 (构型 A)"]
    M02["MEM16-02: 本审计报告"] --> DEP2{"DEP-MEM16-02 Go 签发"}
    DEP2 --> M03["MEM16-03: crates/libra-migrate (81.9k, --all-features 减重)"]
    DEP2 --> M04["MEM16-04: crates/libra-protocol (29.7k, 默认减重)"]
    M04 --> M05["MEM16-05: crates/libra-cloud (51.2k, 默认减重)"]
    M03 --> M06
    M05 --> M06
```

- **真实架构依赖边：** 仅 `MEM16-04 -> MEM16-05` 一条（因 `cloud` 依赖 `protocol::namespace`）；`MEM16-03` 与 `MEM16-04`/`MEM16-05` 架构上完全独立。
- **写集串行合并窗口：** `MEM16-03`、`MEM16-04`、`MEM16-05` 均修改根 `Cargo.toml` / `Cargo.lock`（且 `MEM16-03` 与 `MEM16-05` 均修改 `tests/storage_concurrency_stress_test.rs`），合入 `main` 时须按序串行 rebase/merge（建议顺序：`MEM16-03` → `MEM16-04` → `MEM16-05`）。
- **无未识别循环依赖：** 全部新 crate 仅单向依赖 `libra-model` / `libra-core` / `libra-ai`（以及 `libra-cloud -> libra-protocol`），根 `libra` 统一处于最顶层。

---

## 五、 可复现人工核验入口与编译/AST 守卫命令

本节定位为**人工与自动化联合复核入口**（以 `rg`/`wc`/`sed` 逐候选定位反边、行号与守卫——**凡命中 `use crate::{` 须人工展开读至对应闭合 `;` 逐项核对组内全部符号**——并以 Rust 编译器 `cargo check` 三种 feature 矩阵 + 仓库既有 `syn` AST 守卫作为最终真源，不依赖手工正则解析器）：

```bash
# 1. 候选模块与根 src/ 源码行数分布（完整 551,244 行 vs 剔除 migrate.rs 后 469,357 源码行近似）
find src -name '*.rs' -print0 | xargs -0 wc -l | tail -n 1
wc -l src/storage/migrate.rs src/git_protocol.rs src/lfs_structs.rs
find src/internal/protocol -name '*.rs' -print0 | xargs -0 wc -l | tail -n 1
find src/command/cloud.rs src/command/cloud -name '*.rs' -print0 | xargs -0 wc -l | tail -n 1

# 2. 候选 A（migrate.rs）：双特性门控、直接与分组 crate:: 导入、SQL include_str!、23 处 --exact 选择器与 hooks 纯 libra-ai 实现
sed -n '1,10p' src/storage/mod.rs
rg -n "crate::command::|use crate::\{" src/storage/migrate.rs
sed -n '598,622p' src/command/hooks.rs
rg -n "include_str!" src/storage/migrate.rs
rg -n -B 3 -A 2 "storage::migrate::tests::" src/storage/migrate.rs

# 3. 候选 B（protocol）：全量 crate:: 导入与真实根包反边、跨 crate 可见性与双存储/fastcdc 门控
rg -n "crate::(command|git_protocol|lfs_structs|utils::test)|use crate::\{" src/internal/protocol/
rg -n "apply_local_push_to_libra" src/
rg -n 'feature = "storage-|feature = "fastcdc"' src/internal/protocol/

# 4. 候选 C（cloud）：全量分组导入与真实根包反边（protocol::namespace 8 处、command::maintenance、command::restore::execute_checked、utils::test、CARGO_MANIFEST_DIR）
rg -n "internal::protocol::namespace|command::(maintenance|restore)|restore_cmd::|ConfigDbFixture|utils::test::|CARGO_MANIFEST_DIR|use crate::\{" src/command/cloud.rs src/command/cloud/

# 5. CI、[[bin]] libra-migrate、AST 豁免、固定路径 compat/集成测试守卫与逐候选 SRC_SERIAL TSV 行数
sed -n '215,219p' Cargo.toml
sed -n '384,388p' .github/workflows/base.yml
rg -n "libra[-_]migrate|src/storage/migrate|src/internal/protocol|src/command/cloud" Cargo.toml .github/workflows/ tests/ --glob '!*.tsv'
for p in "^src/storage/migrate\.rs" "^src/internal/protocol/" "^src/command/cloud"; do
  printf "%s -> REGISTRY=%s CENSUS=%s\n" "$p" \
    "$(rg -c "$p" tests/SRC_SERIAL_REGISTRY.tsv || echo 0)" \
    "$(rg -c "$p" tests/SRC_SERIAL_CENSUS.tsv || echo 0)"
done

# 6. 编译器三 feature 矩阵与 syn AST 守卫真源校验（供 MEM16-03..05 实施前后对照）
cargo check --offline --workspace --all-targets
cargo check --offline --no-default-features --features storage-redb,storage-queue --workspace --all-targets
cargo check --offline --no-default-features --features storage-sqlite,storage-redb,storage-queue --workspace --all-targets
cargo nextest run --offline --no-default-features --features storage-sqlite,storage-redb,storage-queue --test storage_concurrency_stress_test -E 'test(=syn_ast_per_callsite_storage_wiring_completeness_guard)'
```
