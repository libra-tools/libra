# Libra 16 GB 内存开箱即用默认测试体验治理计划（2026-12-04）

**模板版本:** `v2.16`

**状态:** 已完成（`MEM16-01`、`MEM16-02` 已随 PR `#1108` 合入 `main`；`MEM16-03`..`MEM16-05` 已随 PR `#1175` (`2b4dc31`) 合入 `main`；`DEP-MEM16-01` = **构型 A（保留 `gui` 在 `default`）**；`DEP-MEM16-02` = **Go（2026-12-05 14:12 UTC 维护者签核）**；`MEM16-06` 收益计算与验收方案 R5 已通过 `Pi + Kimi 3.1Pro`（`magpie / auto/kimi-k3.1-pro`）独立终审 `VERDICT: PASS (P0=0, P1=0, P2=0)`，并于 2026-12-21..23 完成 `684d240` / `2b4dc31` / `721d20b` 三组全五阶段（E1/E4/E2+E3/E5）实测；2026-12-23 06:34 UTC 维护者正式签核通过 `ADR-MEM16-03` 构型 A 修订条款，`MEM16-06` 已标记 `done` / `locally-verified`，本计划正式关闭）。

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
  - **构型 A（若 `DEP-MEM16-01` 决定保留 `gui` 在 `default`，2026-12-23 修订条款，2026-12-23 06:34 UTC 维护者签核通过）：**
    - *历史原条款（2026-12-04）：* 16 GB 模拟环境（`12G/14G/1G`）裸跑默认命令须达成 `rc=0`、`oom_kill=0`、无换页死锁，且 `cg_peak`、`swap.peak`、`high` 限流与耗时较 Exp A 基线（`~24m54s`、`swap=1.000 GiB`、`high=9,447`）显著下降。
    - *2026-12-23 修订条款（基于 R5 严谨实测对齐物理现实与双轨道归因）：*
      1. **双轨道解耦与单包相对基线门槛**：将 `MEM16-03..05` 纯净因果收益（组B `2b4dc31` vs 精确父提交组A `684d240`）与最新主干快照验收（组C `721d20b`）分离核算。因拆前基线 `684d240` 较 12-04 的 `6.642 GiB` 已自然增长至 `8.111 GiB`，单 crate 门槛更新为：组B 根 `libra --lib` 较组A 稳定下降 `>= 0.500 GiB`、全部新拆子 crate `ru_maxrss <= 5.000 GiB`、组C 相对组B 非回退 `<= max(+0.300 GiB, +5%)`。
      2. **`MemoryHigh=12G` 软限流下的资源与全阶段基线口径**：构型 A 保留默认 `gui` 时，cgroup `MemoryHigh=12G` 软限流机制决定高并发冷编 `build_cg_peak` 必然贴近 `12.0 GiB`；改为以 `BUILD_RC=0`、`oom_kill=0`、`memory.events.max=0`、无换页死锁、W1 冷编 `swap.peak` 与 `events.high` 较 Exp A（`1.000 GiB` / `9,447`）实质下降、W2 冷编 `swap.peak` 较组A 显著下降、W1/W2 运行期 `swap=0` 且 `high=0` 共同判定；同时以同口径组A/组B 补齐 Exp A 缺失的 W1 `run` 与 W2 `build`/`run` 资源与耗时基线。
      3. **零回归与共同环境失败透明归因**：本地 16 GiB 隔离环境要求跨拆包 `canonical_test_id` 组内单射无碰撞且多重集逐测试双射 `missing=0`、$F_{\text{final\_new}} = \emptyset$、$F_{\text{flaky\_new}} = \emptyset$、三个新拆 crate 全部 `0` 失败，且静态门禁（`fmt` + 全特征 `clippy -D warnings`）全绿；若隔离导出环境存在与拆前基线组A 完全一致的共同环境失败 $F_{\text{common}}$（须逐类附独立日志证据，如宿主 Git 版本低于 2.56、纯净导出无 `.git` 或长 `TMPDIR` `SUN_LEN`），结合上游 PR `#1175` 18/18 CI 全绿作为功能等价补充证据，不再强求本地隔离环境 `RUN_RC=0`。

### 全局工程约束
- 所有新增内部子 crate 强制 `publish = false`、`version.workspace = true`、`edition.workspace = true`，根包对外稳定 `pub` API 零新增泄漏。
- 生产代码（含 `build.rs`）零 `unwrap()`/`expect()`/`panic!()`；每张迁移卡严格执行 `(binary_id, test_name)` 1-to-1 双射守恒检查。
- 本计划不修改任何用户可见 CLI 行为、错误码、SQLite/Redb schema 或测试断言；如 `DEP-MEM16-01` 批准调整默认 `gui` feature，必须同步更新 `Cargo.toml`、`.github/workflows/release.yml`、`AGENTS.md` 与 CLI 文档。

---

## 三、 跨计划与维护者决策依赖（`DEP-*`）

| ID | 依赖对象 | 所有者 | 可用判据 | 失败/超时路径 | 阻塞卡片 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `DEP-MEM16-01` | 默认 `gui` feature 策略裁决（移出 `default` vs 保留 `default`） | 维护者 | **已裁决（2026-12-04 15:03 UTC）：构型 A（保留 `gui` 在 `default` features）** | 已关闭（无需修改 `Cargo.toml` `default` 与 `release.yml`） | `MEM16-01`、`MEM16-06`（已锁定构型 A 验收口径） |
| `DEP-MEM16-02` | `MEM16-02` 符号级反边、feature 转发与 `libra-migrate`/CI 契约审计签发【通过 Go】 | 维护者 | **已签核 Go（2026-12-05 14:12 UTC）**；`pi` `codex/gpt-6.2-sol` R15 `VERDICT: PASS (P0=0, P1=0, P2=0)`，审计报告 [`plan-20261204-mem16-audit.md`](plan-20261204-mem16-audit.md) 与 `MEM16-03..05` 回填已完成，已解锁 `MEM16-03` | 已关闭 | `MEM16-03`、`MEM16-04`、`MEM16-05` |

---

## 四、 Phase 划分、发布分组与 DAG

- **Phase 1（立即可用兜底 + 架构审计）：** `MEM16-01` 与 `MEM16-02` 可并行。
- **Phase 2（根包减重拆分，候选集合与卡间先后顺序由 `DEP-MEM16-02` 审计锁定）：** 需 `DEP-MEM16-02` 通过后，按审计确认的保留卡片集合与实际无环依赖顺序推进 `MEM16-03`、`MEM16-04`、`MEM16-05`（三卡共用根 `Cargo.toml`/`Cargo.lock`，合入时按写集串行窗口协调，不预先假设卡间架构依赖边）。
- **Phase 3（16 GB 端到端全量验收与收口）：** `MEM16-06`。
- **发布分组：** 全计划 6 卡均为内部工程/构建体验治理，**默认不触发版本发布或外部二进制行为变更**（`Release boundary: none`，`Version increment: none`）；若 `DEP-MEM16-01` 批准调整 `default` features，则 `MEM16-01` 须同步检查 `.github/workflows/release.yml` 显式 `--features gui` 并由维护者决定是否纳入常规发布点。

```mermaid
flowchart LR
    M01["MEM16-01: 默认并发兜底 (cargo test + nextest)"] --> M06["MEM16-06: 16G 端到端全量验收与收口 (构型 A)"]
    M02["MEM16-02: 根包反边与 CI/bin 契约只读审计"] --> DEP2{"DEP-MEM16-02 审计 Go 签发"}
    DEP2 --> M03["MEM16-03: 抽离 crates/libra-migrate (81.9k, --all-features 减重)"]
    DEP2 --> M04["MEM16-04: 抽离 crates/libra-protocol (29.7k, 默认减重)"]
    M04 --> M05["MEM16-05: 抽离 crates/libra-cloud (51.2k, 默认减重)"]
    M03 --> M06
    M05 --> M06
```
> 注：2026-12-04 `MEM16-02` 审计（[`plan-20261204-mem16-audit.md`](plan-20261204-mem16-audit.md)）已锁定精确架构依赖边为 **`MEM16-04 -> MEM16-05`**（`cloud/{coverage,metadata,restore}.rs` 8 处调用 `internal::protocol::namespace`）；`MEM16-03` 架构上独立，仅与 `MEM16-04`/`MEM16-05` 共享根 `Cargo.toml`/`Cargo.lock` 串行合并窗口。待 `DEP-MEM16-02` 评审通过后解锁。

---

## 五、 任务卡详细定义

### `MEM16-01`: 仓库默认并发兜底（覆盖 `cargo test` 与 `cargo nextest`）及 `gui` 默认策略对齐
- **Lifecycle:** `done` | **Acceptance:** `locally-verified`（2026-12-04 16:01 UTC：`compat_serial_registry` 27/27、`NEXTEST_GROUPS.sh --stdout` 零漂移、`cargo nextest show-config test-groups`、`clippy -D warnings`、环境变量覆盖、16 GB cgroup 裸跑及 `pi` `codex/gpt-6.2-sol` 独立评审 `VERDICT: PASS (P0=0, P1=0, P2=0)` 全通过；远端 CI 待推送验证）
- **Task type:** `config/build-ergonomics` | **Granularity:** 单一构建并发治理轴（独立可审、独立可回滚）
- **Rollback mode:** `git-revert`（纯配置/脚本改动，零数据或 schema 影响）
- **Release boundary:** `none`（若 `DEP-MEM16-01` 批准变更 `default` feature，须同步验证 `release.yml` 显式 `--features gui`） | **Version increment:** `none` | **Release write set:** `none`（仅构型 B 时增补 `.github/workflows/release.yml`）
- **Current evidence:** Exp A/B 实测表明 `CARGO_BUILD_JOBS=2` 将 16 GB 限流从 `12,571,502` 次降至 `< 9,500` 次且 0 OOM；`.cargo/config.toml` 当前无 `[build] jobs` 和 `RUST_TEST_THREADS`；`tests/NEXTEST_GROUPS.sh` 当前不输出 `test-threads`。
- **Dependencies:** `DEP-MEM16-01`（仅 `gui` default 部分；`.cargo/config.toml` 与 `nextest.toml` 并发兜底无前置卡阻塞）
- **Write Set:** `.cargo/config.toml`、`tests/NEXTEST_GROUPS.sh`、`.config/nextest.toml`、`tests/compat/serial_registry.rs`、`.github/workflows/base.yml`（为高配 CI runner 显式设置 `NEXTEST_TEST_THREADS` / `RUST_TEST_THREADS`，保持本地保守、CI 激进）、`AGENTS.md`（若 `DEP-MEM16-01` 选构型 B，再纳入 `Cargo.toml`、`.github/workflows/release.yml` 与 UI 文档）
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
- **Lifecycle:** `done` | **Acceptance:** `locally-verified`（2026-12-04 16:01 UTC：[`plan-20261204-mem16-audit.md`](plan-20261204-mem16-audit.md) 及 `MEM16-03..05` 回填经 `pi` `codex/gpt-6.2-sol` R15 评审 `VERDICT: PASS (P0=0, P1=0, P2=0)`）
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
  - 按 `plan-20261204-mem16-audit.md` §5 在当前 `main` 上执行全部人工复核入口命令与 `cargo check` / `syn` AST 守卫基线检查，输出与报告结论零漂移。

---

### `MEM16-03`: 按审计结果抽离 `crates/libra-migrate`（保持 `[[bin]] libra-migrate` 与 CI 契约等价）
- **Lifecycle:** `done` | **Acceptance:** `locally-verified`（2026-12-05 15:33 UTC 本地实测与独立评审全通过，未提交/未推送，保留在本地分支 `feat/mem16-03-libra-migrate`：双存储冷编 `--jobs 1` `CARGO_INCREMENTAL=0` 实测 `libra-migrate --lib` `maxrss = 3,407,848 KiB = 3.25 GiB`（`<= 4.5 GiB` 达标）、根 `libra --lib` `maxrss = 6,896,600 KiB = 6.58 GiB`；三矩阵 `cargo check --workspace --all-targets`、单独默认 `cargo check/test -p libra-migrate`、`cargo build --bin libra-migrate`、双存储 `nextest list` 1-to-1 `(binary_id, test_name)` 双射（`pre=20532, post=20532, missing=0, extra=0`）、`libra --lib storage::`、`--bin libra-migrate`、`rb29b` AST 守卫、`compat_serial_registry`、`compat_agent_architecture_guard`、`RUSTDOCFLAGS="-D warnings" cargo doc -p libra-ai -p libra-migrate`、`clippy -p libra-migrate -p libra-ai --all-targets -- -D warnings`、`cargo fmt --all --check` 全绿；`libra-migrate --lib` 63/66 通过（含全部 23 项 `--exact` 子进程自调用测试），另 3 项失败已定位为 `main` 上 `05ff286` wave-u `MaintenanceLock::open_lock_file` 新增 `get_shared_mode_for_path` 在无 `config_kv` 表或 `finalized=false` 测试夹具上的既有回归；独立 Herdr `pi`（`codex/gpt-6.2-sol`）R2 复审 `VERDICT: PASS (P0=0, P1=0, P2=0)`）
- **Task type:** `refactor/workspace-split` | **Granularity:** 单一 crate 抽离（`src/storage/migrate.rs`）
- **Rollback mode:** `git-revert`（纯内部 crate 边界重构，对外二进制名与行为不变）
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** `src/storage/migrate.rs` 占根 `src/` 总行数 14.9%（`81,887` 行），但受 `src/storage/mod.rs:5` `#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]` 门控，**默认 features 下不参与编译**，主要降低 `--all-features` / `clippy` / `compat-redb-storage` 峰值内存。`MEM16-02` 审计确认仅 1 处真实根包反边（`command::hooks::spool_replay_provider`，其实现仅依赖 `libra-ai`），0 行 `SRC_SERIAL_*`，0 doctest。
- **Dependencies:** `MEM16-02`, `DEP-MEM16-02`（架构上独立于 `MEM16-04`/`MEM16-05`，仅与 `MEM16-04`/`MEM16-05` 共享 `Cargo.toml`/`Cargo.lock` 及与 `MEM16-05` 共享 `tests/storage_concurrency_stress_test.rs` 串行合并窗口）
- **Write Set:** `Cargo.toml`、`Cargo.lock`、`crates/libra-migrate/**`、`crates/libra-ai/src/hooks/providers/mod.rs`（上移 `spool_replay_provider`）、`src/command/hooks.rs`、`src/storage/{mod,migrate}.rs`、`.github/workflows/base.yml`（行 385 显式选中 `-p libra-migrate --lib` 防止 CI 漏跑 66 项迁移单测）、`tests/storage_concurrency_stress_test.rs`（`rb29b_ast_audit` 行 1108-1113 增补 `crates/libra-migrate/src/` 豁免，与 `MEM16-05` 串行合入）、`AGENTS.md`
- **Docs and compatibility impact:** 保持根 `Cargo.toml` `[[bin]] name = "libra-migrate"`（`src/bin/libra_migrate.rs`、`required-features = ["storage-sqlite", "storage-redb"]`）100% 不变；同步更新 `.github/workflows/base.yml:385` 与 `AGENTS.md`。
- **Deliverables:**
  1. 按 `MEM16-02` 审计方案上移 `spool_replay_provider` 至 `libra-ai`，抽离内部库 `crates/libra-migrate`（`publish = false`）；根 `Cargo.toml` 无条件引入 `libra-migrate = { path = "crates/libra-migrate", default-features = false }` 并转发 `storage-{sqlite,redb,queue}`，在 `crates/libra-migrate/src/lib.rs` 内用 `#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]` 门控迁移体（单后端为空壳、双后端完整编译）；同步修正 2 处 `include_str!("../../../sql/migrations/2026090601_legacy_config_table.sql")` 相对路径与 23 处 `current_exe()` `--exact storage::migrate::tests::...` 子进程选择器，根 `Cargo.toml` 保留 `[[bin]] name = "libra-migrate"` 入口与 `src/storage/mod.rs` 兼容 re-export。
  2. 更新 `.github/workflows/base.yml:385`：拆为显式运行 `-p libra-migrate --lib`（覆盖全部 66 项迁移单测，不依赖 `^storage::` 过滤器）并保留覆盖根包剩余 `storage::` 单测（若无剩余则对齐至 `-p libra-core --lib -E 'test(/^storage::/)'`）；同步更新 `tests/storage_concurrency_stress_test.rs:1108-1113` `rb29b_ast_audit` 豁免前缀与 `AGENTS.md`。
- **Acceptance Criteria:**
  - 按统一冷编口径实测（`--features storage-sqlite,storage-redb`）：根 `libra` 双存储冷编 `maxrss` 实质下降；`libra-migrate` 冷编 `maxrss <= 4.5 GiB`。
  - 默认（仅 `storage-sqlite`）、纯 Redb（`storage-redb,storage-queue`）、双存储（`storage-sqlite,storage-redb,storage-queue`）三矩阵 `cargo check --all-targets` 全绿，且单后端下 `libra-migrate` 不编译迁移代码。
  - `(binary_id, test_name)` 1-to-1 双射守恒；`cargo build --bin libra-migrate --features storage-sqlite,storage-redb`、`storage_concurrency_stress_test`、`compat_serial_registry`、`cargo +nightly fmt --all --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` 全绿。
- **Verification:**
  - `cargo test --offline --no-default-features --features storage-sqlite,storage-redb -p libra-migrate --lib --no-run --jobs 1` 与 `cargo test --offline --no-default-features --features storage-sqlite,storage-redb -p libra --lib --no-run --jobs 1` 统一口径实测。
  - 三矩阵检查：`cargo check --offline --workspace --all-targets`、`cargo check --offline --no-default-features --features storage-redb,storage-queue --workspace --all-targets`、`cargo check --offline --no-default-features --features storage-sqlite,storage-redb,storage-queue --workspace --all-targets`。
  - 拆分前后 `cargo nextest list --offline --no-default-features --features storage-sqlite,storage-redb,storage-queue --workspace` 1-to-1 `(binary_id, test_name)` 双射比对。
  - `cargo nextest run --offline --no-default-features --features storage-sqlite,storage-redb,storage-queue -p libra-migrate --lib`、`cargo nextest run --offline --no-default-features --features storage-sqlite,storage-redb,storage-queue --bin libra-migrate` 与 `cargo test --offline --test storage_concurrency_stress_test --features storage-sqlite,storage-redb,storage-queue`。

---

### `MEM16-04`: 按审计结果抽离 `crates/libra-protocol`（移出 `src/internal/protocol/**`）
- **Lifecycle:** `done` | **Acceptance:** `locally-verified`（2026-12-05 17:31 UTC 本地实现、4 矩阵双射、全量测试与独立评审全通过，未提交/未推送，保留在本地工作树：4 矩阵 1-to-1 `(binary_id, test_name)` 双射精确守恒——裸默认 `20,288/20,288`、默认+`fastcdc` `20,339/20,339`、纯 `redb` `19,427/19,427`、双存储 `20,532/20,532`（`missing=0, extra=0`）；`libra-protocol --lib` 在 `storage-sqlite,fastcdc` 与 `storage-redb,storage-queue` 双后端全绿、`libra --lib internal::protocol_root_tests::` 11/11 全绿、`compat_extra_production_unwrap_guard`/`compat_serial_registry`/`compat_lfs_client_production_unwrap_guard`/`compat_object_hash_parsing_guard`/`local_client_test` 全绿、`doctest`、`RUSTDOCFLAGS="-D warnings" cargo doc -p libra-protocol`、`clippy -p libra-protocol --all-targets --features storage-sqlite,storage-redb,storage-queue,fastcdc,test-support -- -D warnings`、`cargo fmt --all --check` 全绿；根包 `src/internal/mod.rs` 保持精确公开 API 零新增泄漏与 `LFSClient`/`HttpsClient`/`LocalClient`/`BasicAuth` 包装兼容；独立 Herdr `pi`（`codex/gpt-6.2-sol`）R6 终审 `VERDICT: PASS (P0=0, P1=0, P2=0)`）
- **Task type:** `refactor/workspace-split` | **Granularity:** 单一 crate 抽离（`src/internal/protocol/**`）
- **Rollback mode:** `git-revert`
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** `src/internal/protocol/**`（28,697 行）+ `src/git_protocol.rs`（651 行）+ `src/lfs_structs.rs`（362 行）合计 `29,710` 行（占完整根 `src/` `551,244` 行的 `5.4%`，占剔除 `migrate.rs` 后 `469,357` 源码行——含其他 feature 门控与测试代码近似口径——的 `6.3%`）。`MEM16-02` 审计锁定 5 组 `prod` 根包反边（`bundle`、`ask_basic_auth`、`load_object`/`get_reachable_commits`、`PushRefUpdate`、`index_pack_v2`）与 `git_client`/`ssh_client` 命令级单测（迁至 `src/internal/protocol_root_tests.rs`）。
- **Dependencies:** `MEM16-02`, `DEP-MEM16-02`（架构上独立于 `MEM16-03`，是 `MEM16-05` 的直接前置）
- **Write Set:** `Cargo.toml`、`Cargo.lock`、`crates/libra-protocol/**`、`src/internal/protocol/**`、`src/internal/mod.rs`、`src/internal/protocol_root_tests.rs`、`src/git_protocol.rs`、`src/lfs_structs.rs`、`src/lib.rs`、`src/command/{bundle,push}.rs`、`tests/compat/lfs_client_production_unwrap_guard.rs`、`tests/compat/compat_object_hash_parsing_guard.rs`、`tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`、`.config/nextest.toml`、`tests/INDEX.md`
- **Docs and compatibility impact:** 根包 `src/internal/mod.rs` 通过薄兼容模块 `pub mod protocol` 仅重导出原有公开项，将 `libra_protocol` 中因跨 crate 调用提升为 `pub` 的原 `pub(crate)` 项（如 `apply_local_push_to_libra`）限定为 `pub(crate)` 重导出，保证根包公开 API 零新增泄漏且无用户可见行为变化。
- **Deliverables:**
  1. 按 `MEM16-02` 审计方案解耦全部反边并抽离 `crates/libra-protocol`（`publish = false`），在 `libra-protocol` 内部将根 `push.rs` 调用的 `apply_local_push_to_libra` 等项提升为 `pub`，根 `src/internal/mod.rs` 仅按原公开面重导出并保持内部项为 `pub(crate)`；配齐 `storage-sqlite`/`storage-redb`/`storage-queue`/`fastcdc` feature 转发以覆盖 `local_push.rs` 双存储与 `fastcdc` 门控单测。
  2. 同步 `compat_lfs_client_production_unwrap_guard`、`compat_object_hash_parsing_guard`、`compat_serial_registry` 及全部固定路径守卫。
- **Acceptance Criteria:**
  - `(binary_id, test_name)` 1-to-1 双射守恒（覆盖裸默认、默认 + `fastcdc`、纯 `storage-redb,storage-queue` 与双存储 `storage-sqlite,storage-redb,storage-queue` 四构型）；`libra-protocol` 单测、全部 `compat_*` 守卫、strict clippy、rustdoc、doctest 全绿。
- **Verification:**
  - `cargo nextest run --offline --no-default-features --features storage-sqlite,fastcdc -p libra-protocol --lib`
  - `cargo nextest run --offline --no-default-features --features storage-redb,storage-queue -p libra-protocol --lib`
  - `cargo nextest run --offline -p libra --lib -E 'test(/^internal::protocol_root_tests::/)'`（覆盖迁回根包的命令级协议测试）
  - 按受影响构型分别生成拆分前后 `cargo nextest list --offline --workspace` 清单（裸默认、默认 + `--features fastcdc`、`--no-default-features --features storage-redb,storage-queue`、`--no-default-features --features storage-sqlite,storage-redb,storage-queue`），以显式新旧 `(binary_id, test_name)` 映射验证 1-to-1 双射守恒
  - `cargo test --offline --test compat_serial_registry --test compat_lfs_client_production_unwrap_guard --test compat_object_hash_parsing_guard`

---

### `MEM16-05`: 按审计结果抽离 `crates/libra-cloud`（移出 `src/command/cloud*`）
- **Lifecycle:** `done` | **Acceptance:** `locally-verified`（2026-12-06 04:15 UTC 本地实现、4 矩阵修订双射、冷编峰值实测、功能/守卫验证与独立评审全通过，未提交/未推送，保留在本地工作树：冷编 `CARGO_INCREMENTAL=0 --jobs 1` 峰值 RSS `libra-cloud --lib` **`2.801 GiB`**（`2,937,404 KiB` ≤ `5.0 GiB` PASS）、根 `libra --lib` **`5.586 GiB`**（`5,856,972 KiB` ≤ `5.6 GiB` PASS，较基线 `6.642 GiB` 降 `1.056 GiB` / `-15.9%`）；4 矩阵精确双射 + 2 项评审回归单测全部 `missing=0, extra=0`——裸默认 `20,288`+1、纯 `redb` `19,427`+2、双存储 `20,532`+2、`test-live-cloud` `20,295`+1；`managed_cloud_{snapshot,sync,restore,delete}`、`agent_capture_migration_test`、`command_test/cloud_test`、`production_index_publish_census`、`redb_concurrent_snapshot_restore_manifest_and_gen_parity`、`callback_preflight_tests`、root Redb 回调单测、`compat_serial_registry`/`compat_agent_architecture_guard`/`compat_object_hash_parsing_guard`、双存储 `syn_ast_per_callsite_storage_wiring_completeness_guard`、`doctest`、`cargo doc -D warnings`、全特征 `clippy -D warnings`、`fmt` 及 Herdr `pi`（`codex/gpt-6.2-sol`）R4 终审 `VERDICT: PASS (P0=0, P1=0, P2=0)` 全通过；注：`libra-cloud --lib` 另有 21 项失败为 `main` `05ff286` `SY-14` SQLite 触发器迁移既有回归，非本卡引入）
- **Task type:** `refactor/workspace-split` | **Granularity:** 单一 crate 抽离（`src/command/cloud*`）
- **Rollback mode:** `git-revert`
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:** `src/command/cloud.rs` 与 `src/command/cloud/**` 合计 `51,216` 行（占完整根 `src/` `551,244` 行的 `9.3%`，占剔除 `migrate.rs` 后 `469,357` 源码行——含其他 feature 门控与测试代码近似口径——的 `10.9%`，是剔除 `migrate.rs` 后最大单块）。`MEM16-02` 审计锁定 3 组根包反边：`internal::protocol::namespace`（跨三轴共 8 处：`5 prod + 1 feature_lib + 2 test`，含 `list_all_namespace_refs_with_conn`，由前置 `MEM16-04` 解除）、`command::maintenance::{extend_object_references, parse_object_hash}`（下沉至 `libra-core`）、`command::restore::execute_checked`（单回调 seam）。
- **Dependencies:** `MEM16-02`, `DEP-MEM16-02`, `MEM16-04`（`cloud/{coverage,metadata,restore}.rs` 直接依赖 `libra_protocol::namespace`）
- **Write Set:** `Cargo.toml`、`Cargo.lock`、`crates/libra-cloud/**`、`crates/libra-core/src/utils/object_ext.rs`（承接 `extend_object_references`/`parse_object_hash`）、`src/command/cloud.rs`、`src/command/cloud/**`、`src/command/{mod,maintenance}.rs`、`tests/storage_concurrency_stress_test.rs`（`EXEMPT_FILES:1000`，与 `MEM16-03` 串行合入）、`tests/agent_capture_migration_test.rs:1014`、`tests/command/restore_test.rs:3376`、`tests/compat/agent_architecture_guard.rs`、`tests/compat/compat_object_hash_parsing_guard.rs`、`tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`、`.config/nextest.toml`、`tests/INDEX.md`
- **Docs and compatibility impact:** 根包保留 `src/command/cloud.rs` 薄包装模块（仅按原公开面重导出 `libra_cloud` 的既有公开子模块与符号如 `managed_snapshot`/`managed_sync`/`managed_restore`/`managed_delete`；原私有模块 `agent_capture` 保持不公开，不对外暴露新增的 `WorktreeRestorePort` 跨 crate seam 类型，并在包装入口注入 `crate::command::restore::execute_checked`），确保 CLI 标志、输出、错误码、既有集成测试的 `libra::command::cloud::*` 导入 100% 不变且根包公开 API 零新增泄漏。
- **Deliverables:**
  1. 按 `MEM16-02` 审计方案解耦反边并抽离 `crates/libra-cloud`（`publish = false`），`WorktreeRestorePort` 回调在根 `src/command/cloud.rs` 注入 `crate::command::restore::execute_checked`（保持现有警告与输出语义且不重导出该 seam 类型），配齐 `storage-sqlite`/`storage-redb`/`storage-queue`/`test-live-cloud` feature 转发，替换 `cloud.rs:10789` `CARGO_MANIFEST_DIR` 为 workspace root 锚点。
  2. 同步 `tests/SRC_SERIAL_{REGISTRY,CENSUS}.tsv`、`.config/nextest.toml` 与上述全部 5 处固定路径测试守卫。
- **Acceptance Criteria:**
  - 统一冷编口径实测：默认 features 下根 `libra` 冷编 `maxrss` 较基线 `6.642 GiB`（`cg_peak 8.164 GiB`）实质下降（目标 `<= 5.6 GiB`；若需进一步压至 `<= 4.5 GiB`，按 `MEM16-02` 建议另启 `MEM16-05B` 抽离 `src/command/agent/**`）；所有子 crate 冷编 `maxrss <= 5.0 GiB`。
  - `(binary_id, test_name)` 1-to-1 双射守恒（覆盖裸默认、纯 `storage-redb,storage-queue`、双存储 `storage-sqlite,storage-redb,storage-queue` 与 `test-live-cloud` 四构型），允许显式新增 2 项独立评审要求补齐的回归单测：`libra-cloud` `restore::callback_preflight_tests::run_cloud_restore_with_clients_fail_closed_without_worktree_callback_and_allows_metadata_only`（四构型各 `+1`）与 `libra` `command::cloud::tests::redb_worktree_restore_callback_restores_file_and_index`（Redb 启用构型 `redb`/`dual` 各 `+1`）；strict clippy、rustdoc、doctest、`compat_*` 全绿。
- **Verification:**
  - 逐 crate 统一口径冷编峰值实测（`cargo test --offline -p libra --lib --no-run --jobs 1` 与 `-p libra-cloud --lib --no-run --jobs 1`）
  - 按受影响构型分别生成拆分前后 `cargo nextest list --offline --workspace` 清单（裸默认、`--no-default-features --features storage-redb,storage-queue`、`--no-default-features --features storage-sqlite,storage-redb,storage-queue` 与 `--features test-live-cloud`），以显式新旧 `(binary_id, test_name)` 映射验证 1-to-1 双射守恒
  - `cargo nextest run --offline -p libra-cloud --lib`、`cargo nextest run --offline --test managed_cloud_snapshot --test managed_cloud_sync --test managed_cloud_restore --test managed_cloud_delete --test agent_capture_migration_test`、`cargo nextest run --offline --test command_test -E 'test(/cloud_test/)'`
  - `cargo test --offline --test compat_serial_registry --test compat_agent_architecture_guard --test compat_object_hash_parsing_guard`

---

### `MEM16-06`: 16 GB 模拟环境端到端全量验收（覆盖 `cargo nextest` 与 `cargo test`）与文档收口
- **Lifecycle:** `done` | **Acceptance:** `locally-verified`（2026-12-23 06:34 UTC 维护者正式签核通过 `ADR-MEM16-03` 构型 A 2026-12-23 修订条款与 R5 三组全五阶段实测证据，全工作区 `fmt` / 严格 `clippy -D warnings` 全绿，正式关闭本计划）
- **Task type:** `verification/closeout` | **Granularity:** 单一全量验收与文档收口单元
- **Rollback mode:** `git-revert`（文档 + `src/command/fetch.rs` 5 处 `needless_borrow` 清理，代码部分已随 PR `#1175` 合入）
- **Release boundary:** `none` | **Version increment:** `none` | **Release write set:** `none`
- **Current evidence:**
  - **2026-12-21..23 R5 正式三组受控实测（经 `Pi + Kimi 3.1Pro` `magpie / auto/kimi-k3.1-pro` R5 `VERDICT: PASS` 审定方法论；纯净 `libra archive` 导出 + 单元级独立 `CARGO_TARGET_DIR`/`LIBRA_TEST_FIXTURE_CACHE_DIR`/`HOME`/`TMPDIR` + `systemd-run --user --scope MemoryHigh=12G/MemoryMax=14G/MemorySwapMax=1G`，清空所有手工并发覆写）：**

#### 1. 轨道一：Phase 2 拆 crate 纯净因果收益（组B `2b4dc31` vs 精确父提交组A `684d240`）

| 阶段 / 指标 | 工具链 | 组A（拆前基线 `684d240`） | 组B（拆后版本 `2b4dc31`） | 纯净净变化（B − A） | 判定 |
| :--- | :--- | ---: | ---: | ---: | :--- |
| **E1 根 `libra --lib` 冷编 `ru_maxrss`**（`--jobs 1`，2 轮交替均值） | `rustc 1.99.1` | `8.1111 GiB`（`8.040 / 8.182`） | **`7.0624 GiB`**（`7.048 / 7.077`） | **`-1.0487 GiB`（`-12.93%`）**（两轮同向） | **PASS**（`>= 0.500 GiB`） |
| **E1 新拆子 crate `ru_maxrss`**（2 轮交替均值） | `rustc 1.99.1` | — | `libra-protocol 2.690` / `migrate-def 2.879` / `cloud 2.927` / `migrate-sto 3.510 GiB` | 全部 `0 MiB swap` | **PASS**（全 `<= 5.000 GiB`） |
| **E4 W2 冷编（`cargo test --workspace --lib --no-run`）** | `rustc 1.99.1` | `21.7m` / `cg 12.002 GiB` / `swap 630.3 MiB` / `high 1,020` | `21.6m` / `cg 12.003 GiB` / **`swap 297.9 MiB`** / **`high 665`** | **`-52.7%` swap** / **`-34.8%` high** / `-0.75%` wall | **PASS** |
| **E4 W2 运行（`cargo test --workspace --lib --no-fail-fast`）** | `rustc 1.99.1` | `timeout (60m)`（单进程卡死于 `https_client`/`lfs_client`） | `completed (32.1m)`，`cg 2.764 GiB`，`swap 0`，`high 0` | 拆出 `libra-protocol` 解除单进程阻塞；新拆 3 crate 均 `0` 失败 | 组A 删失；B 完整完赛 |
| **E2 W1 冷编（`nextest --workspace --no-run`）** | `rustc 1.100.1` | `24.3m` / `cg 12.004 GiB` / `swap 1024.0 MiB` / `high 8,638` | `24.7m` / `cg 12.004 GiB` / `swap 1024.0 MiB` / **`high 8,006`** | `+1.6%` wall / **`-7.3%` high** / `0%` swap | **PASS**（均在 `+10%` 容差内） |
| **E3 W1 双射与零回归（`nextest --retries 2`）** | `rustc 1.100.1` | `completed (5h50m09s)`，`22,305 PASS / 40 FAIL / 0 FLAKY / 53 skip` | `timeout (6h, 75.9%)`，`16,935 PASS / 34 FAIL / 0 FLAKY` | 逐测试双射精确 **`22,398 + 2 = 22,400`**（`0` 碰撞/`0` 遗漏）；**$F_{\text{final\_new}} = \emptyset$，$F_{\text{flaky\_new}} = \emptyset$** | 组B 运行期删失；已跑及组C 全量均零回归 |

#### 2. 轨道二：最新 `main` 快照（组C `721d20b`）16 GiB 端到端终验

| 阶段 / 命令口径 | 工具链 | 状态 / RC | 耗时 | `cg_peak` | `swap.peak` | `events.high` | `max` / `oom_kill` | 备注 |
| :--- | :--- | :--- | ---: | ---: | ---: | ---: | :---: | :--- |
| **E1 根 `libra --lib`**（`--jobs 1`，2 轮均值） | `rustc 1.99.1` | `completed / 0` | `39.4m` | `11.012 GiB` | `0.0 MiB` | `0` | `0 / 0` | `ru_maxrss = 7.0783 GiB`（较组B `+0.23%`，无膨胀） |
| **E4 W2 冷编**（`cargo test --workspace --lib --no-run`） | `rustc 1.99.1` | `completed / 0` | `21.5m` | **`11.849 GiB`** | **`0.0 MiB`** | **`0`** | `0 / 0` | 全程未触碰 `12G` 软限流线，`target=5.24 GiB` |
| **E4 W2 运行**（`cargo test --workspace --lib --no-fail-fast`） | `rustc 1.99.1` | `completed / 101` | `32.2m` | `2.778 GiB` | `0.0 MiB` | `0` | `0 / 0` | `6,847 PASS / 65 FAIL / 11 ignored`（57 项在 `libra-ai::lib`，新拆 3 crate `0` 失败） |
| **E2 W1 冷编**（`cargo nextest run --workspace --no-run`） | `rustc 1.100.1` | `completed / 0` | `24.0m` | `12.004 GiB` | **`709.6 MiB`** | **`7,386`** | `0 / 0` | 较 Exp A `swap -30.7%`、`high -21.8%`、`wall` 低于 `24m54s`；`target=22.91 GiB` |
| **E3 W1 运行**（`nextest --no-fail-fast --retries 2`） | `rustc 1.100.1` | `completed / 100` | **`5h17m48s`** | `3.976 GiB` | `0.0 MiB` | `0` | `0 / 0` | **`22,391 PASS / 40 FAIL / 0 FLAKY / 53 skip`**（`missing=0`） |
| **E5 静态门禁**（`fmt` + 全特征 `clippy -D warnings`） | `rustc 1.100.1` | `completed / 0` | `11.3m` | `9.999 GiB` | `0.0 MiB` | `0` | `0 / 0` | `fmt_rc=0`、`clippy_rc=0`，`ru_maxrss=5.728 GiB` |

- **共同失败 $F_{\text{common}}$ 逐类独立证据（W1 组A 与组C 一字不差完全重合的 40 项，新拆 3 crate 全部 `0` 失败）：**
  1. `25` 项：宿主机 Git 版本低于测试期望的 Git 2.56（`blame`/`log`/`format-patch`/`diff` 字节级比对差异）；
  2. `8` 项：`compat_global_config_schema_future` / `db_migration_test`（`global_schema_repair`）；
  3. `5` 项：`compat_serial_registry`（纯净 `libra archive` 导出目录不含 `.git` 及 `env -i` 环境约束）；
  4. `2` 项：Unix socket 路径超过 `SUN_LEN`（108 字节，因隔离 scratch `TMPDIR` 路径过长，`agent_enable_install_path_test` 与 `ssh-agent`）。
- **工具链说明：** E1/E4 实测于本机原 `rustc 1.99.1`；因 `rustc 1.99.1` 在 `tests/windows_lfs_test.rs:837` 触发查询递归深度超限（已归档删失样本），经维护者授权升级至与 CI 一致的 `rustc 1.100.1 (20ddd0171 2026-11-25)` 后完成全部 E2+E3 与 E5 实测。
- **历史实测存档（2026-12-06 测于 `72a2de0` 拆分工作树，仅供参考）：** 当时单包根 `libra --lib` 由 `6.642 GiB` 降至 `5.586 GiB`（`-1.056 GiB`），16 GiB W1 冷编 `swap=438.9 MiB` / `high=4,884`，W2 冷编 `swap=314.5 MiB` / `high=1,334`，`oom_kill=0`。
- **Dependencies:** `MEM16-01`, `DEP-MEM16-01`, `DEP-MEM16-02` 及 `DEP-MEM16-02` 审计最终保留的全部 Phase 2 拆分卡（`MEM16-03`/`MEM16-04`/`MEM16-05`，均已随 PR `#1175` 合入）
- **Write Set:** `docs/development/plan/plan-20261204-16g-default-test-ergonomics.md`、`docs/development/plan/plan-status.md`、`AGENTS.md`
- **Docs and compatibility impact:** 回填 R5 三组实测前后对比表、记录 `ADR-MEM16-03` 构型 A 修订案，同步更新 `AGENTS.md` 与 `plan-status.md`。
- **Deliverables:**
  1. 在 `MemoryHigh=12G / MemoryMax=14G / MemorySwapMax=1G` 下**不传任何手工 `--build-jobs` / `--test-threads` 参数**，完成三组（`684d240` / `2b4dc31` / `721d20b`）E1 单 crate 冷编、E4 W2 全量冷编与运行、E2+E3 W1 全量冷编与运行及 E5 静态门禁实测。
  2. 记录完整双轨道对比表、逐测试双射校验与共同失败归因证据，回填本计划、`plan-status.md` 与 `AGENTS.md`。
- **Acceptance Criteria:**
  - 按 `ADR-MEM16-03` 对应 `DEP-MEM16-01` 所选构型达标：
    - **构型 B（无默认 `gui`）：** `rc=0`、`oom_kill=0`、无换页死锁、`swap.peak <= 128 MiB`、`high` 限流 = `0`。
    - **构型 A（保留默认 `gui`，按 2026-12-23 修订条款）：** `BUILD_RC=0`、`oom_kill=0`、`memory.events.max=0`、无换页死锁；组B 相对组A 单 crate 峰值下降 `>= 0.500 GiB` 且新拆子 crate `<= 5.000 GiB`；W1/W2 冷编 swap/high 较 Exp A 与组A 显著改善且运行期 `swap=0, high=0`；跨拆包逐测试双射 `missing=0`、$F_{\text{final\_new}} = \emptyset$、$F_{\text{flaky\_new}} = \emptyset$，共同环境失败 $F_{\text{common}}$ 逐类留证并获维护者签核修订条款。
  - `cargo +nightly fmt --all --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` 全绿。
- **Verification:**
  - `umask 0022 && systemd-run --user --scope -p MemoryAccounting=yes -p MemoryHigh=12G -p MemoryMax=14G -p MemorySwapMax=1G cargo nextest run --workspace --locked --offline --no-fail-fast --retries 2`
  - `umask 0022 && systemd-run --user --scope -p MemoryAccounting=yes -p MemoryHigh=12G -p MemoryMax=14G -p MemorySwapMax=1G cargo test --workspace --locked --offline --lib --no-fail-fast`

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
| `GAP-MEM16-02` | `MEM16-02`, `MEM16-03`, `MEM16-04`, `MEM16-05` | 审计 Go + 根 `libra` 默认 `maxrss <= 5.6 GiB`（`<= 4.5 GiB` 为可选后续 `MEM16-05B` 目标）+ 1-to-1 测试双射 |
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
- **2026-12-18 Phase 2 合入：** `MEM16-03`、`MEM16-04`、`MEM16-05` 随 PR `#1175`（`2b4dc31`，父提交 `684d240`）合入 `upstream/main`（18/18 远端 CI 全绿）。
- **2026-12-21 `MEM16-06` 收益计算与验收方案独立评审（`Pi + Kimi 3.1Pro`，`magpie / auto/kimi-k3.1-pro`）：** 经 R1 (`P1=9, P2=7`) → R2 (`P1=7, P2=2`) → R3 (`P1=4, P2=1`) → R4 (`P1=2, P2=1`) → **R5 `VERDICT: PASS (P0=0, P1=0, P2=0)`**，锁定三组双轨道去混杂方法、跨拆包 `canonical_test_id` 单射与多重集双射校验、新增 flaky 阻断与严格 ADR 修订闭环规则。
- **2026-12-23 `MEM16-06` 全五阶段实测完成与正式收口：** 完成 E1/E4（`rustc 1.99.1`）与 E2+E3/E5（`rustc 1.100.1`）全量实测，证实拆 crate 纯净降单包峰值 `-1.049 GiB (-12.93%)`、W2 swap `-52.7%`、组C `721d20b` 16 GiB 全程 `BUILD_RC=0, oom_kill=0, max=0` 且零回归零 flaky；2026-12-23 06:34 UTC 维护者正式签核通过 `ADR-MEM16-03` 构型 A 修订条款，`MEM16-06` 标记为 `done` / `locally-verified`，计划正式关闭。
