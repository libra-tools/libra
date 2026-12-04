# Libra 16 GB 内存开箱即用默认测试体验治理计划（2026-12-04）

**模板版本:** `v2.16`

**状态:** 实施中（`MEM16-01`/`MEM16-02` `in-progress` / `unverified`，`MEM16-03..06` `pending` / `unverified`；`pi` `codex/gpt-6-luna` R3 `VERDICT: PASS`，P0=0/P1=0/P2=0；2026-12-04 15:03 UTC 维护者已裁决 `DEP-MEM16-01` = **构型 A（保留 `gui` 在 `default`）** 并授权启动 `MEM16-01` 与 `MEM16-02`）。

**卡 ID 前缀说明:** 使用 `MEM16-`（16 GiB Out-of-the-Box Default Testing），与现有计划无冲突。

**计划关系:**
- **前置已完成计划：** [`plan-20261122-workspace-crate-split.md`](plan-20261122-workspace-crate-split.md)（`WSM-01..WSM-05` 全部 `done`）与 PR [#1066](https://github.com/libra-tools/libra/pull/1066)（`0888c48`，Hybrid debuginfo 对齐）。
- **关联 CI/存储契约：** `.github/workflows/base.yml`（含 `compat-offline-core`、`compat-redb-storage`、`compat-clippy`、`compat-rustfmt`、`compat-redundancy`）、`tests/NEXTEST_GROUPS.sh`、`.config/nextest.toml`、`tests/compat/serial_registry.rs`、`tests/storage_concurrency_stress_test.rs`。
- **与并发计划的写集边界：** 本计划任何卡开工前须按 `plan-status.md` 核对无进行中的 `Cargo.toml` / `src/storage/migrate.rs` / `src/command/cloud*` / `src/internal/protocol/**` 写集冲突。

---

## 一、 事实基线与统一测量口径（2026-12-04，`main` `b1586f6` / `0.30.806`）

### 1. 统一测量口径（本计划所有前后对比必须严格沿用）
- **宿主机与隔离环境：** Linux cgroup v2，`systemd-run --user --scope -p MemoryAccounting=yes`，干净隔离 `CARGO_TARGET_DIR`（每次实验前清空）。
- **单 Crate 冷编峰值口径：** `CARGO_INCREMENTAL=0`、`--offline`、`--jobs 1`，对指定 `-p <package>`（精确对应 `Cargo.toml` package 名：`libra-model`、`libra-core`、`libra-ai`、`libra-gui`、`libra` 及后续新增内部 crate）执行 `cargo test --offline -p <pkg> --lib --no-run --jobs 1`（默认 feature 集，或显式注明 `--no-default-features --features storage-sqlite`）；同时采集 cgroup v2 `memory.peak`（记为 `cg_peak`）与子进程树 `RUSAGE_CHILDREN.ru_maxrss`（记为 `maxrss`）。
- **16 GB 机器模拟全量构建/测试口径：** `MemoryHigh=12G`、`MemoryMax=14G`、`MemorySwapMax=1G`（扣除宿主机 OS/编辑器约 2–4 GiB 占用），记录 `rc`、`wall_s`、`du -sh <target>`、`memory.peak`、`memory.swap.peak`、`memory.events`（`high` / `oom` / `oom_kill`）。

### 2. 事实基线表（2026-12-04 实测于 `main` `b1586f6`）

#### 2.1 单 Crate 冷编基线（`--jobs 1`，`CARGO_INCREMENTAL=0`，默认 features）

| Package | cgroup `memory.peak` (`cg_peak`) | 子进程 `ru_maxrss` (`maxrss`) | 冷编耗时 | 事实结论 |
| :--- | ---: | ---: | ---: | :--- |
| `libra-model` | `0.325 GiB` | `0.405 GiB` | `1.39s` | 轻量底座 |
| `libra-core`（含 `storage/**`） | `4.011 GiB` | `3.612 GiB` | `361.09s` | 远低于 `6.5 GiB`，暂非第一瓶颈 |
| `libra-ai` | `4.679 GiB` | `4.379 GiB` | `179.29s` | 已达标 |
| `libra-gui` | `5.008 GiB` | `2.797 GiB` | `1242.82s` | GPUI/WGPU 依赖冷编极慢 |
| **根 `libra`** | **`8.164 GiB`** | **`6.642 GiB`** | `1118.58s` | **当前第一单点瓶颈**（`src/` 合计 **551,244 行**） |

#### 2.2 16 GB 模拟环境（`MemoryHigh=12G / MemoryMax=14G / MemorySwapMax=1G`）A/B 基线

| 构型 | 执行命令 | 结果 | 冷编耗时 | `target` 磁盘 | `cg_peak` | `maxrss` | `swap.peak` | `high` 限流 | `oom_kill` |
| :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **裸默认（现状）** | `cargo nextest run --workspace --offline --no-run`（24 核并发 + `gui`） | **换页死锁**（55m+ 中止） | `>55m` | — | `12.233 GiB` | — | `1.000 GiB`（满） | `12,571,502` | `0` |
| **Exp A** | 同上 + `CARGO_BUILD_JOBS=2`（保留 `gui`） | `24m54s Finished`（触 25m 看门狗） | `~24m 54s` | `29 GiB` | `12.005 GiB` | `6.752 GiB` | `1.000 GiB`（满） | `9,447` | `0` |
| **Exp B** | `CARGO_BUILD_JOBS=2` + 无 `gui`（`-p libra -p libra-model -p libra-core -p libra-ai --no-default-features --features storage-sqlite`） | **完整通过（`rc=0`）** | **`16m 42s`** | `27 GiB` | `12.008 GiB` | `6.521 GiB` | `0.860 GiB` | `7,855` | `0` |

### 3. 缺口登记（`GAP-MEM16-*`）
- **`GAP-MEM16-01`（默认并发无保护）：** `.cargo/config.toml` 当前仅有 `[env]`，无 `[build] jobs` 且无 `RUST_TEST_THREADS`；`tests/NEXTEST_GROUPS.sh` 生成的 `.config/nextest.toml` 无默认 `test-threads`。导致 16 GB 机器裸跑默认 `cargo test` 或 `cargo nextest run --workspace` 均按核数满并发而换页死锁。
- **`GAP-MEM16-02`（根 `libra` 仍重）：** 根 `src/` 仍达 `551,244` 行，冷编 `cg_peak = 8.164 GiB` / `maxrss = 6.642 GiB`，导致即便 `jobs = 2` 下双进程叠加仍触碰 `12 GiB` 限流线并吃进 `0.86–1.00 GiB` swap。其中 3 个主要大块合计 `161,800` 行：`src/storage/migrate.rs`（`81,887` 行）、`src/command/cloud*`（`51,216` 行）、`src/internal/protocol/**`（`28,697` 行），但各自对根包的完整反边与既有 `[[bin]] name = "libra-migrate"` / CI 契约尚未完成符号级审计。
- **`GAP-MEM16-03`（默认 `gui` 成本与验收口径耦合）：** 默认启用 `gui` 带来约 `8 分钟` 额外冷编耗时与 `2 GiB` 磁盘，但将 `gui` 移出 `default` 影响 `cargo install` / `release.yml` 行为，需维护者决策并区分两套验收门槛。

---

## 二、 架构决策记录（ADR）与全局工程约束

### ADR-MEM16-01：双默认命令并发保护（覆盖 `cargo test` 与 `cargo nextest run`）
- **决策：**
  1. 在 `.cargo/config.toml` 增加 `[build] jobs = 2`（控制 `cargo build`/`cargo test`/`cargo nextest` 编译并发；CI 与高配机通过 `CARGO_BUILD_JOBS` 环境变量无痛覆盖，`.github/workflows/base.yml` 已显式导出 `CARGO_BUILD_JOBS`）。
  2. 在 `.cargo/config.toml` `[env]` 增加 `RUST_TEST_THREADS = "4"`（不加 `force = true`），为裸跑 `cargo test` 的 libtest 运行期线程数兜底（用户导出 `RUST_TEST_THREADS` 或传 `-- --test-threads=N` 均可覆盖）。
  3. 在 `tests/NEXTEST_GROUPS.sh` 生成的 `.config/nextest.toml` `[profile.default]` 增加 `test-threads = 4`（CLI `--test-threads` 可覆盖），并在 `tests/compat/serial_registry.rs` 增加结构性断言锁定生成结果。
- **回滚：** 全部为声明式配置文件，单提交 `revert` 即可无损恢复。

### ADR-MEM16-02：先审计、后拆 crate，不预设未核验依赖图
- **决策：** `MEM16-02` 为严格只读审计门禁，必须对 `src/storage/migrate.rs`、`src/internal/protocol/**`、`src/command/cloud*` 的全部 `prod`/`feature_lib`/`test` 反边、既有 `[[bin]] name = "libra-migrate"`（`src/bin/libra_migrate.rs`、`required-features = ["storage-sqlite", "storage-redb"]`）、`.github/workflows/base.yml` `compat-redb-storage` job、`tests/INDEX.md`、`tests/storage_concurrency_stress_test.rs` AST 守卫及全部固定路径 `tests/compat/*` 完成清点。**只有在 `DEP-MEM16-02` 获批并回填精确依赖图/写集后，才可解锁 `MEM16-03..05`。**
- **既有 `[[bin]] libra-migrate` 契约保留原则：** 拆出 `crates/libra-migrate`（库 crate，`publish = false`）时，根 `Cargo.toml` 保留 `[[bin]] name = "libra-migrate"` 薄入口（调用 `libra_migrate::*`），保证 `base.yml`、`cargo build --bin libra-migrate`、feature 组合及发布二进制路径 100% 向后兼容；若 `MEM16-02` 审计发现需调整，须在审批时显式更新写集含 `.github/workflows/base.yml`。

### ADR-MEM16-03：区分双构型验收口径（与 `DEP-MEM16-01` 解耦）
- **决策：** `MEM16-06` 验收严格区分两种构型，避免未决的 `DEP-MEM16-01` 与量化门槛冲突：
  - **构型 B（若 `DEP-MEM16-01` 批准将 `gui` 移出 `default`）：** 16 GB 模拟环境（`12G/14G/1G`）裸跑默认命令须达成 `rc=0`、`oom_kill=0`、`swap.peak <= 128 MiB`、`high` 限流 = `0`、无换页死锁。
  - **构型 A（若 `DEP-MEM16-01` 决定保留 `gui` 在 `default`）：** 16 GB 模拟环境（`12G/14G/1G`）裸跑默认命令须达成 `rc=0`、`oom_kill=0`、无换页死锁，且 `cg_peak`、`swap.peak`、`high` 限流与耗时较 Exp A 基线（`~24m54s`、`swap=1.000 GiB`、`high=9,447`）显著下降；具体可接受余量由维护者基于实测数据签核。

### 全局工程约束
- 所有新增内部子 crate 强制 `publish = false`、`version.workspace = true`、`edition.workspace = true`，根包对外稳定 `pub` API 零新增泄漏。
- 生产代码（含 `build.rs`）零 `unwrap()`/`expect()`/`panic!()`；每张迁移卡严格执行 `(binary_id, test_name)` 1-to-1 双射守恒检查。
- 本计划不修改任何用户可见 CLI 行为、错误码、SQLite/Redb schema 或测试断言；如 `DEP-MEM16-01` 批准调整默认 `gui` feature，必须同步更新 `Cargo.toml`、`.github/workflows/release.yml`、`AGENTS.md` 与 CLI 文档。

---

## 三、 跨计划与维护者决策依赖（`DEP-*`）

| ID | 依赖对象 | 所有者 | 可用判据 | 失败/超时路径 | 阻塞卡片 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `DEP-MEM16-01` | 默认 `gui` feature 策略裁决（移出 `default` vs 保留 `default`） | 维护者 | **已裁决（2026-12-04 15:03 UTC）：构型 A（保留 `gui` 在 `default` features）** | 已关闭（无需修改 `Cargo.toml` `default` 与 `release.yml`） | `MEM16-01`、`MEM16-06`（已锁定构型 A 验收口径） |
| `DEP-MEM16-02` | `MEM16-02` 符号级反边、feature 转发与 `libra-migrate`/CI 契约审计签发【通过 Go】 | 维护者 | `docs/development/plan/plan-20261204-mem16-audit.md` 通过独立评审（`pi`）并回填 `MEM16-03..05` 精确依赖边与写集 | 若某候选模块存在不可接受的循环依赖或拆出收益不足，取消或替换对应拆分卡，不强行实施 | `MEM16-03`、`MEM16-04`、`MEM16-05` |

---

## 四、 Phase 划分、发布分组与 DAG

- **Phase 1（立即可用兜底 + 架构审计）：** `MEM16-01` 与 `MEM16-02` 可并行。
- **Phase 2（根包减重拆分，候选集合与卡间先后顺序由 `DEP-MEM16-02` 审计锁定）：** 需 `DEP-MEM16-02` 通过后，按审计确认的保留卡片集合与实际无环依赖顺序推进 `MEM16-03`、`MEM16-04`、`MEM16-05`（三卡共用根 `Cargo.toml`/`Cargo.lock`，合入时按写集串行窗口协调，不预先假设卡间架构依赖边）。
- **Phase 3（16 GB 端到端全量验收与收口）：** `MEM16-06`。
- **发布分组：** 全计划 6 卡均为内部工程/构建体验治理，**默认不触发版本发布或外部二进制行为变更**（`Release boundary: none`，`Version increment: none`）；若 `DEP-MEM16-01` 批准调整 `default` features，则 `MEM16-01` 须同步检查 `.github/workflows/release.yml` 显式 `--features gui` 并由维护者决定是否纳入常规发布点。

```mermaid
flowchart LR
    M01["MEM16-01: 默认并发兜底 (cargo test + nextest)"] --> M06["MEM16-06: 16G 端到端全量验收与收口"]
    M02["MEM16-02: 根包反边与 CI/bin 契约只读审计"] --> DEP2{"DEP-MEM16-02 审计锁定 DAG 与保留卡"}
    DEP2 --> M03["MEM16-03: 候选抽离 crates/libra-migrate"]
    DEP2 --> M04["MEM16-04: 候选抽离 crates/libra-protocol"]
    DEP2 --> M05["MEM16-05: 候选抽离 crates/libra-cloud"]
    M03 --> M06
    M04 --> M06
    M05 --> M06
```
> 注：`MEM16-03`/`MEM16-04`/`MEM16-05` 之间的任何技术依赖边及最终保留/取消清单均由 `MEM16-02` 审计结果与 `DEP-MEM16-02` 裁决锁定；在 `DEP-MEM16-02` 通过前不预先固定三者先后依赖，三者均不可单独解锁。

---

## 五、 任务卡详细定义

### `MEM16-01`: 仓库默认并发兜底（覆盖 `cargo test` 与 `cargo nextest`）及 `gui` 默认策略对齐
- **Lifecycle:** `in-progress` | **Acceptance:** `unverified`（2026-12-04 15:03 UTC 已获维护者授权在分支 `plan/20261204-16g-default-test-ergonomics` 开工；`DEP-MEM16-01` 已定为构型 A，保留 `gui` 在 `default`）
- **Task type:** `config/build-ergonomics` | **Granularity:** 单一构建并发治理轴（独立可审、独立可回滚）
- **Rollback mode:** `git-revert`（纯配置/脚本改动，零数据或 schema 影响）
- **Release boundary:** `none`（若 `DEP-MEM16-01` 批准变更 `default` feature，须同步验证 `release.yml` 显式 `--features gui`） | **Version increment:** `none` | **Release write set:** `none`（仅构型 B 时增补 `.github/workflows/release.yml`）
- **Current evidence:** Exp A/B 实测表明 `CARGO_BUILD_JOBS=2` 将 16 GB 限流从 `12,571,502` 次降至 `< 9,500` 次且 0 OOM；`.cargo/config.toml` 当前无 `[build] jobs` 和 `RUST_TEST_THREADS`；`tests/NEXTEST_GROUPS.sh` 当前不输出 `test-threads`。
- **Dependencies:** `DEP-MEM16-01`（仅 `gui` default 部分；`.cargo/config.toml` 与 `nextest.toml` 并发兜底无前置卡阻塞）
- **Write Set:** `.cargo/config.toml`、`tests/NEXTEST_GROUPS.sh`、`.config/nextest.toml`、`tests/compat/serial_registry.rs`、`AGENTS.md`（若 `DEP-MEM16-01` 选构型 B，再纳入 `Cargo.toml`、`.github/workflows/release.yml`、`.github/workflows/base.yml` 与 UI 文档）
- **Docs and compatibility impact:** 更新 `AGENTS.md` 说明默认并发与高配机/CI 覆盖方式（`CARGO_BUILD_JOBS`、`RUST_TEST_THREADS`、`--test-threads`）；不改变任何 CLI 命令或错误码（构型 B 下须确保 `libra ui --help` 与非 GUI 提示不变）。
- **Deliverables:**
  1. 在 `.cargo/config.toml` 新增 `[build] jobs = 2` 及 `[env] RUST_TEST_THREADS = "4"`（不加 `force = true`）。
  2. 修改 `tests/NEXTEST_GROUPS.sh` 使生成的 `.config/nextest.toml` 在 `[profile.default]` 包含 `test-threads = 4`，运行 `sh tests/NEXTEST_GROUPS.sh` 重新生成 `.config/nextest.toml`，并在 `tests/compat/serial_registry.rs` 增加结构性断言验证该配置项存在且生成器输出与文件逐字节一致。
  3. 若 `DEP-MEM16-01` 批准构型 B，将 `gui` 移出根 `Cargo.toml` `default` feature 并同步更新 `release.yml` / 文档。
- **Acceptance Criteria:**
  - 裸跑 `cargo nextest run --workspace --offline --no-run`（无手工 `--build-jobs`）与抽样裸跑 `cargo test --offline -p libra-core --lib` 在 `MemoryHigh=12G / MemoryMax=14G / MemorySwapMax=1G` 下均 0 OOM 通过。
  - 验证环境变量覆盖生效：`CARGO_BUILD_JOBS=8`、`RUST_TEST_THREADS=8` 与 `cargo nextest run --test-threads 8` 不受仓库默认值锁定。
  - `compat_serial_registry`、`cargo +nightly fmt --all --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` 全绿。
- **Verification:**
  - `sh tests/NEXTEST_GROUPS.sh --stdout | diff -u .config/nextest.toml -`
  - `cargo test --offline --test compat_serial_registry`
  - `systemd-run --user --scope -p MemoryAccounting=yes -p MemoryHigh=12G -p MemoryMax=14G -p MemorySwapMax=1G cargo nextest run --workspace --offline --no-run`

---

### `MEM16-02`: 根包高占比模块反边与既有 `libra-migrate`/CI 契约只读审计
- **Lifecycle:** `in-progress` | **Acceptance:** `unverified`（2026-12-04 15:03 UTC 已获维护者授权在分支 `plan/20261204-16g-default-test-ergonomics` 开工）
- **Task type:** `audit/design` | **Granularity:** 单一只读审计交付，产出可复现证据与精确切分边界
- **Rollback mode:** `git-revert`（纯文档）
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** 当前仅完成根 `src/` 行数统计（`migrate.rs` 81.9k、`cloud*` 51.2k、`protocol` 28.7k）；代码初步检索显示 `migrate.rs`、`protocol`（含 `local_push_git`/`bundle_client`/`git_client`）、`cloud` 均存在尚未逐条核验的根包反边，且根 `Cargo.toml` 已有 `[[bin]] name = "libra-migrate"` 并被 `.github/workflows/base.yml` 与 `tests/storage_concurrency_stress_test.rs` 消费。
- **Dependencies:** 无（只读审计卡）
- **Write Set:** `docs/development/plan/plan-20261204-mem16-audit.md`（新建）、回填本计划 `MEM16-03..05` 写集与依赖表
- **Docs and compatibility impact:** 无用户可见变化；审计报告作为 `DEP-MEM16-02` 的唯一事实依据。
- **Deliverables:**
  1. 产出可复现三轴（`prod` / `feature_lib` / `test`）符号级反边扫描报告，覆盖 `src/storage/migrate.rs`、`src/internal/protocol/**`、`src/command/cloud*` 全部反向引用与所需解耦 seam。
  2. 完整盘点既有 `[[bin]] name = "libra-migrate"`（`Cargo.toml`、`src/bin/libra_migrate.rs`、required-features、`.github/workflows/base.yml` `compat-redb-storage`、`tests/INDEX.md`、`tests/storage_concurrency_stress_test.rs` AST 守卫）及所有受影响的 `tests/compat/*`、`tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`、doctest 与资源路径。
  3. 给出每个候选 crate 拆出后的预估内存收益排序与精确无环 DAG，若某候选模块解耦成本过高或收益不足，给出替代建议并同步修订 `MEM16-03..05`。
- **Acceptance Criteria:**
  - 审计报告经独立评审（`pi`）签发【通过 Go】，无未识别循环依赖、未覆盖 CI 契约或公共 API 泄漏点（满足 `DEP-MEM16-02`）。
- **Verification:**
  - 审计扫描脚本在当前 `main` 上可重复执行并输出零漂移报告。

---

### `MEM16-03`: 按审计结果抽离 `crates/libra-migrate`（保持 `[[bin]] libra-migrate` 与 CI 契约等价）
- **Lifecycle:** `pending` | **Acceptance:** `unverified`
- **Task type:** `refactor/workspace-split` | **Granularity:** 单一 crate 抽离（`src/storage/migrate.rs`）
- **Rollback mode:** `git-revert`（纯内部 crate 边界重构，对外二进制名与行为不变）
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** `src/storage/migrate.rs` 占根 `src/` 约 14.9%（`81,887` 行）；实际依赖边、seam 与 CI/AST 守卫写集以 `MEM16-02` 审计结果为准。
- **Dependencies:** `MEM16-02`, `DEP-MEM16-02`
- **Write Set:** `Cargo.toml`、`Cargo.lock`、`crates/libra-migrate/**`、`src/storage/{mod,migrate}.rs`、`src/bin/libra_migrate.rs`、`.github/workflows/base.yml`（若审计需同步）、`tests/INDEX.md`、`tests/storage_concurrency_stress_test.rs`、受影响 `tests/compat/*` 与 `tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`（精确文件清单由 `MEM16-02` 锁定）
- **Docs and compatibility impact:** 保持 `[[bin]] name = "libra-migrate"`、`required-features = ["storage-sqlite", "storage-redb"]`、CLI 参数与退出码 100% 不变；同步更新 `AGENTS.md` / `tests/INDEX.md`（若路径变更）。
- **Deliverables:**
  1. 按 `MEM16-02` 审计方案解耦全部反边，抽离内部库 `crates/libra-migrate`（`publish = false`），根 `Cargo.toml` 保留 `[[bin]] name = "libra-migrate"` 入口与 `src/storage/mod.rs` 兼容 re-export。
  2. 同步 `tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`、`.config/nextest.toml`、`tests/storage_concurrency_stress_test.rs` AST 守卫及所有固定路径 `tests/compat/*` 守卫。
- **Acceptance Criteria:**
  - 按统一冷编口径实测：根 `libra` 冷编 `maxrss` 较基线 `6.642 GiB`（`cg_peak 8.164 GiB`）出现实质性下降；`libra-migrate` 冷编 `maxrss <= 4.5 GiB`。
  - `(binary_id, test_name)` 1-to-1 双射守恒；`cargo build --bin libra-migrate --features storage-sqlite,storage-redb`、`storage_concurrency_stress_test`、`compat_serial_registry`、双存储后端 `cargo check`、`cargo +nightly fmt --all --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` 全绿。
- **Verification:**
  - `cargo test --offline -p libra-migrate --lib --no-run --jobs 1` 与 `cargo test --offline -p libra --lib --no-run --jobs 1` 统一口径实测。
  - `cargo nextest run --offline -p libra-migrate --lib` 与 `cargo test --offline --test storage_concurrency_stress_test --features storage-sqlite,storage-redb,storage-queue`。

---

### `MEM16-04`: 按审计结果抽离 `crates/libra-protocol`（移出 `src/internal/protocol/**`）
- **Lifecycle:** `pending` | **Acceptance:** `unverified`
- **Task type:** `refactor/workspace-split` | **Granularity:** 单一 crate 抽离（`src/internal/protocol/**`）
- **Rollback mode:** `git-revert`
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** `src/internal/protocol/**` 共 `28,697` 行；具体对 `crate::command` 等反边的解耦方案与依赖图由 `MEM16-02` 锁定。
- **Dependencies:** `MEM16-02`, `DEP-MEM16-02`（是否保留本卡、卡间先后依赖及根 `Cargo.toml`/`Cargo.lock` 串行合并窗口均由 `DEP-MEM16-02` 审计锁定）
- **Write Set:** `Cargo.toml`、`Cargo.lock`、`crates/libra-protocol/**`、`src/internal/protocol/**`、`src/internal/mod.rs`、`src/git_protocol.rs`、审计锁定的解耦命令文件与 `tests/compat/*` / `tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`
- **Docs and compatibility impact:** 根包 `src/internal/mod.rs` 保留 `pub use libra_protocol as protocol;` 兼容导出，无用户可见行为变化。
- **Deliverables:**
  1. 按 `MEM16-02` 审计方案解耦全部反边并抽离 `crates/libra-protocol`（`publish = false`）。
  2. 同步 `compat_lfs_client_production_unwrap_guard`、`compat_serial_registry` 及全部固定路径守卫。
- **Acceptance Criteria:**
  - `(binary_id, test_name)` 1-to-1 双射守恒；`libra-protocol` 单测、全部 `compat_*` 守卫、strict clippy、rustdoc、doctest 全绿。
- **Verification:**
  - `cargo nextest run --offline -p libra-protocol --lib`
  - `cargo test --offline --test compat_serial_registry --test compat_lfs_client_production_unwrap_guard`

---

### `MEM16-05`: 按审计结果抽离 `crates/libra-cloud`（移出 `src/command/cloud*`）
- **Lifecycle:** `pending` | **Acceptance:** `unverified`
- **Task type:** `refactor/workspace-split` | **Granularity:** 单一 crate 抽离（`src/command/cloud*`）
- **Rollback mode:** `git-revert`
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** `src/command/cloud.rs` 与 `src/command/cloud/**` 合计 `51,216` 行；具体对 `crate::storage`/`internal`/`utils`/其他命令的反边及 feature 转发矩阵由 `MEM16-02` 锁定。
- **Dependencies:** `MEM16-02`, `DEP-MEM16-02`（是否保留本卡及与 `MEM16-03`/`MEM16-04` 的实际先后依赖边均由 `DEP-MEM16-02` 审计锁定，审计前不预先假设依赖关系）
- **Write Set:** `Cargo.toml`、`Cargo.lock`、`crates/libra-cloud/**`、`src/command/cloud.rs`、`src/command/cloud/**`、`src/command/mod.rs`、审计锁定的 `tests/compat/*` 与 `tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`
- **Docs and compatibility impact:** 根 `src/command/mod.rs` 保留 `cloud` 命令入口，CLI 标志、输出与错误码 100% 不变。
- **Deliverables:**
  1. 按 `MEM16-02` 审计方案解耦反边并抽离 `crates/libra-cloud`（`publish = false`），配齐双存储及 `test-live-cloud` 等 feature 转发。
  2. 同步 `tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`、`.config/nextest.toml` 与受影响 `tests/compat/*` 守卫。
- **Acceptance Criteria:**
  - 统一冷编口径实测：根 `libra` 冷编 `maxrss <= 4.5 GiB`（`cg_peak <= 5.5 GiB`）；所有子 crate 冷编 `maxrss <= 5.0 GiB`。
  - `(binary_id, test_name)` 1-to-1 双射守恒；strict clippy、rustdoc、doctest、`compat_*` 全绿。
- **Verification:**
  - 逐 crate 统一口径冷编峰值实测脚本与 `cargo nextest run --offline -p libra-cloud --lib`。

---

### `MEM16-06`: 16 GB 模拟环境端到端全量验收（覆盖 `cargo nextest` 与 `cargo test`）与文档收口
- **Lifecycle:** `pending` | **Acceptance:** `unverified`
- **Task type:** `verification/closeout` | **Granularity:** 单一全量验收与文档收口单元
- **Rollback mode:** `git-revert`（纯文档）
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** 基线裸默认 `cargo nextest run --workspace --offline --no-run` 在 `12G/14G/1G` 下 55m+ 换页死锁（`12.57M` 次限流）；Exp A（`jobs=2` + `gui`）耗时 `~24m54s`、`swap=1.000 GiB`；Exp B（`jobs=2` 无 `gui`）耗时 `16m42s`、`swap=0.860 GiB`。
- **Dependencies:** `MEM16-01`, `DEP-MEM16-01`, `DEP-MEM16-02` 及 `DEP-MEM16-02` 审计最终保留的全部 Phase 2 拆分卡（`MEM16-03`/`MEM16-04`/`MEM16-05` 中未取消项）
- **Write Set:** `docs/development/plan/plan-20261204-16g-default-test-ergonomics.md`、`docs/development/plan/plan-status.md`、`AGENTS.md`
- **Docs and compatibility impact:** 回填实测前后对比表，更新 `AGENTS.md` 开发测试指引。
- **Deliverables:**
  1. 在 `MemoryHigh=12G / MemoryMax=14G / MemorySwapMax=1G` 下**不传任何手工 `--build-jobs` / `--test-threads` 参数**，执行裸默认 `cargo nextest run --workspace --locked --offline --no-fail-fast --retries 2` 全量编译与测试，以及裸默认 `cargo test --workspace --locked --offline --lib` 编译与运行抽验。
  2. 记录完整前后对比表（各 crate 峰值、总编译/运行耗时、`memory.peak`、`memory.swap.peak`、`high` 限流次数、`target` 磁盘占用）并回填本计划与 `plan-status.md`。
- **Acceptance Criteria:**
  - 按 `ADR-MEM16-03` 对应 `DEP-MEM16-01` 所选构型达标：
    - **构型 B（无默认 `gui`）：** `rc=0`、`oom_kill=0`、无换页死锁、`swap.peak <= 128 MiB`、`high` 限流 = `0`。
    - **构型 A（保留默认 `gui`）：** `rc=0`、`oom_kill=0`、无换页死锁，`cg_peak` / `swap.peak` / `high` / 耗时较 Exp A 基线显著改善并获维护者确认。
  - `cargo +nightly fmt --all --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` 全绿。
- **Verification:**
  - `umask 0022 && systemd-run --user --scope -p MemoryAccounting=yes -p MemoryHigh=12G -p MemoryMax=14G -p MemorySwapMax=1G cargo nextest run --workspace --locked --offline --no-fail-fast --retries 2`
  - `umask 0022 && systemd-run --user --scope -p MemoryAccounting=yes -p MemoryHigh=12G -p MemoryMax=14G -p MemorySwapMax=1G cargo test --workspace --locked --offline --lib`

---

## 六、 风险表、追溯表与测试矩阵

### 1. 风险与缓解
| 风险 | 影响 | 缓解措施 |
| :--- | :--- | :--- |
| `.cargo/config.toml` `[build] jobs = 2` 拖慢高配机/CI | 高配开发机默认变慢 | CI 已显式设置 `CARGO_BUILD_JOBS`；在 `AGENTS.md` 明确高配机可用环境变量覆盖 |
| `src/internal/protocol` 或 `src/command/cloud` 反边过多 | 拆分成本超预期或引入循环依赖 | 由 `MEM16-02` 只读审计先行判定，达不到收益/复杂度比则止损或换切分边界 |
| 迁移 `migrate.rs` 破坏 `[[bin]] libra-migrate` 或 `base.yml` redb job | 发布/CI 失败 | 保留根 `[[bin]]` 薄入口，在 `MEM16-02`/`MEM16-03` 纳入 `base.yml` 与 `storage_concurrency_stress_test` 回归 |
| 保留默认 `gui` 时 GPUI 编译仍吃少量 swap | 构型 A 下无法严格达到 `swap=0` | `ADR-MEM16-03` 显式区分构型 A/B 验收门槛，避免不可达断言 |

### 2. 缺口-卡片-验收追溯表
| 缺口 ID | 承接卡片 | 验收证据 |
| :--- | :--- | :--- |
| `GAP-MEM16-01` | `MEM16-01` | 裸默认 `nextest` / `cargo test` 0 OOM + `compat_serial_registry` 结构断言 |
| `GAP-MEM16-02` | `MEM16-02`, `MEM16-03`, `MEM16-04`, `MEM16-05` | 审计 Go + 根 `libra` `maxrss <= 4.5 GiB` + 1-to-1 测试双射 |
| `GAP-MEM16-03` | `DEP-MEM16-01`, `MEM16-01`, `MEM16-06` | 维护者构型裁决 + 构型 A/B 对应 `12G/14G/1G` 实测表 |

### 3. 测试矩阵
| 层级 | 覆盖命令 | 触发卡片 |
| :--- | :--- | :--- |
| 格式与 Lint | `cargo +nightly fmt --all --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` | `MEM16-01`, `MEM16-03..06` |
| 守卫与注册表 | `compat_serial_registry`、`compat_all_production_unwrap_guard`、`compat_lfs_client_production_unwrap_guard`、`storage_concurrency_stress_test` | `MEM16-01`, `MEM16-03..05` |
| 双后端构建 | `--no-default-features --features storage-sqlite` 与 `storage-redb,storage-queue` `cargo check --all-targets` | `MEM16-03..05` |
| 16 GB 资源受控验收 | `systemd-run --user --scope -p MemoryHigh=12G -p MemoryMax=14G -p MemorySwapMax=1G` 下裸默认 `nextest` 与 `cargo test` | `MEM16-01`, `MEM16-06` |

---

## 七、 评审结论与修订历史

- **2026-12-04 R1（`pi` `codex/gpt-6-luna`）：** `VERDICT: FAIL`（`P0=0, P1=5, P2=2`）——指出缺少 `v2.16` 治理章节与逐卡字段、`cargo test` 未受 nextest 并发保护、迁移 crate 依赖图未经审计预设、遗漏既有 `[[bin]] libra-migrate` 与 `base.yml` 契约、`MEM16-06` 目标与可选 `gui` 冲突、以及 `NEXTEST_GROUPS.sh` 结构断言与统一测量口径不足。
- **2026-12-04 R2（`pi` `codex/gpt-6-luna`）：** `VERDICT: FAIL`（`P0=0, P1=1, P2=0`）——全部 7 项 R1 问题清零；仅指出 `MEM16-04`/`MEM16-05` 在 `MEM16-02` 审计前预先固定了 `M03/M04 → M05` 依赖边。
- **2026-12-04 R3 修订：** 移除审计前预设的 `M03/M04 → M05` 边，将 `MEM16-03..05` 统一挂在 `MEM16-02` + `DEP-MEM16-02` 门控下，显式声明三卡的保留集合、卡间先后依赖边与 `Cargo.toml` 串行合并窗口均由 `DEP-MEM16-02` 审计锁定；`MEM16-06` 改为依赖 `MEM16-01` 及 `DEP-MEM16-02` 最终保留的全部 Phase 2 拆分卡。
- **2026-12-04 R3 评审结论（`pi` `codex/gpt-6-luna`，独立 Herdr Agent `pi-review-r3`）：** `VERDICT: PASS (P0=0, P1=0, P2=0)`；无阻塞与非阻塞缺陷，已同步更新 `plan-status.md` 索引行，等待维护者审批与授权。
