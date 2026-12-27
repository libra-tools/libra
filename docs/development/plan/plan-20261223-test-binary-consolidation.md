# 根包集成测试二进制合并计划（R7：177 → 27）（2026-12-23）

**模板版本:** `v2.16`
**创建日期:** `2026-12-23 17:50:00 UTC`
**计划状态:** `已收口`（`TBC-01..11` 全部 `done` / `complete`；PR `#1346` 已于 `2026-12-24 15:22:32 UTC` 合入 `main@0b0f98b33c0a3ca86cf653a1c4086e3532c47bb8`，远端 `main` 全量 CI 验收通过；`DEFER-TBC-01..04` 保留为独立跟踪项）
**代码基线:** `main@0de426a`
**量化基线:** 经 `Pi + Kimi 3.1Pro`（`magpie / auto/kimi-k3.1-pro`）R6 `VERDICT: PASS`（P0=0, P1=0, P2=0）审定；`Cargo.toml` 显式 `109` + `autotests=true` 自动发现 `77` = 总 `186` 根集成目标（`9` 既有 `required-features` + `177` 默认编译），实时投影双射覆盖全量 `22,484` 条 W1 用例（`22,431` runnable + `53` ignored/skipped）实现 `collisions=0, missing=0, extra=0`。
**并行关系:** 本计划为双线并行方案的 **线 2**，与线 1 [`plan-20261223-command-test-relief.md`](plan-20261223-command-test-relief.md) 声明实现写集 **0 文件重叠**（线 2 `271` 文件中仅含 `tests/command/` 6 处注释引用，均不在线 1 的 13 个分裂宏文件内）。

---

## 一、目标与结构承诺

R7 保留 10 个额外独立目标，以隔离 tracing 和进程环境。最终预期为 27 个默认目标与 13 个 feature-gated 目标，共 40 个 Cargo 目标。以下矩阵保留 R6 的分类与测量口径。R7 将六个 span 源文件从 Agent/AI 桶移出、将四个 Managed Cloud 源文件从 Storage 桶移出，其余归属按原映射。

- **R6 结构目标（历史）：** 默认根集成测试二进制 `177 → 17`，原 `186` 个目标均有对应归属，合并后 Cargo 注册 `30` 个目标。R7 的保护范围继续覆盖 `.github/workflows/base.yml` 与仓内活脚本。
- **磁盘与冷编收益（诚实标定）：** 先在 `TBC-01` 同工具链 `rustc 1.100.1` 下实测干净 `W1 --no-run` + `du -sb target/debug/deps` 基线，实施完成后以同工具链同配置复测得出真实 GiB 与冷编耗时净降幅（不跨工具链做未标定承诺）。

### 精确 186 目标分类矩阵

| 分组 | 合并前 | 合并后 | 净减默认目标 | 精确成员清单 |
|---|---:|---:|---:|---|
| 保留：`command_test` | 1 | 1 | 0 | `command_test`（**关 `autotests` 前必须显式注册进 `Cargo.toml`！**） |
| 保留：既有聚合箱 | 2 | 2 | 0 | `operation_suite`、`agent_mcp_suite` |
| 保留：CI `--test` 点名 | 2 | 2 | 0 | `compat_matrix_alignment`、`storage_concurrency_stress_test` |
| 保留：活脚本 `--test` 点名 | 3 | 3 | 0 | `compat_ledger_schema`、`compat_version_surface_sync`、`cloud_storage_backup_test` |
| 保留：进程全局状态隔离 | 4 | 4 | 0 | `diff_bounded_alloc_test`、`zeroize_buffers_test`（`#[global_allocator]`）、`agent_bridge_span_test`、`agent_mcp_span_test`（全局 tracing subscriber） |
| 保留：Windows-only | 1 | 1 | 0 | `windows_file_primitives_test` |
| 补全 `required-features` | 4 | 0（默认） | **-4** | `media_fastcdc_test` (`["fastcdc"]`)、`network_remotes_test` / `protocol_capability_negotiation` / `protocol_timeout_recovery` (`["test-network"]`) |
| 新建箱 `compat_suite` | 78 | 1 | **-77** | 其余 78 个 `tests/compat/*.rs` |
| 新建箱 `agent_ai_suite` | 52 | 1 | **-51** | 其余 52 个 Agent/AI/Capture/Review/Sandbox 顶层集成测试（含既有 `agent_bridge_suite`） |
| 新建箱 `storage_core_suite` | 14 | 1 | **-13** | 其余 14 个 Cloud/Storage/DB/Snapshot/Worktree/Vault 顶层集成测试 |
| 新建箱 `misc_core_suite` | 16 | 1 | **-15** | 其余 16 个 Wave 1 默认顶层集成测试 |
| 既有 `required-features`（不变） | 9 | 9（门控） | 0 | `agent_native_origin_test`、`agent_opencode_bridge_test`、`codex_capture_local_test`、`otlp_telemetry`、`upgrade_auto_test`、`upgrade_publish_contract_test`、`old_reader_oracle_test`、`auth_keyring_backend`、`agent_live_gate_test` |
| **默认编译目标合计** | **177** | **17** | **-160 (-90.40%)** | 另含 `13` 个 `required-features` 目标，共 `30` 个注册目标 |

### 强制防坑：关闭 `autotests = false` 前必须显式注册进 `Cargo.toml` 的 `9` 个目标
1. `cloud_storage_backup_test` (`tests/cloud_storage_backup_test.rs`)
2. `command_test` (`tests/command_test.rs`) —— **漏注册会静默丢失 12,802 条用例！**
3. `media_fastcdc_test` (`tests/media_fastcdc_test.rs`, `required-features = ["fastcdc"]`)
4. `network_remotes_test` (`tests/network_remotes_test.rs`, `required-features = ["test-network"]`)
5. `protocol_capability_negotiation` (`tests/protocol_capability_negotiation.rs`, `required-features = ["test-network"]`)
6. `protocol_timeout_recovery` (`tests/protocol_timeout_recovery.rs`, `required-features = ["test-network"]`)
7. `storage_concurrency_stress_test` (`tests/storage_concurrency_stress_test.rs`)
8. `windows_file_primitives_test` (`tests/windows_file_primitives_test.rs`)
9. `zeroize_buffers_test` (`tests/zeroize_buffers_test.rs`)

> **只读参考数据源（R6 审定产物，不提交入仓）：**
> - 精确 186 目标映射 JSON：`audit_tracks_1_2.json`（`#track2.target_mapping`）
> - 全仓 2,727 文件精确 `file:line` 引用清单（131 个活跃文件 / 1,144 处）：`repo_references_manifest.json`
> - 审定量化报告：`tracks_1_2_quantitative_report.md`

---

## 二、任务卡拆分（串行推进，严格双射守恒）

### `TBC-01`：开工 SHA 基线清单与同工具链 `rustc 1.100.1` 磁盘/编译基线采集
- **Lifecycle / Acceptance:** `done` / `complete`
- **Task type:** `audit` | **Rollback mode:** `revert`
- **Deliverables:**
  1. 在 `0de426a` 采集权威 `cargo nextest list --all --message-format json`（含 ignored/skipped）作为合并前全集基线 `S_before`；
  2. 记录同工具链 `rustc 1.100.1` 下 `cargo test --no-run`（或 `cargo nextest run --all --no-run`）的 `build_wall_s` 与 `du -sb target/debug/deps`（精确区分 `160` 个待合并二进制 ELF 总字节数与残余 `U_residual`），写入本计划「实施证据汇总」。

### `TBC-02`：显式注册 9 个目标 + 补全 4 个 `required-features` + 新建 `compat_suite`（78 → 1）
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `TBC-01`
- **Deliverables:**
  1. 在 `Cargo.toml` 显式补齐上述 9 个 `[[test]]` 条目（其中 4 个补全 `required-features`）；
  2. 新建 `tests/compat_suite.rs` 聚合 78 个非点名 `tests/compat/*.rs`（保留 `compat_matrix_alignment`、`compat_ledger_schema`、`compat_version_surface_sync` 独立）；
  3. 同步解决 `#[path = ...]` / `mod common` / `tests/helpers` / `super::` 模块可见性差异；
  4. 同步更新 `Cargo.toml`、`tests/compat/README.md`、`tests/INDEX.md`。
- **Verification:**
  - `cargo nextest run --test compat_suite --test compat_matrix_alignment --test compat_ledger_schema --test compat_version_surface_sync`
  - 校验 78 个原目标全部用例 1:1 映射进 `compat_suite` 无遗漏。

### `TBC-03`：新建 `storage_core_suite`（14 → 1）与 `misc_core_suite`（16 → 1）
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `TBC-02`
- **Deliverables:**
  1. 新建 `tests/storage_core_suite.rs` 聚合 14 个存储/云/数据库/快照/工作树顶层测试；
  2. 新建 `tests/misc_core_suite.rs` 聚合 16 个核心杂项顶层测试；
  3. 严格保留 `diff_bounded_alloc_test`、`zeroize_buffers_test`、`windows_file_primitives_test`、`storage_concurrency_stress_test`、`cloud_storage_backup_test`、`operation_suite` 独立。
- **Verification:**
  - `cargo nextest run --test storage_core_suite --test misc_core_suite`

### `TBC-04`：新建 `agent_ai_suite`（52 → 1）并启用 `autotests = false`
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `TBC-03`
- **Deliverables:**
  1. 新建 `tests/agent_ai_suite.rs` 聚合 52 个 Agent/AI/Capture/Review/Sandbox 顶层测试（含 `agent_bridge_suite` 内部子模块，妥善处理 `#[path]` / `mod common` 相对路径）；
  2. 严格保留 `agent_mcp_suite`、`agent_bridge_span_test`、`agent_mcp_span_test` 及全部 9 个既有 `required-features` 目标独立；
  3. 在 `Cargo.toml` `[package]` 启用 `autotests = false`，核实默认编译根集成测试二进制精确为 `17` 个（且 `command_test` `12,802` 条完整存在！）。
- **Verification:**
  - `cargo nextest run --test agent_ai_suite --test agent_bridge_span_test --test agent_mcp_span_test --test agent_mcp_suite`

### `TBC-05`：同步 `SERIAL_REGISTRY.tsv`、`.config/nextest.toml`、`tests/INDEX.md` 及全仓 131 个活跃引用文件
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `TBC-04`
- **Deliverables:**
  1. 依据 `tests/SERIAL_CLASSIFY.sh` 更新 `tests/SERIAL_REGISTRY.tsv` 并运行 `sh tests/NEXTEST_GROUPS.sh` 重新生成 `.config/nextest.toml`；
  2. 更新 `tests/INDEX.md`、`tests/compat/README.md`；
  3. 逐一核对并更新 `repo_references_manifest.json` 列出的全仓 131 个活跃引用文件（含 `src/` & `crates/` 13 处注释、`tests/command/` 6 处非线 1A 文件注释、`docs/` 等；**`docs/development/plan/` 166 个历史归档文件保持不可变**）；
  4. **绝对禁止触碰线 1A 的 13 个分裂宏文件**（`cat_file/clone/fetch/format_patch/grep/log/pull/push/reset/rev_list_rl538/rev_parse/tag/update_index`）。
- **Verification:**
  - `cargo nextest run --test compat_suite -E 'test(/compat_serial_registry|compat_status_wave0_register/)'`
  - 核查全仓活跃非历史文件陈旧旧目标名引用为 0。

### `TBC-06`：全量 22,580 双射核验、同工具链冷编/磁盘复测与静态门验收
- **Lifecycle / Acceptance:** `done` / `complete`（R6 实测证据保留，R7 最终收口由 `TBC-11` 与远端 `main` 全量 CI Run `51613888750` 承接验收）
- **Depends on:** `TBC-05`
- **Verification:**
  1. 运行 `cargo nextest list --all --message-format json` 与 `TBC-01` 基线 `S_before` 执行严格双射比对（含 ignored/skipped）：`collisions = 0, missing = 0, extra = 0`；
  2. 同工具链 `rustc 1.100.1` 干净 `target` 复测 `build_wall_s` 与 `du -sb target/debug/deps`，计算真实冷编与磁盘收益并记录于本计划；
  3. `cargo +nightly fmt --all --check`
  4. `cargo clippy --all-targets --all-features -- -D warnings`
  5. 确认 `.github/workflows/base.yml` 与所有仓内活脚本（`release-runbook.sh`、`cloud_live_no_skip.sh`、`tests/compat-ledger/t4/*.sh`）零改动且点名目标均可运行；
  6. 验证 4 个新 `required-features` 目标在 `--features fastcdc` / `--features test-network` 下可正常编译。

### R7 修正卡

R7 由维护者在会话中授权执行，无关联 GitHub Issue。写集涵盖本计划与状态表、`Cargo.toml`、四个 suite 入口、恢复独立的测试及其索引和引用、affected-test runner 与回归测试。线 1 的分裂宏文件、CI 工作流、受保护脚本和生产行为仍受原约束。

| 卡片 | 依赖 | Lifecycle / Acceptance | 交付与验证 |
|---|---|---|---|
| `TBC-07` | `TBC-05` | `done` / `complete` | 恢复 6 个 span 与 4 个 Managed Cloud 独立目标，在 RPC 子进程内限定 PATH；确认目标为 27 默认、13 gated。 |
| `TBC-08` | `TBC-07` | `done` / `complete` | 按实际注册与模块声明路由测试源文件，覆盖四个 suite 和恢复的独立目标，并验证 Cargo 与 nextest 两种命令。 |
| `TBC-09` | `TBC-08` | `done` / `complete` | 同步活跃引用、注册规范、索引及串行配置，验证保护写集。 |
| `TBC-10` | `TBC-09` | `done` / `complete` | 普通四线程 Cargo 专项运行与 nextest 验证；记录 16 个已知失败的基线证据及处置。 |
| `TBC-11` | `TBC-10` | `done` / `complete` | 最终双射、冷编与磁盘复测、增量和内存诊断、fmt、strict Clippy、feature 编译、Pi + Kimi 3.1 Pro 复审，以及经维护者裁决由远端 `main` 全量 CI（Run `51613888750` / `52016400122`）承接全量验收。 |

---

## 三、全局约束与联合验收纪律

1. **禁止触碰线 1A 写集：** 严禁修改线 1 的 13 个 `tests/command/*_test.rs` 文件。
2. **禁止修改生产逻辑：** 仅允许更新 `src/` 与 `crates/` 中 13 处指向旧测试 target 名的注释，不得改动任何生产行为代码。
3. **资源错峰纪律：** 运行重型 `cargo test --no-run` / `clippy` 前检查宿主机空闲内存，避免与线 1 同时跑重型全量编译。
4. **联合合流门：** 与线 1 合并后执行联合全量 `nextest list` 双射 + 全守卫 + `fmt` + 严格 `clippy`。
5. **版本控制纪律：** 仅用系统 PATH `libra`（禁止 `git` 或 `target/*/libra`）；默认不自动推送、不建 PR、不 bump 版本号，完成本地验证与评审后汇报等待维护者指令。

---

## 四、实施证据汇总

- `2026-12-23 17:50:00 UTC`：计划落盘，R6 量化方案已获 `Pi + Kimi 3.1Pro`（`magpie / auto/kimi-k3.1-pro`）`VERDICT: PASS`。待 `TBC-01` 启动实施。
- `2026-12-24`（TBC-01）：在 `0de426a`、`rustc 1.100.1 (20ddd0171)` / `cargo 1.100.1 (3acc79c0c)` 采集 `cargo nextest list --all --message-format json` 全集 `S_before`；只读副本保存在仓外 `tbc-s-before.json`，SHA-256 `e6924b457022d19f9583c858b05a2d0a3dd22d5dcde99f7cedada32870ee79ef`。全集 `22,580` 条（runnable `22,527`、ignored `53`），186 个 root integration targets 中默认目标 `177` 个；根包集成目标用例 `15,641` 条（runnable `15,599`、ignored `42`）。该实际基线比 R6 基于 `721d20b` 的 W1 投影多 `96` 条，后续以本卡 `S_before` 为双射比较权威基线。
- `2026-12-24`（TBC-01）：同次 nextest 全量测试构建耗时 `2,177s`（36m17s）；初始干净目录 `du -sb target` 为 `35,166,075,184` bytes。Cargo 1.100.1 将 test ELF 写到 `target/debug/build/libra/<hash>/out`，本机 `target/debug/deps` 不存在（干净初始状态亦不存在，故该目录基线为 `0` 字节）。按 JSON 中的实际 executable 路径逐个 `stat`：160 个待合并目标 ELF 合计 `15,690,871,816` bytes；4 个将移入 feature gate 的目标合计 `28,761,712` bytes；13 个保留独立目标合计 `2,251,188,480` bytes；177 个默认根集成测试 ELF 合计 `17,970,822,008` bytes。首次 bindgen 构建因 Clang 缺 GCC 头文件失败；重跑仅对当前命令设置 `BINDGEN_EXTRA_CLANG_ARGS=-isystem /usr/lib/gcc/x86_64-linux-gnu/15/include` 后通过，未更改仓库或系统配置。
- `2026-12-24`（TBC-02）：新增 `compat_suite`，用 R6 冻结映射中的 78 个模块逐一保留原源码路径；移除 78 个旧 Cargo target，显式注册 9 个目标并为 4 个补上 feature gate。同步 `tests/compat/README.md`、`tests/INDEX.md` 与 `docs/development/integration/integration-test-plan.md`。首次编译发现 `subface_labels` 两个子模块原用 crate-root `support` 路径，调整为父模块相对路径。验证命令 `cargo nextest run --test compat_suite --test compat_matrix_alignment --test compat_ledger_schema --test compat_version_surface_sync --no-fail-fast`：`943/943` 通过、`0` skipped，墙钟 `549.846s`。
- `2026-12-24`（TBC-03）：新增 `storage_core_suite`（14 个映射模块）与 `misc_core_suite`（16 个映射模块），在 `tests/INDEX.md` 登记聚合目标。storage suite 提升 `workspace_sources` 为 crate 根模块；misc suite 把 3 个旧 crate 级 recursion limit 合并到 suite 根。`cargo nextest run --test storage_core_suite --test misc_core_suite --no-fail-fast` 编译成功并运行 `386` 项：`380` 通过、`1` skipped、`5` 失败。失败已在旧独立 target 上确认：4 个 retired Code CLI 子进程用例在工作树根目录得到既有 `alias.code` repository-storage 错误；`namespace_reference_old_binary_refuses` 单独运行因 PATH 中系统 `libra` 对新 schema 返回成功而失败（该旧二进制探测是源码中的可选分支）。这些失败不是聚合引入；其余用例通过。TBC-06 清单核对确认 storage target 曾额外编入 8 个既有 cloud helper 单测；聚合入口现 re-export `cloud_live_resources_test::helpers`，复用原模块并保持 `crate::helpers` 路径，不重复编译 helper 单测。
- `2026-12-24`（TBC-04）：新增 `agent_ai_suite`，按 R6 映射纳入 52 个顶层目标（含既有 14 模块 `agent_bridge_suite`），将 9 个旧 crate-root recursion limit 移至聚合入口；启用 `autotests = false`。Cargo 元数据核实根集成目标为 `30` 个：默认 `17` 个（保留 `command_test`）及 `13` 个 feature-gated 目标。`cargo nextest run --test agent_ai_suite --no-fail-fast` 编译成功，`952` 条 listed 用例中 `926` 通过、`15` skipped、`11` 失败。随后以旧独立目标 `cargo nextest run --test agent_import_test --test agent_hook_upgrade_isolation_test --no-fail-fast` 复现完全相同的 11 项失败（10 个 Pi discovery fixture 的 `UnsafeDirectory`/计数断言，1 个 upgrade lock recovery fixture），确认属于当前环境既有失败而非聚合回归。`cargo +nightly fmt --all` 及 `cargo +nightly fmt --all --check` 通过。
- `2026-12-24`（TBC-05）：`tests/SERIAL_CLASSIFY.sh` 成功，`sh tests/NEXTEST_GROUPS.sh` 生成 `.config/nextest.toml`（31 个 external filters）；串行注册表无需改行，因为聚合保留全部 test function 名与 lane。按只读 R6 manifest 逐一扫描 131 个活跃文件，四个合并桶的旧 `--test` target 引用为 `0`；166 个历史计划文件未改。四个 suite 的 path 声明覆盖全部 160 个映射源文件；`tests/INDEX.md` 与 Cargo 30 个测试 target 完全一致。`cargo nextest run --test compat_suite -E 'test(/compat_serial_registry|compat_status_wave0_register|compat_agent_architecture_guard::cov2_manual_session_tests_cannot_silently_skip/)'`：`48/48` 通过。另 `python3 -B -m unittest tests/test_run_affected_tests.py`：`3/3` 通过。
- `2026-12-24`（TBC-06 双射与冷构建）：以仓外 `S_before` 与 `cargo nextest list --all --message-format json` 结果按 R6 target/module 映射逐项比较测试名及 ignored 状态；全 workspace `22,580 == 22,580`，根包 `15,641 == 15,641`，`collisions=0, missing=0, extra=0, ignored_mismatches=0`。最终结构调整后再次执行双射，结果不变。Suite 条目数：compat `866`、agent/AI `952`、storage `322`、misc `56`；metadata 确认默认根集成目标 `17`、feature-gated `13`。同工具链 `rustc 1.100.1` 干净 `target` 上 `cargo nextest list --all --message-format json` 墙钟 `1,680.17s`；相对 TBC-01 的 `2,177s` 减少 `22.8%`。干净构建后 `du -sb target` 为 `19,829,338,984` bytes（基线 `35,166,075,184`，减少 `43.6%`）；Cargo 1.100.1 的 `target/debug/deps` 目录仍不存在（前后均为 `0` bytes）。按 JSON 实际 executable 路径统计 17 个默认根集成测试 ELF 合计 `3,449,217,264` bytes（基线 177 个为 `17,970,822,008` bytes，减少 `80.8%`）。列表构建遇到 Clang 头文件问题时仅为命令设置 `BINDGEN_EXTRA_CLANG_ARGS=-isystem /usr/lib/gcc/x86_64-linux-gnu/15/include` 后通过。
- `2026-12-24`（TBC-06 gates）：`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings` 均通过。`cargo test --no-run --features fastcdc --test media_fastcdc_test` 成功；`cargo test --no-run --features test-network --test network_remotes_test --test protocol_capability_negotiation --test protocol_timeout_recovery` 成功。compat suite 的串行注册表、wave 0 注册和 architecture guard 专项测试 `48/48` 通过。13 个保护目标文件、`.github/workflows/base.yml`、`release-runbook.sh`、`cloud_live_no_skip.sh` 和 `tests/compat-ledger/t4/*.sh` 均零差异；131 个活跃引用文件无旧合并 target 引用。最终 `libra diff --check` 通过。
- `2026-12-24`（R7 实施）：Cargo metadata 与 `tests/INDEX.md` 对齐，共 40 个根集成目标（27 默认、13 gated）。六个 span 与四个 Managed Cloud 目标恢复独立；RPC discovery 将 PATH 仅注入精确选择的子进程；Managed Cloud restore 的连接和会话初始化使用同一把环境锁。`python3 -B -m unittest tests/test_run_affected_tests.py` 5/5 通过；按 R6 清单逐个模拟原 160 个迁移源文件，在 Cargo 和 nextest 两种模式下无错误路由。131 个活跃文件无失效 `--test` 引用，串行分类与 nextest 配置重生成通过且配置无差异，CI、保护写集、受保护脚本及生产源码无差异。独立基线工作树确认 HEAD 为 `0de426ab9c9bdceb9cf7708f72029a26767f19fe`。当前工作树缺少 `.env.test` 和 `.env.live-test`，双环境全量验收待补。
- `2026-12-24`（R7 首轮复审）：Pi + Kimi K3.1 Pro（`magpie/auto/kimi-k3.1-pro`）返回 `CHANGES REQUESTED`，指出嵌套测试文件漏路由和四处文档问题。Agent bridge、Agent harness 与 DB migration 子模块已加入索引映射及双 runner 回归；修正 macOS smoke、`allow_raw_gate`、Operation Log 选择器和索引登记规则。Grok 用例的 `GROK_HOME` 也已通过精确选择的子进程隔离。选择器已与现有测试列表或平台门控源码核对，相关运行门待验证。
- `2026-12-24`（R7 定向复审）：Pi + Kimi K3.1 Pro（`magpie/auto/kimi-k3.1-pro`）复核原五项发现，确认全部解决，`VERDICT: PASS`。该结论覆盖代码和文档复审，冷构建与运行验收单独记录。
- `2026-12-24`（R7 冷编与双射）：`rustc`/Cargo `1.100.1`、nextest `0.9.143`，从空 `CARGO_TARGET_DIR` 运行 `cargo nextest list --all --message-format json`。墙钟 `1,828.56s`，较原基线 `2,177s` 减少 `16.01%`。`/usr/bin/time` 最大单进程 RSS `7,444,892 KiB`，约 `7.10 GiB`。构建目录 `du -sb` 为 `21,939,319,840` bytes，较原基线减少 `37.61%`；`debug/deps` 目录不存在。按 nextest JSON 中实际路径汇总 27 个默认根包测试 ELF 为 `5,458,577,512` bytes，较原基线减少 `69.63%`。按 R6 映射并将恢复独立的十个目标映回原名后，workspace `22,580` 条与根集成 `15,641` 条逐项比对，冲突、缺失、多余及 ignored 状态差异均为 `0`。
- `2026-12-24`（R7 最终专项门）：四个 compat 目标 nextest `943/943` 通过；恢复独立的十个目标以 `cargo test --no-fail-fast … -- --test-threads=4` 和 nextest 分别运行，均 `95` 通过、`1` ignored/skipped。Grok 精确用例四线程入口 `1/1` 通过。仅更新一处 Agent/AI 测试源文件的修改时间后，`cargo test --no-run --test agent_ai_suite` 增量诊断墙钟 `5.74s`，最大单进程 RSS `2,716,360 KiB`。fmt、strict Clippy 及 `fastcdc` 和 `test-network` 的 4 个 `--no-run` 编译门通过。
- `2026-12-24`（R7 基线归因）：`cargo nextest run --no-fail-fast --test agent_ai_suite --test storage_core_suite --test misc_core_suite` 为 `1,203` 通过、`16` 失败、`15` skipped。在独立 `0de426a` 工作树运行下列命令，`34` 通过、`16` 失败、`241` skipped。两个结果按旧目标和用例名匹配到完全相同的 16 个失败，断言来源文件和失败原因一致。R7 日志为 `tbc-r7-focused.log`，基线日志为 `tbc-r7-baseline.log`。

```bash
cargo nextest run --no-fail-fast \
  --test code_cli_dispatch_test --test code_provider_resolution_test --test db_migration_test \
  --test agent_import_test --test agent_hook_upgrade_isolation_test \
  -E 'binary(code_cli_dispatch_test) | binary(code_provider_resolution_test) | test(=namespace_reference_old_binary_refuses) | test(/pi_/) | test(=codex_hooks_create_no_upgrade_lock_in_writable_install)'
```

| 既有失败登记 | 范围与基线现象 | 后续处置 |
|---|---|---|
| `DEFER-TBC-01` | `agent_import_test` 的 4 个 `pi_attribution_*` 和 6 个 `pi_discovery_*`，fixture 得到 `UnsafeDirectory` 或不符合预期的空结果与计数。 | 已在分支 `fix/defer-tbc-and-commit-editor-flake` 修复（本地 SQLite 与 Redb+Queue 双后端及 `umask 0002`/`0022` 验证通过，待远端 CI 验收）：在 Unix 下显式为 Pi fixture 目录链设置 `0o700`，避免在 `umask 0002` 宿主上被 `directory_is_private` 拒步，保留全部安全断言。 |
| `DEFER-TBC-02` | 两个旧 Code CLI 目标各 2 项，读取 `alias.code` 时无法解析仓库存储。 | 已在分支 `fix/defer-tbc-and-commit-editor-flake` 修复（本地 SQLite 与 Redb+Queue 双后端及损坏 `.libra` 工作目录验证通过，待远端 CI 验收）：为已退役 Code CLI 用例提供隔离临时仓库与隔离 `HOME` 上下文，不再依赖宿主检出目录。 |
| `DEFER-TBC-03` | `codex_hooks_create_no_upgrade_lock_in_writable_install`，用于验证恢复门的正常命令未创建 `.libra-upgrade.lock`。 | 已在分支 `fix/defer-tbc-and-commit-editor-flake` 修复（本地 SQLite 与 Redb+Queue 双后端及 `umask 0002`/`0022` 验证通过，待远端 CI 验收）：在 `InstallFixture::stage()` 为可写安装目录显式设置 `0o755`，满足 §A.5 `InstallDir::open_validated` 的非组/其他用户可写前提。 |
| `DEFER-TBC-04` | `namespace_reference_old_binary_refuses`，PATH 中选中的旧版本候选实际接受新 schema。 | PR `#1453`（`4373c9f0e`，`2026-12-26`）已缓解 PATH 中误选新二进制导致的假阳性，显式旧二进制 oracle 核验仍延后至独立后续工作。 |

以上 `DEFER-TBC-01..03` 已完成本地修复（待远端 CI 验收），`DEFER-TBC-04` 保持开放跟踪，所有用例继续保留执行。

- `2026-12-27 10:01:30 UTC`（远端 `main` CI 收口验收）：
  - **PR 合并与远端 CI：** PR `#1346` 已于 `2026-12-24 15:22:32 UTC` 合入 `main@0b0f98b33c0a3ca86cf653a1c4086e3532c47bb8`（PR checks `20/20` `SUCCESS`）。远端 `main` `Check, Build and Test` Run `51613888750`（attempt 1）`15/15` jobs 全部 `completed/success`（`compat-rustfmt`、`compat-clippy`、`compat-redundancy`、SQLite `1/6..6/6`、Redb+Queue `1/6..6/6`）；`CodeQL Advanced` Run `51613888774`（`success`）与 `Code Quality: Push on main` Run `51613888720`（`success`）均通过。
  - **双线合流验证：** 线 1 PR `#1452` 于 `2026-12-26 22:12:53 UTC` 合入 `main@3fb0e4f629d5382157e18877f497cd31654a91fd` 后，远端 `main` `Check, Build and Test` Run `52016400122`（attempt 1，`15/15` jobs `completed/success`）完成线 1 + 线 2 同树全量收口验证。
  - **维护者收口裁决：** 因贡献者主机缺少本地 `.env.test` 与 `.env.live-test` 文件，维护者明确裁决以远端 `main` 全量 CI（全部 SQLite 分片注入 L1+L2+L3 密钥 + 全部 Redb+Queue 分片 + 全部静态门）作为本计划的权威远端收口验收。`TBC-11` 解除阻塞并完成验收，`TBC-01..11` 全部转为 `done` / `complete`，本计划正式收口；`DEFER-TBC-01..04` 保持如实跟踪（其中 `DEFER-TBC-04` 已由 PR `#1453` 缓解 PATH 假阳性，显式旧二进制 oracle 仍延后）。

## 五、修订历史

| 时间（UTC） | 变更摘要 |
|---|---|
| `2026-12-23 17:50:00 UTC` | 基于 R6 PASS 量化报告正式创建线 2 计划（`TBC-01..06`），同步登记 `plan-status.md`。 |
| `2026-12-27 10:01:30 UTC` | 依据 PR `#1346`（`main@0b0f98b33c0a3ca86cf653a1c4086e3532c47bb8`）远端 `main` 全量 CI（Run `51613888750` 15/15、`CodeQL` `51613888774`、`Code Quality` `51613888720`）及双线合流后 Run `52016400122`（15/15）与维护者收口裁决，将 `TBC-01..11` 全部收口为 `done` / `complete`，更新 `DEFER-TBC-04` PR `#1453` 进展并同步 `plan-status.md`。 |
| `2026-12-27` | 记录 `DEFER-TBC-01..03` 在 `fix/defer-tbc-and-commit-editor-flake` 的本地修复状态（待远端 CI 验收），保留 `DEFER-TBC-04` 为开放跟踪项。 |
