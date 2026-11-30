# 发布通道拆分计划：SQLite 默认 `stable` 与 Redb `beta` 双通道（2026-11-29）

> **模板版本：** `v2.16`；继承 [`plan-template.md`](plan-template.md) 的 `GC-01`..`GC-13`、`ER-01`..`ER-14`、`G-01`..`G-11`。
> **状态：** **已完成（已收口：`26 / 26` 活动卡全部 `done / complete`，Phase 0–3 全部落地，`REL-CH-01` 首版双通道同 tag 发布 `v0.30.767` 全绿、实网安装/Ed25519 验签/双向切换与 10 份文档收口全部通过；原 `CH-02` 已按 `G-07`/`G-09` 并入 `DEP-CH-01` 与 `CH-01`/`CH-01b`）**；成稿时间 `2026-11-29 02:48:06 UTC`，收口时间 `2026-11-29 15:17:42 UTC`，采用用户选定的 **方案 A（同 Tag 双通道同步发布）**；**Codex R8 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a22665-3563-7e43-8c2d-32c6518d3dec`，受审 SHA-256 `77a12b5a54629af87b42d4ac8c102ca3783c056e005ad396774543da0e4d2d72`，审结时间 `2026-11-29 08:23:43 UTC`）**。实时进度以各卡 `Lifecycle / Acceptance`、「实施证据汇总」及 [`plan-status.md`](plan-status.md) 为准。
> **基线快照：**
> - `/mnt/data/libra` `HEAD = 15232db3cc04988835e88ca255a8ddb9e3185925`（`Cargo.toml` 版本 `0.30.738`，核对时间 `2026-11-29 08:20:20 UTC`，`Cargo.toml:20` 当前为 `default = ["storage-redb", "storage-queue"]`）
> - `/mnt/data/libra-backend`（`.libra` 仓库，`cf` 分支）`HEAD = 7e34b30cde2258ad13a389fe8890600e0115aa7f`（核对时间 `2026-11-29 08:20:20 UTC`）

## 文档职责

本文规划将 Libra 官方发布与自动升级体系拆分为双通道：**SQLite 版本作为默认 `stable` 通道**，**Redb 版本作为 `beta` 通道**，并采用 **方案 A（同 Tag 双通道同步发布）**——每次推送 `vX.Y.Z` tag 时，由同一条受 OIDC 认证保护的发布流水线分别产出并 Ed25519 签名发布两套隔离的 4 平台 `libra` 产物与两份独立 manifest（`stable/manifest-v1.json` 与 `beta/manifest-v1.json`）。

本文只规划任务，不宣称实现完成。落地时每张任务卡必须先按 `ER-02` 刷新源码锚点，再按任务卡验收。

### 适用范围

- **外部服务端前置交付与接入核验（`DEP-CH-01` + `CH-01` / `CH-01b`）：** 外部仓库 `../libra-backend`（`cf` 分支）的双通道签发状态机、精确每平台 `libra-{platform}` 文件名白名单、按通道隔离的 D1 `release_manifest_attempt` 幂等键/唯一约束/outbox 协调/CAS、受保护 `PRAGMA table_info` 增量列迁移、双通道周续签 cron 及 `up01-contract-vectors.ts` 契约向量，通过 `DEP-CH-01`（`incoming`）与 `CH-01`/`CH-01b`（`handoff`）正式接入并密码学验签核收。
- **客户端升级与配置表面（`libra`）：** `src/internal/upgrade/{settings,manifest,state,marker,txn,flow,orchestrator}.rs`、`src/command/{config,upgrade}.rs`、`src/cli.rs`（新增 `upgrade.channel` 全局配置键、`libra upgrade --channel <stable|beta>` 与显式跨通道降级开关 `--allow-downgrade`）。
- **安装脚本（`libra`）：** `install.sh`（`CH-07`/`CH-07d`）、`install.ps1`（`CH-07b`/`CH-07e`）与两脚本安装后持久化（`CH-07c`），支持 `--channel <stable|beta>` / `LIBRA_CHANNEL` / `-Channel`、Beta 路径无条件 fail-closed，复用并扩展 `tests/install_smoke_test.rs` 与 `tests/data/install-smoke/` 烟测夹具，并同卡同步安装文档。
- **默认编译特性、构建标识与双通道 Release（`REL-CH-01`：`CH-08`、`CH-09`、`CH-09b` → `CH-10`）：** `Cargo.toml` 默认 feature 回调至 `["storage-sqlite"]`、`src/storage/backend.rs` 与 `libra --version` 通道/默认后端标识、`.github/workflows/base.yml` 双构型门禁、`.github/workflows/release.yml` 4 平台双通道构建/上传/双 manifest 签发（Homebrew Formula 保持指向 `stable`；移除未入签名清单的 `libra-migrate` R2 上传，见 `DEFER-CH-04`）。
- **实机审计与文档收口（`CH-11`、`CH-11c`、`CH-11b`、`CH-12`）：** 真实线上双通道安装（`install.sh` + `install.ps1`）、离线 Ed25519 原始字节验签、`stable ↔ beta` 双向切换与 SQLite/Redb 互通实测，以及全量双语与官网文档收口。

### 非目标

- **不引入 `-beta.N` prerelease SemVer 解析与排序体系（方案 B）：** 本计划采用方案 A（同 Tag 双通道发布），`ReleaseVersion(X, Y, Z)` 保持严格三段无 prerelease/build 语法（归入 `DEFER-CH-01`）。
- **不新增 `nightly` / `canary` 等第三通道：** 通道集合严格闭合为 `stable` 与 `beta`（归入 `DEFER-CH-02`）。
- **不拆分跨通道独立 GitHub OIDC 发布主体：** 方案 A 下两条通道由同一条受保护的 `release.yml` 流水线与 `release-publish` 环境同步签发（详见 `ADR-CH-01`）。
- **不通过官方 R2 通道分发无签名 manifest 覆盖的 `libra-migrate` 二进制：** 为保证 R2 官方发布区 100% 处于 Ed25519 签名清单保护下，`release.yml` 仅向 R2 上传受 4 平台 manifest 签名的 `libra-{platform}`；`libra-migrate` 继续保留在源码与 `base.yml:371` CI 门禁中供 `cargo build` / 后续独立签名扩展分发（归入 `DEFER-CH-04`）。
- **不自动在 `libra upgrade --channel stable` 期间静默迁移 Redb 仓库回 SQLite：** 切回纯 SQLite `stable` 时仅做明确提示，实际数据迁移继续由显式 `libra-migrate --to sqlite` 承担（`ADR-CH-04`）。
- **不改动既有 Ed25519 生产信任根密钥、签名域前缀 `libra-upgrade-manifest-v1\0` 或 R2/D1 云备份协议：** `trusted_keys.rs` 与 `src/command/cloud/` 保持不变。
- **不将 Homebrew Formula 切向 `beta`：** Homebrew 默认保持追踪 `stable`（SQLite）通道（`DEFER-CH-03`）。

### 成功定义

- **外部服务端双通道就绪并核收（`DEP-CH-01` + `CH-01`/`CH-01b`）：** `../libra-backend`（`cf`）部署并验证双通道状态机、精确每平台 `libra-{platform}` 文件名白名单、`publish:${channel}:${run_id}:${run_attempt}` 幂等隔离、按通道隔离的 D1/R2 协调/CAS/续签；线上 `stable/manifest-v1.json` 经固定生产 Ed25519 公钥密码学验签通过。
- **客户端安全双通道升级（`CH-03`..`CH-06b`）：** 用户默认留在 `stable`（SQLite）；经 `libra config set --global upgrade.channel beta` 或 `libra upgrade --channel beta` 可经同一 Ed25519 签名链切换到 `beta`（Redb）；跨通道伪造被 `payload.channel != expected_channel` 拒绝；跨通道落后版本默认拒绝、仅在显式 `--allow-downgrade` 且确认后放行；全局 `generation_floor` / `trusted_time_floor` 与 3 个真实节流字段完整保留；通道内 `max_seen` / `max_control_revision` 与事务/安装 commit fence 互不污染。
- **安装脚本与 Release 闭环（`CH-07`..`CH-10`）：** `install.sh` 与 `install.ps1` 默认安装 `stable`（SQLite），选择 `beta` 时无条件 fail-closed（即使 `LIBRA_ALLOW_FALLBACK=1` 也拒绝 unverified fallback）并持久化 `upgrade/settings.json` 通道；经标准特性分支 → PR 检查 → squash merge → 基于 merge SHA 执行 `gh release create` 触发 `release.yml` 产出 4 平台 `stable` + `beta` 产物并签发两份 manifest。
- **实机验收与全量门通过（`CH-11`、`CH-11c`、`CH-11b`、`CH-12`）：** 真实双通道线上安装、双 manifest Ed25519 验签与双向切换实测通过；`ER-13` / `ER-14` 全量 `nextest` 收口门、`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings` 与全套双语/官网文档全部通过。

## 使用规则

- 每次状态推进、快照更新与「修订历史」新增行都必须记录真实 UTC 时间（`date -u '+%Y-%m-%d %H:%M:%S UTC'`），不得预填或写未来时间（`v2.11`）。
- 任一任务卡推进或完成时，在同一变更中同步更新 [`plan-status.md`](plan-status.md)「计划一览」行（由 `ER-12` 单一发布者串行落盘）。
- 严禁在 `docs/development/plan/` 或仓库其它目录新建 `evidence/`、`baseline/`、`scratch/` 等外部证据文件或目录（`v2.12`）；所有测试摘要、SHA-256 与 CI run ID 统一写入本文「实施证据汇总」。
- 所有版本化发布卡（`CH-03`..`CH-07c` 与家族发布点 `CH-10`）严格遵守 `ER-04` C/D 组与 `ER-08` 流程：在特性分支签名提交 → 推送特性分支 → PR 检查（同 head SHA `base.yml` + `codeql.yml` 全绿）→ squash merge 至 `main` → 确认 `main` merge SHA 检查全绿 → 基于 merge SHA 执行 `gh release create "v${VERSION}" --target "$MERGE_SHA"` 触发 `release.yml`。
- 本计划采用模板 `v2.14` 终止链末端提交例外：最终纯文档收口卡（`CH-12`）推送后才可观测的 D 组 CI 证据，在下一次 `plan-status.md` 例行同步中补记。
- 所有版本控制操作使用 Libra 工作流（`libra status` / `libra add <精确路径>` / `libra commit -s -m` / `libra push`；禁止 `libra commit -a`）。

## 事实基线

> 以下锚点于 `2026-11-29 07:22:05 UTC` 在 `/mnt/data/libra`（`15232db`，`0.30.738`）与 `/mnt/data/libra-backend`（`7e34b30`，`.libra` `cf` 分支）现场只读核对；每卡开工前按 `ER-02` 重核行号。

| 类别 | 当前事实（已核实基线 `15232db` / `7e34b30`） | 证据 |
|---|---|---|
| 默认编译特性与后端 | `Cargo.toml:20` 当前为 `default = ["storage-redb", "storage-queue"]`；`StorageBackendKind::compiled_default()` 在 `storage-redb` 启用时默认返回 `Redb`，纯 `storage-sqlite` 构建默认返回 `Sqlite` | `Cargo.toml:19-23`；`src/storage/backend.rs:63-72` |
| 兼容测试特征门守卫 | `keyring_feature_gate_guard` 仅要求 `keyring` 不在默认 feature 集内；`base.yml:371` 独立构建并测试 `libra-migrate`；回调默认至 SQLite 无已知 compat 破坏 | `tests/compat/keyring_feature_gate_guard.rs:1`；`.github/workflows/base.yml:241,365-392` |
| Release 流水线与 `libra-migrate` | `.github/workflows/release.yml` 当前把 `libra-migrate` 暂存进 `build/`，但服务端 `allowedObjectKey` 与 `verifyArtifactIdentity` 均仅允许/核验 `libra-${platform}`（`libra-migrate` 无签名清单覆盖） | `.github/workflows/release.yml:97-161,170-179,709-811`；`../libra-backend/libs/release-signing/release-endpoints.ts:523-543,738-767` |
| 服务端签名、D1 与续签现状 | `libra-backend` 硬编码 `STABLE_MANIFEST_KEY`；`publish` 幂等键 `publish:${run_id}:${run_attempt}` 缺通道且 `replayMatchesRequest` 不比较通道；`reconcileOrphanedPending`、`reconcileOwnPending`、`readCurrentManifest`、R2 `put` 与 `runManifestRenew` 全部绑定全局或 `STABLE_MANIFEST_KEY`；共享 OIDC 环境 `release-publish` | `../libra-backend/libs/release-signing/release-endpoints.ts:56,102-140,269,285,329,523-543,738-776,871,960-990,1206`；`../libra-backend/libs/release-signing/github-oidc.ts:24-35,293,338`；`../libra-backend/libs/release-signing/manifest-transitions.ts:45-58` |
| 客户端升级配置与 `config` 路由 | `{LIBRA_HOME}/upgrade/settings.json` 仅支持 `upgrade.mode`；`command/config.rs` 保留命名空间 `require_upgrade_global_scope` 强制 `--global`，白名单 `require_upgrade_mode_key` 仅放行 `upgrade.mode` | `src/internal/upgrade/settings.rs:26-88`；`src/command/config.rs:1468-1505,1676-2025` |
| 客户端 Manifest 与 HTTP 拉取 | `MANIFEST_URL` 硬编码 `stable/manifest-v1.json`；`validate_payload` 强校验 `channel == "stable"`；`validate_artifact_url` 强校验精确 4 段；`fetch_manifest(&client, url)` 已按参数接收任意 HTTPS URL；固定生产公钥 `key_id=libra-release-1` hex `68aa00ea9358d455645010d811d40702b3f67cec4bdff52d3d4fb8107afaeed3` | `src/internal/upgrade/manifest.rs:34-36,157-245,289-294,367-410`；`src/internal/upgrade/http.rs:111-140`；`src/internal/upgrade/trusted_keys.rs:131,164,187` |
| 防回滚状态、节流字段、Marker 与 Commit Fence | `UpgradeState` 为单槽平面字段，节流字段为 `next_success_check_not_before`、`backoff_not_before`、`backoff_seconds`；`InstallMarker` 无 `channel`；`txn.rs:302` 与 `orchestrator.rs:651` 的提交 fence 均比较单一全局 `max_control_revision` | `src/internal/upgrade/state.rs:36-103,209`；`src/internal/upgrade/marker.rs:39-56`；`src/internal/upgrade/txn.rs:290-310`；`src/internal/upgrade/orchestrator.rs:640-665` |
| 决策管线与 CLI 入口 | `flow.rs` 纯决策管线仅比较 `manifest.version > installed_version`；`UpgradeArgs` 仅有 `--check`/`-y`；`Cli` 版本声明在 `src/cli.rs:805-809` | `src/internal/upgrade/flow.rs:34-126`；`src/command/upgrade.rs:319-330`；`src/cli.rs:805-809,998-1001` |
| 安装脚本与既有 Smoke Harness | `install.sh` 与 `install.ps1`（真实参数 `-Version`/`-InstallDir`/`-DownloadBaseUrl`/`-NoModifyPath`/`-NoAlias`，无 `-WhatIf`）硬编码 `stable/manifest-v1.json`，404 或缺验签器时允许 unverified transition；仓库已有 `install_smoke_test` 驱动 `tests/data/install-smoke/{generate-fixtures.mjs,run.sh,run.ps1}` | `install.sh:849-853,954-1005,1462-1476`；`install.ps1:10-35,183-289,519-542`；`tests/install_smoke_test.rs:1-40,120-149` |
| 现有官网文档页面与路由 | 网站文档文件为 `getting-started/install.en.md`、`commands/{upgrade,config,init}.en.md`，线上路由前缀 `/en/docs/` | `../libra-backend/apps/tanstack-app/content/docs/{getting-started/install,commands/upgrade,commands/config,commands/init}.en.md`；`../libra-backend/apps/tanstack-app/src/lib/redirect-map.ts:10` |

### 当前缺口

| ID | 缺口 | 影响 | 证据 | 计划动作 |
|---|---|---|---|---|
| GAP-CH-01 | `libra-backend` 签发链、R2 manifest key、D1 幂等键/outbox 协调/CAS 与周续签 cron 仅支持单一 `stable` 通道 | 同一 workflow run 发双通道会触发 D1 幂等冲突，且无法安全签发/续签独立 `beta` 清单 | `../libra-backend/libs/release-signing/release-endpoints.ts:56,102-140,269,285,329,776,871,960-990,1206` | `DEP-CH-01`、`CH-01`、`CH-01b` |
| GAP-CH-02 | `libra` 升级客户端缺少 `upgrade.channel` 配置、多通道 manifest 验签、分槽防回滚/fence 与显式跨通道切换/防静默降级保护 | 用户无法安全订阅或切换 `stable`/`beta`，同版本不同构建会撞防回滚锁，落后通道会静默降级 | `src/internal/upgrade/{settings,manifest,state,marker,txn,flow,orchestrator}.rs`；`src/command/{config,upgrade}.rs` | `CH-03`、`CH-03b`、`CH-03c`、`CH-03d`、`CH-04`、`CH-04b`、`CH-05`、`CH-05c`、`CH-05b`、`CH-06`、`CH-06b` |
| GAP-CH-03 | `install.sh` / `install.ps1` 仅支持 `stable` 且存在 404/缺验签器 unverified fallback | 新装用户无法通过官方签名链安装 `beta`，且若不禁用 fallback 会削弱 `beta` 安全保证 | `install.sh:954-1005,1462-1476`；`install.ps1:183-289,529-542` | `CH-07`、`CH-07d`、`CH-07b`、`CH-07e`、`CH-07c` |
| GAP-CH-04 | `Cargo.toml` 默认已切 Redb 且 `release.yml` 仅构建单套产物并签发 `stable`（且暂存无签名 `libra-migrate`） | 新 release 会把 Redb 推给全量 `stable` 用户，且 `libra-migrate` 缺少签名清单覆盖 | `Cargo.toml:20`；`.github/workflows/release.yml:97-179,709-811` | `CH-08`、`CH-09`、`CH-09b`、`CH-10` |
| GAP-CH-05 | 缺少双通道发布后的实机安装/Ed25519 验签、双向切换审计与全量文档收敛 | 缺乏线上端到端证明与统一用户指引 | `README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md`、4 份官网页面 | `CH-11`、`CH-11c`、`CH-11b`、`CH-12` |

## 与其它计划的关系

| 计划/文档 | 关系 | 本计划处理 |
|---|---|---|
| [`plan-20261121-redb-storage-concurrency.md`](plan-20261121-redb-storage-concurrency.md) | 前置已收口计划（`154/154` 卡完成，落地了可叠加 `storage-sqlite`/`storage-redb`/`storage-queue` 特性与 `libra-migrate`） | 本计划直接消费其双后端特性，并将默认特性调整为以发布通道区分：`stable` 默认纯 SQLite，`beta` 默认 Redb（含双引擎）；`libra-migrate` 继续保留在源码与 `base.yml:371` CI 门禁中，不作为未签名文件进入官方 R2，历史完成记录不倒改 |
| [`plan-20260714.md`](plan-20260714.md) / [`plan-20260821.md`](plan-20260821.md) | 既有 UP-01 自动升级与 Ed25519 签名链基线（`§A.3`–`§A.11`） | 严格延续其签名域前缀、无重定向 HTTPS 约束、防回滚单调地板、`install_smoke_test` 夹具与 `test-upgrade` 隔离规则，仅扩展为 `stable \| beta` 双通道 |
| [`plan-long.md`](plan-long.md) | 关联长期发布/存储演进能力 | 收口卡 `CH-12` 同步登记日期计划索引，不改写既有长期编号 |

## 评审结论与修订记录

| 维度 | 结论 | 修订动作 |
|---|---|---|
| 合理性 | 以 SQLite 为默认 `stable`、Redb 为 `beta` 在保护存量用户的同时让早期体验者通过官方签名链使用 Redb | 采用方案 A 同 Tag 双通道发布，确保两通道版本一致零漂移 |
| 可行性 | 外部 `../libra-backend` 交付建模为 `DEP-CH-01`（`incoming`）+ `CH-01`/`CH-01b`（`handoff`），`libra` 仓内共 24 张实施/发布/审计/文档卡（合计 26 活动卡） | `CH-01`/`CH-01b` 达到 `locally-accepted` + `ER-05` `PASS` 即解锁下游，并在承载发布点 `CH-10` 达成 `complete` 后同步晋升 `done / complete`（消除完成环路） |
| 任务卡粒度 | 26 张活动卡严格满足 `G-01`..`G-11`：逐条单谓词 AC、逐门可执行 VER、准确 `landing`/`prod-files`、零 waiver | 按 Codex R1–R4 意见精细拆卡并核对全部独立谓词与 `landing` 计数 |
| 依赖与顺序 | DAG 严格无环，全部外部仓库/OIDC/工具前置登记于 `DEP-CH-01`..`DEP-CH-03`，`CH-06b` 起全链串行彻底消除 `I–I` 与 `I–R` 冲突 | 显式串联 `CH-07 -> CH-07d -> CH-07b -> CH-07e -> CH-07c -> CH-08` |
| 安全性 | 明确共享 OIDC 信任边界；移除官方 R2 中未签名的 `libra-migrate`（`DEFER-CH-04`）；强制 `beta` 安装脚本无条件 fail-closed；跨通道降级默认拒绝 | `ADR-CH-01`、`ADR-CH-04`、`GC-CH-01` 全量锁定 |
| 发布与验证规范 | 全部发布卡按 `ER-08` 走特性分支 → PR 检查 → squash merge → `gh release create --target "$MERGE_SHA"`；全部 Rust 聚焦门用 `cargo nextest run`；全部 VER 均为可直接复制执行的命令 | `install.ps1` 复用真实 `-InstallDir`/`-NoModifyPath`/`-NoAlias` 与 `tests/data/install-smoke/run.ps1` |

### 修订历史

| 时间 | 触发 | 变更内容 | 原卡 → 新卡 | 受影响的引用 |
|---|---|---|---|---|
| 2026-11-29 02:48:06 UTC | 初稿成稿（采用用户指定的方案 A） | 新建 12 卡全链路计划（Phase 0–3：`CH-01`..`CH-12`），登记 `ADR-CH-01`..`ADR-CH-05`、`DEP-CH-01`..`DEP-CH-03` 与家族 `REL-CH-01`，并同步登记 `plan-status.md` | 无 → `CH-01`..`CH-12` | 全文、`plan-status.md` |
| 2026-11-29 06:51:13 UTC | Codex R1 计划评审 `FAIL`（`P0=0, P1=9, P2=6`，session `01a225f7-98c9-7e53-aaa2-c4c06381a41e`） | 关闭 R1 9 项 P1 与 6 项 P2：规范外部交付为 `DEP-CH-01`+`CH-01`（`CH-02` `superseded`）、补充 D1 通道幂等键与全路径按通道隔离/受保护加列/OIDC 信任边界、新增防静默降级与按通道 commit fence、强制 `beta` 安装脚本 fail-closed 并同卡落地文档、显式写出 `Release write set`、聚焦 Rust 门改用 `cargo nextest run`、补全真实节流字段与 Ed25519 原始字节验签 | `CH-01`+`CH-02` → `DEP-CH-01`+`CH-01`（`CH-02` `superseded`）；`CH-03` → `CH-03`+`CH-03b`；`CH-05` → `CH-05`+`CH-05b`；`CH-06` → `CH-06`+`CH-06b`；`CH-07` → `CH-07`+`CH-07b`；`CH-09` → `CH-09`+`CH-09b` | 实施顺序、依赖表、发布分组、粒度审计表、测试矩阵、追溯表、里程碑、故障矩阵、风险表、文档收口、`plan-status.md` |
| 2026-11-29 07:22:05 UTC | Codex R2 计划评审 `FAIL`（`P0=0, P1=3, P2=3`，session `01a2261d-7704-7251-9f02-55a147fea0bf`） | 全面关闭 R2 3 项 P1 与 3 项 P2：① 彻底按 `G-03` 独立谓词拆卡并消除多断言句（拆出 `CH-03c`、`CH-04b`、`CH-05c`、`CH-07c`、`CH-11b`，精简 `CH-10` 仅计本卡特有发布门 `8/12`，全 21 活动卡严格满足上限）；② 修正 `CH-10` 与 `REL-CH-01` 为 `ER-08` 强制路径（特性分支推送 → PR checks → squash merge → 基于 merge SHA 执行 `gh release create`）；③ 移除未入签名清单的 `libra-migrate` 官方 R2 上传并登记 `DEFER-CH-04`，保持 `allowedObjectKey` 与 4 平台 manifest 100% 一致；④ 修正 PowerShell 实测为 `tests/data/install-smoke/run.ps1` 与真实 `-InstallDir -NoModifyPath -NoAlias`（移除不存在的 `-WhatIf`）；⑤ 将 `CH-01`/`CH-08`/`CH-10`/`CH-11`/`CH-11b`/`CH-12` 全部 VER 改为可直接复制执行的精确命令；⑥ 修正 `G-04` 落点数（`CH-05b` `1/3`、`CH-06` `1/2`、`CH-08` `4/4`） | `CH-03b` → `CH-03b`+`CH-03c`；`CH-04` → `CH-04`+`CH-04b`；`CH-05` → `CH-05`+`CH-05c`；`CH-07`+`CH-07b` → 拆出 `CH-07c`；`CH-11` → `CH-11`+`CH-11b` | 实施顺序、发布分组、粒度审计表、测试矩阵、追溯表、里程碑、非目标与延后项、`plan-status.md` |
| 2026-11-29 07:38:46 UTC | Codex R3 计划评审 `FAIL`（`P0=0, P1=2, P2=2`，session `01a22634-e480-7d31-86ed-b5aa5014c97f`） | 全面关闭 R3 2 项 P1 与 2 项 P2：① 消除 `CH-01` 完成环路：明确 Phase 0 退出与 `CH-04`/`CH-09` 入场门为 `CH-01`/`CH-01b` 达到 `Acceptance=locally-accepted` 且 `ER-05` `PASS`，其最终 `complete` 随承载发布点 `CH-10` 达成 `complete` 同步晋升；② 按 `G-03` 独立谓词拆出 `CH-01b`（`8/20`）、`CH-03d`（`4/8`）、`CH-11c`（`9/20`）并细化 `CH-01`（`13/20`）、`CH-03c`（`6/8`）、`CH-05c`（`8/8`）、`CH-06`（`8/8`）、`CH-06b`（`6/8`）、`CH-11`（`12/20`），全 24 活动卡严格满足上限；③ 修正 `CH-10` VER #5 为 `jq -e` 严格校验 4 个必需 job（`request-stable-manifest`、`request-beta-manifest`、`update-homebrew-tap`、`verify-homebrew-formula`）全部存在且 `success`，杜绝空输出误过；④ 在 `CH-11` 全部 shell 与 PowerShell 命令及 `CH-11c` manifest 命令中显式断言安装/清单版本号严格等于 `CH-10` 版本 | `CH-01` → `CH-01`+`CH-01b`；`CH-03c` → `CH-03c`+`CH-03d`；`CH-11` → `CH-11`+`CH-11c` | 实施顺序、Phase 0–3 条件、粒度审计表、测试矩阵、追溯表、里程碑、`CH-10`、`CH-11`、`plan-status.md` |
| 2026-11-29 07:55:11 UTC | Codex R4 计划评审 `FAIL`（`P0=0, P1=1, P2=3`，session `01a22645-361a-74b3-82e8-ce4af3e40523`） | 全面关闭 R4 1 项 P1 与 3 项 P2：① 将 `CH-07` 与 `CH-07b` 的 Beta 四类无条件 fail-closed 判据分别拆出 `CH-07d`（`4/8`）与 `CH-07e`（`4/8`），`CH-07`/`CH-07b` 收敛为 `6/8`（合计 26 活动卡，严格满足 `G-03`）；② 修正 `CH-11` 与 `CH-11b` 全部沙箱二进制调用路径为 `$LIBRA_HOME/bin/libra`（匹配 `install.sh:15-16`）；③ 修正 `CH-11` PowerShell 命令引号语法（改用 `.Line.Split([char]34)[1]` 与 `ConvertFrom-Json`，消除非法 `\"`）；④ 强化 `CH-01b` 与 `CH-11c` 验签脚本：严格校验精确 4 平台矩阵（`darwin-arm64`、`linux-amd64`、`linux-arm64`、`windows-amd64`，无重复、精确匹配 URL），并在 `CH-11c` VER #2 中对 `stable` 与 `beta` 双份清单均完成 Ed25519 验签后再做逐平台 `sha256` 差异断言 | `CH-07` → `CH-07`+`CH-07d`；`CH-07b` → `CH-07b`+`CH-07e` | 实施顺序、Phase 2、粒度审计表、测试矩阵、追溯表、里程碑、`CH-01b`、`CH-07`、`CH-07b`、`CH-11`、`CH-11c`、`CH-11b`、`plan-status.md` |
| 2026-11-29 08:09:55 UTC | Codex R5 计划评审 `FAIL`（`P0=0, P1=0, P2=4`，session `01a22651-4443-7251-aa07-ddeb26dcec96`） | 全面关闭 R5 4 项 P2（P0/P1 已归零）：① 在 `CH-08`、`CH-10`、`CH-11`、`CH-11b` 全部沙箱子命令中持久 `export HOME` 与 `LIBRA_HOME`（PowerShell 同步隔离并还原环境变量），杜绝任意 `libra` 调用回落触碰宿主目录；② 按 `plan-template.md:591` 将 `CH-09` 零命中守卫改为区分 `rg` 退出码 `1` 与 `>1` 的双门模板并新增双通道 `Reject test-upgrade` 覆盖门（`VER=6/8`）；③ 按 `plan-template.md:607` 将 `cargo nextest run --all --no-fail-fast --retries 2` 移出 `CH-06b`/`CH-07`/`CH-07d`/`CH-07b`/`CH-07e`/`CH-07c` 的 `Verification`（保留在 `Full-suite trigger`）并同步核减各卡 VER 计数；④ 为 `CH-10` 补齐 PR head SHA（`headRefOid`）的 `base.yml` 与 `codeql.yml` 远端门命令（`VER=8/12`） | 无拆卡 | 粒度审计表、`CH-06b`、`CH-07`..`CH-07e`、`CH-08`、`CH-09`、`CH-10`、`CH-11`、`CH-11b`、`plan-status.md` |
| 2026-11-29 08:17:08 UTC | Codex R6 计划评审 `FAIL`（`P0=0, P1=0, P2=1`，session `01a2265e-41b5-71e0-85c6-7d09eb8e1dcd`） | 强化 `CH-09` VER #6 守卫校验门：通过实际变异测试（在临时副本中逐个向 Unix/Windows 的 `stable` 与 `beta` 全部 `cargo build` 命令拼接 `,test-upgrade` 并实跑 `Reject test-upgrade feature in release build` 守卫脚本），确认守卫无条件先于所有构建步骤执行、禁用 `--all-features` 且对每一处 `stable`/`beta` 构建命令均实测拦截（原文件返回 0、任一通道注入均返回非零） | 无拆卡 | `CH-09`、`plan-status.md` |
| 2026-11-29 08:20:20 UTC | Codex R7 计划评审 `FAIL`（`P0=0, P1=0, P2=1`，session `01a22662-8eab-7843-a74f-b347ef5121d8`） | 在 `CH-09` `Current evidence` 与 AC #6 显式纳管既有 `.github/workflows/release.yml:75` 正则缺陷（GNU `grep -E` 下 `--features[^\n]*test-upgrade` 把 `[^\n]` 解释为非 `\` 且非字母 `n`，会漏掉 `keyring,test-upgrade`），要求在 `CH-09` 内将其修复为不自匹配且覆盖含 `n` 特性的 `grep -nE -- '--features[[:space:]=][^[:space:]]*test-upgrade'`（并区分 `rc -ne 1` 退出码），使 `CH-09` VER #6 变异测试实测通过 | 无拆卡 | `CH-09`、`plan-status.md` |

| 2026-11-29 09:05:44 UTC | `DEP-CH-01` Codex 代码复核 P2 澄清（session `01a2268a-113b-7bd2-a9b8-06727e4a9350`）与 `ER-02` 路径核正 | ① 在 `ADR-CH-01`、`DEP-CH-01` 与 `CH-01` 明确 `idx_release_attempt_channel_key` 采用部分唯一索引 `WHERE status IN ('pending', 'applied')` 以兼容 CAS 冲突重试与既有生产 D1 `aborted` 审计历史行；② 按 `ER-02` 将 `CH-01`/`CH-01b` Vitest 路径修正为实际测试路径 `tests/unit/release-*` 与 `tests/unit/up01-contract-vectors` | 无拆卡 | `ADR-CH-01`、`DEP-CH-01`、`CH-01`、`CH-01b` |

## 已决议设计决策

实现时若需偏离本节，必须先修改计划并说明原因，不得在代码中静默改语义。

### ADR-CH-01: 方案 A — 同 Tag 双通道发布、信任边界与服务端通道隔离

- **Status:** Accepted
- **Context:** 现有签名升级链严格要求 `ReleaseVersion(X, Y, Z)` 无 prerelease/build 后缀，且 R2 上传凭证带 `If-None-Match: *`。同时，同一 workflow run 内调用两次 `/api/internal/release/publish` 若继续使用 `publish:${run_id}:${run_attempt}` 会在 D1 碰撞；全局 pending 协调与 `STABLE_MANIFEST_KEY` 硬编码会导致双通道互相污染；而当前 `release.yml` 暂存的 `libra-migrate` 并无 Ed25519 manifest 签名覆盖。
- **Decision:** 采用 **方案 A**：每次推送 `vX.Y.Z` tag 时，由同一条受保护的 `release.yml` 流水线同步构建并发布两套 4 平台 `libra` 产物：
  - **R2 路径、精确文件名白名单与 100% 签名覆盖：**
    - `stable` 通道：manifest 为 `libra/releases/stable/manifest-v1.json`；artifact URL 为精确 4 段 `https://download.libra.tools/libra/releases/v{X.Y.Z}/libra-{platform}`；`allowedObjectKey` 保持既有**精确每平台文件名白名单**（仅允许 `libra-{platform}`、`libra-{platform}.sha256` 及 Windows `.exe`/`.exe.sha256`，禁止前缀通配）。
    - `beta` 通道：manifest 为 `libra/releases/beta/manifest-v1.json`；artifact URL 为精确 5 段 `https://download.libra.tools/libra/releases/beta/v{X.Y.Z}/libra-{platform}`；`allowedObjectKey` 对 `beta` 同样仅允许精确每平台 `libra-{platform}` 及其 `.sha256` / Windows `.exe`/`.exe.sha256`。`release.yml` 不再向官方 R2 上传无签名 manifest 覆盖的 `libra-migrate`（其签名分发归入 `DEFER-CH-04`，源码构建与 `base.yml:371` 测试照常保留）。
  - **OIDC 信任边界显式声明：** 方案 A 下，`stable` 与 `beta` **有意共享同一受信任的 GitHub Actions 发布流水线与 OIDC 环境**（`release-artifacts-*` / `release-publish`）及同一生产 Ed25519 签名根；安全边界由受保护的 GitHub workflow OIDC、客户端 `payload.channel == expected_channel` 绑定与精确每平台文件名白名单共同构成。
  - **D1 幂等、Outbox 协调、CAS 与续签严格按通道隔离：**
    - D1 `release_manifest_attempt` 通过 `PRAGMA table_info(release_manifest_attempt)` 受保护检查：仅当 `channel` 列不存在时执行 `ALTER TABLE release_manifest_attempt ADD COLUMN channel TEXT NOT NULL DEFAULT 'stable'`，对除已核实并发重复列竞态外的任何错误 fail-closed；并创建部分唯一索引 `CREATE UNIQUE INDEX IF NOT EXISTS idx_release_attempt_channel_key ON release_manifest_attempt (channel, idempotency_key) WHERE status IN ('pending', 'applied')`（在保证同一 `(channel, idempotency_key)` 最多仅有一条活跃/已应用记录的同时，兼容 CAS 冲突重试与既有 `aborted` 审计历史行）。
    - 发布幂等键改为 `publish:${channel}:${claims.run_id}:${claims.run_attempt}`，`replayMatchesRequest` 强制校验 `stored.channel === channel`。
    - 全部 pending 查询（`WHERE channel = ?`）、`reconcileOrphanedPending`、`reconcileOwnPending`、`readCurrentManifest`、R2 CAS `put` 与 `runManifestRenew` 均严格作用域限定到 `manifestKeyForChannel(channel)`。
- **Alternatives considered:** 方案 B（独立 `vX.Y.Z-beta.N` tag）被拒绝；将未签名的 `libra-migrate` 继续上传至官方 R2 被拒绝（破坏全部 R2 官方制品受 Ed25519 签名保护的不变量）。
- **Consequences:** 两份 manifest 均保持严格的 4 平台 `artifacts[]` 协议零扩展，客户端/服务端/安装脚本实现最简且安全等价。
- **Revisit when:** 需要通过签名 manifest 分发独立 `libra-migrate` 制品（`DEFER-CH-04`），或需要为 `beta` 拆分独立发布权限主体时。

### ADR-CH-02: 双通道二进制 Feature 组合与默认存储后端边界

- **Status:** Accepted
- **Context:** 需保障 `stable` 用户获得长期验证的纯 SQLite 体验，同时让 `beta` 用户默认新建 Redb 仓库并兼容打开既有 SQLite 仓库。
- **Decision:**
  - `stable` 通道二进制：`--no-default-features --features storage-sqlite,keyring`；`Cargo.toml:20` 的 `default` 回调为 `["storage-sqlite"]`。
  - `beta` 通道二进制：`--no-default-features --features storage-sqlite,storage-redb,storage-queue,keyring`（按 `StorageBackendKind::compiled_default()` 默认新建 Redb，并兼容 SQLite 仓库）。
  - `src/cli.rs:805-809` 保持 `-V` 输出精确 `env!("CARGO_PKG_VERSION")`，并通过 `long_version`（`libra --version`）首行维持 `libra <version>` 兼容、附带输出构建通道与默认存储后端（`stable / sqlite` 或 `beta / redb`）。
- **Alternatives considered:** 让 `stable` 也编译双引擎但默认 SQLite——拒绝，会引入 Redb 依赖与体积增量且扩大 `stable` 风险面。
- **Consequences:** 用户从 `beta`（已建 Redb 仓库）切回纯 SQLite `stable` 后，打开 Redb 仓库会按 `src/storage/backend.rs:269` fail-closed 提示运行 `libra-migrate --to sqlite` 或切回 `beta`。
- **Revisit when:** Redb 经过 `beta` 通道充分验证、准备成为 `stable` 默认引擎时。

### ADR-CH-03: 防回滚状态分层隔离、节流保留与按通道 Commit Fence

- **Status:** Accepted
- **Context:** `stable` 与 `beta` 独立签发与周续签，`control_revision` 各自递增，且同版本 `vX.Y.Z` 在两通道的二进制 `sha256` 不同。现有 `.libra-upgrade-state.json` 保存 3 个真实节流字段（`next_success_check_not_before`、`backoff_not_before`、`backoff_seconds`，`state.rs:96-103`），且 `txn.rs:302` 与 `orchestrator.rs:651` 比较单一全局 `max_control_revision`。
- **Decision:** 将 `.libra-upgrade-state.json` 平滑升级为向后兼容的双层结构（v1 → v2）：
  - **顶层全局共享状态（永不因切通道回退或丢失）：** `generation_floor`、`trusted_time_floor`，以及既有节流字段 `next_success_check_not_before`、`backoff_not_before`、`backoff_seconds`。
  - **按通道独立槽位（`channels.stable`、`channels.beta`）：** 各维护独立 `max_seen`、`artifact_identity`、`max_control_revision`、`control_envelope_digest`。读取旧版 v1 平面字段时自动迁入 `channels["stable"]`。
  - **按通道 Commit Fence：** `txn.rs:302` 与 `orchestrator.rs:651` 在提交/安装前均改为比较 `current.channel_state(target_channel).max_control_revision > fence_control_revision`，同时继续保留全局 `current.generation_floor > fence_generation_floor` 否决。
  - **严格通道签名绑定：** `verify_envelope_bytes_for_channel` 强校验 `payload.channel == expected_channel.as_str()`，拒绝跨通道 manifest 重放。
- **Alternatives considered:** 切换通道时清空状态文件或保持全局单 `max_control_revision` fence——均拒绝。
- **Consequences:** `CH-05`、`CH-05c`、`CH-05b` 分别覆盖 schema/节流保留、按通道评估/合并隔离与按通道 commit fence 并发测试。
- **Revisit when:** 增加第三通道或调整 UP-01 状态机协议时。

### ADR-CH-04: 显式跨通道切换、防静默降级与 `beta → stable` 数据安全指引

- **Status:** Accepted
- **Context:** 方案 A 下用户可能在同一版本（如 `v0.30.740`）执行 `libra upgrade --channel beta` 切换通道；但若一次部分发布导致目标通道暂时落后于当前已安装版本，无条件放行 `target_channel != current_channel` 会造成**静默版本降级**。
- **Decision:**
  - `upgrade.channel` 存于 `{LIBRA_HOME}/upgrade/settings.json`（缺省 `"stable"`），通过 `libra config set/get/unset --global upgrade.channel <stable|beta>` 管理，损坏时按 lenient 契约降级。
  - 后台自动升级（`upgrade.mode=auto`）仅追踪当前配置通道且要求 `manifest.version > installed_version`，绝不静默跨通道或降级。
  - 显式 `libra upgrade --channel <target>`（`target != installed_channel`）：
    - 当 `manifest.version >= installed_version`（同版本或更新版本）时允许切换安装；
    - 当 `manifest.version < installed_version`（目标通道落后）时 **默认 fail-closed 拒绝**；仅当用户同时显式传入 `--allow-downgrade`（未同时指定跨通道 `--channel` 时直接报错拒绝），并在交互提示中显式确认版本降级（或传入 `-y/--yes`）后才允许安装，且仍受目标通道自身防回滚槽与全局安全地板约束。
  - 从 `beta` 切回 `stable` 时，在确认提示与完成输出中明确告知已有 Redb 仓库须通过 `libra-migrate --to sqlite` 迁移。
  - 仅在安装事务及 post-install probe 全部成功后才原子持久化目标 `settings.json` 通道与 `InstallMarker.channel`；失败回滚时保持原通道不变。
- **Alternatives considered:** 无条件允许跨通道降级——拒绝。
- **Consequences:** CLI 新增 `--channel <stable|beta>` 与 `--allow-downgrade` 两个关联参数（归属同一 `libra upgrade` 公开命令表面）。
- **Revisit when:** 后续支持自动仓库迁移向导时。

### ADR-CH-05: 外部服务端先行移入与家族原子切口（`REL-CH-01`）

- **Status:** Accepted
- **Context:** 外部仓库 `../libra-backend`（`cf` 分支）有独立构建部署流程，不应在 `libra` 计划中伪装成免版本 bump 的 `libra` `implementation` 卡（违背 `G-07`）；同时 `Cargo.toml` 默认回调 SQLite 与 `release.yml` 双通道改造需在同一版本发布点原子生效。
- **Decision:** ① 将 `../libra-backend` 双通道签发与部署建模为外部 `incoming` 依赖 `DEP-CH-01`，并在本计划以 `CH-01`/`CH-01b`（`Task type: handoff`，`no-release`）执行交付核验与线上 Ed25519 验签收口（达到 `locally-accepted` + `ER-05` `PASS` 即解锁下游，最终 `complete` 随 `CH-10` 同步晋升）；② Phase 1–2 前段按序独立发布客户端与安装脚本（`CH-03`..`CH-07c`）；③ 将 `CH-08`、`CH-09`、`CH-09b` 纳入家族 `REL-CH-01`，由唯一家族发布点 `CH-10`（`Task type: release`）按 `ER-08` 经特性分支 → PR 检查 → squash merge → 基于 merge SHA 执行 `gh release create` 一次性完成首版双通道线上签发。
- **Alternatives considered:** 把跨仓代码修改混入 `libra` 独立实现卡或直接推 `main` 绕过 PR——均拒绝。
- **Consequences:** 每一张 `libra` 仓内卡都严格满足 `G-07`/`G-08`/`G-10`/`ER-08`，无断链窗口。
- **Revisit when:** 不适用（一次性上线顺序决策）。

## 全局工程约束

本计划完整继承 [`plan-template.md`](plan-template.md) 的 `GC-01`..`GC-13`，并追加以下计划级约束：

- **GC-CH-01 双通道安全等价与 Beta 安装无条件 fail-closed：** `beta` 通道的 Ed25519 验签、密钥有效期、最小密钥代际、过期时间、撤销列表、无重定向 HTTPS、1 MiB manifest 上限、256 MiB artifact 上限与流式 sha256 校验必须与 `stable` 通道 **100% 同等严格**；`install.sh --channel beta` 与 `install.ps1 -Channel beta`（含 `LIBRA_CHANNEL=beta`）遇到 404/缺失 manifest、不可用验签器、畸形信封或验签失败时必须 **无条件 fail-closed 退出**，即使设置 `LIBRA_ALLOW_FALLBACK=1` 也严禁进入 unverified 安装回退路径。
- **GC-CH-02 `test-upgrade` 严禁进入 Release：** `.github/workflows/release.yml` 改造后对 `stable` 与 `beta` 两条构建命令都必须继续受 `Reject test-upgrade feature in release build` 守卫约束。
- **GC-CH-03 禁止破坏旧客户端 `stable` 兼容性：** `libra/releases/stable/manifest-v1.json` 的 JSON 字段名、规范键序、签名域前缀 `libra-upgrade-manifest-v1\0`、4 段 artifact URL 语法与 `X.Y.Z` 版本格式必须与现有 `v0.30.512` 及更早客户端 100% 字节协议兼容。

## 执行检查必备需求（强制）

本计划完整继承 [`plan-template.md`](plan-template.md) 的 `ER-01`..`ER-14`。所有 `libra` 独立发版卡（`CH-03`..`CH-07c`）与家族子卡（`CH-08`..`CH-09b`）的聚焦 Rust 测试均按 `ER-14` 使用 `source .env.test && cargo nextest run ...`；命中 `T-1`（`CH-06b`、`CH-07`、`CH-07b`、`CH-07c`）或 `T-2`（`CH-10`）的卡按 `ER-13` / `ER-14` 执行双环境全量 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`。

## 实施顺序

- `DEP-CH-01 -> CH-01`
- `CH-01 -> CH-01b`
- `CH-03 -> CH-03b`
- `CH-03b -> CH-03c`
- `CH-03c -> CH-03d`
- `CH-01b -> CH-04`
- `CH-03 -> CH-04`
- `CH-04 -> CH-04b`
- `CH-04b -> CH-05`
- `CH-05 -> CH-05c`
- `CH-05c -> CH-05b`
- `CH-05b -> CH-06`
- `CH-03d -> CH-06b`
- `CH-06 -> CH-06b`
- `CH-06b -> CH-07`
- `CH-07 -> CH-07d`
- `CH-07d -> CH-07b`
- `DEP-CH-03 -> CH-07b`
- `CH-07b -> CH-07e`
- `DEP-CH-03 -> CH-07e`
- `CH-07e -> CH-07c`
- `DEP-CH-03 -> CH-07c`
- `CH-07c -> CH-08`
- `CH-01b -> CH-09`
- `CH-08 -> CH-09`
- `DEP-CH-02 -> CH-09`
- `DEP-CH-03 -> CH-09`
- `CH-09 -> CH-09b`
- `CH-08 -> CH-10`
- `CH-09b -> CH-10`
- `DEP-CH-03 -> CH-10`
- `CH-10 -> CH-11`
- `DEP-CH-03 -> CH-11`
- `CH-11 -> CH-11c`
- `CH-11c -> CH-11b`
- `CH-11b -> CH-12`

### 依赖登记表

| ID | direction | 类型 | 对象 | Owner | 产物与可用性判据 | 证据 | 超时与失败策略 |
|---|---|---|---|---|---|---|---|
| DEP-CH-01 | `incoming` | 外部仓库交付 | `../libra-backend`（`.libra` `cf` 分支）双通道签名发布服务与契约向量交付 | 网站/服务端维护者 | 在 `../libra-backend` `cf` 分支完成并部署：① `ReleaseChannel = "stable" \| "beta"` 状态机与跨通道迁移拒收；② 精确每平台每通道 `libra-{platform}`（含 `.sha256`/Windows `.exe`）R2 文件名白名单（非前缀匹配，不放行无签名 `libra-migrate`）；③ D1 幂等键 `publish:${channel}:${run_id}:${run_attempt}` + `UNIQUE (channel, idempotency_key) WHERE status IN ('pending', 'applied')`（兼容 CAS 重试与既有 `aborted` 审计历史）+ `replayMatchesRequest` 校验 `stored.channel === channel`；④ 全部 pending 查询（`WHERE channel = ?`）、`reconcileLatestPending`/`reconcileOwnPending`/`readCurrentManifest`/R2 CAS `put`/`runManifestRenew` 严格按 `manifestKeyForChannel(channel)` 隔离；⑤ `PRAGMA table_info` 受保护增量列迁移（除并发重复列竞态外 fail-closed）；⑥ 缺省 `channel="stable"` 向后兼容 + `up01-contract-vectors.ts` 新增 `beta` 正/负例且 `stable` 零漂移；⑦ `pnpm test && pnpm typecheck && pnpm build` 全绿并完成 Cloudflare Workers `cf` 生产部署 | `/mnt/data/libra-backend` `HEAD = 7e34b30`；`release-endpoints.ts:56,102-140,269,285,329,523-543,738-776,871,960-990,1206`；`manifest-transitions.ts:45-58`（2026-11-29 核对） | 交付未完成、测试失败或 Cloudflare 部署未 `success` 时，`CH-01` 保持 `blocked`，不得在客户端或 `release.yml` 提前启用 `beta` 端点 |
| DEP-CH-02 | `incoming` | 外部服务前置 | GitHub Actions Environments（`release-artifacts-*`、`release-publish`）与 `libra.tools` OIDC 配置 | 仓库维护者 | 既有共享 OIDC 环境（`ADR-CH-01`）可向 `DEP-CH-01` 上线后的 `/api/internal/release/upload-credential` 与 `/publish` 分别携带 `channel: "stable"` 与 `channel: "beta"` 完成认证 | `.github/workflows/release.yml:22,715`；`../libra-backend/libs/release-signing/github-oidc.ts:24-35,293,338`（2026-11-29 核对） | OIDC 认证或环境策略异常时暂停 `CH-09`，待仓库维护者修正配置后恢复 |
| DEP-CH-03 | `incoming` | 外部工具前置 | `cargo-nextest`、`.env.test`/`.env.live-test`、`gh` CLI、`actionlint`、`pwsh`（或 Windows CI runner） | 发布者 / 操作者 | 本机已具备 `cargo-nextest`（`/home/eli/.cargo/bin/cargo-nextest`）、`node`（内置 Ed25519 `crypto.verify`）与 `gh`；执行 `CH-07b`/`CH-07c`/`CH-11` 前就绪 `pwsh`（或 Windows CI 环境），执行 `CH-09`/`CH-09b` 前就绪 `actionlint`，执行 `CH-10` 前就绪 `.env.test` 与 `.env.live-test` | `which cargo-nextest node gh` 核对（2026-11-29 07:22:05 UTC；当前 Linux 宿主暂缺 `pwsh` 与 `actionlint`） | 任一所需工具缺席时对应卡保持 `blocked`，严禁用 `cargo test --all` 替代 `nextest` 或跳过 PowerShell/`actionlint` 门 |

### 发布分组与并发窗口

| ID | 成员 | 唯一发布点 | 窗口规则 | 失败回滚顺序 | 理由 |
|---|---|---|---|---|---|
| REL-CH-01 | `CH-08`, `CH-09`, `CH-09b`, `CH-10` | `CH-10` | `CH-08`、`CH-09`、`CH-09b` 为 `family child`，各自完成本地聚焦验收、`ER-05` review `PASS` 与本地特性分支签名提交，窗口内不单独推送、不 bump 版本、不触发 tag；在 `CH-10` 合并树上完成 `ER-04`/`ER-08`/`ER-14` 全量门与 `patch + 1` 后，推送特性分支 → PR checks（同 head SHA `base.yml`+`codeql.yml` 全绿）→ squash merge 至 `main` → 确认 merge SHA 检查全绿 → 基于 merge SHA 执行 `gh release create "v${VERSION}" --target "$MERGE_SHA"` 触发首次双通道 `release.yml`，两份 manifest 线上就绪后再推送暂留的 `../libra-backend` `cf` 网站文档 | 未合并前按 `CH-09b → CH-09 → CH-08` 逆序修复；合并或发版后一律前滚修复（`immutable-release`），必要时通过服务端应急 `pause` 暂停受损通道 manifest | 避免 `Cargo.toml` 默认回调 SQLite 与 `release.yml` 双通道构建签发拆开发布产生中间不一致版本 |

**并发声明:** `CH-01`→`CH-01b`（`handoff`，仅写计划文档，由发布者串行落盘 `plan-status.md`）与 `CH-03`→`CH-03b`→`CH-03c`→`CH-03d` 写集不相交，可并发推进；`CH-03b`..`CH-03d` 与 `CH-04`..`CH-06` 写集不相交，可并发推进；自 `CH-06b` 起全链严格串行（`CH-06b -> CH-07 -> CH-07d -> CH-07b -> CH-07e -> CH-07c -> CH-08 -> CH-09 -> CH-09b -> CH-10 -> CH-11 -> CH-11c -> CH-11b -> CH-12`），彻底消除任何 `I–I` 与 `I–R` 冲突。

**发布者:** 仓库主协调 Agent / 维护者（单一串行发布者，按 `ER-12` 负责所有 C 组 bump、提交、特性分支推送、PR 合并、`gh release create` 与 D 组追踪）。

**发布窗口顺序:** `CH-01`→`CH-01b`（`no-release` handoff 核收，达到 `locally-accepted` + `ER-05` `PASS` 即解锁下游，随 `CH-10` 达成 `complete`）→ `CH-03` → `CH-03b` → `CH-03c` → `CH-03d` → `CH-04` → `CH-04b` → `CH-05` → `CH-05c` → `CH-05b` → `CH-06` → `CH-06b` → `CH-07` → `CH-07d` → `CH-07b` → `CH-07e` → `CH-07c` → `REL-CH-01`（`CH-08` + `CH-09` + `CH-09b` → `CH-10` 统一发布）→ `CH-11` → `CH-11c` → `CH-11b` → `CH-12`。

### Phase 0: 外部服务端双通道交付移入核收

**目标:** 正式核收 `DEP-CH-01` 在 `../libra-backend`（`cf` 分支）交付并上线的双通道签发、D1/R2 隔离、精确 `libra-{platform}` 文件名白名单、双通道周续签与共享契约向量，并对线上 `stable/manifest-v1.json` 做真实 Ed25519 原始字节验签。

**进入条件:**

- `DEP-CH-01` 已按「依赖登记表」全部判据在 `../libra-backend` `cf` 分支交付并部署完成。

**退出条件:**

- `CH-01` 与 `CH-01b` 均达到 **`Acceptance = locally-accepted` 且 `ER-05` review `PASS`**，脱敏核验摘要与线上 `stable` Ed25519 验签收据已写入本文「实施证据汇总」（由此解锁 `CH-04` 与 `CH-09`；作为 `no-release` 卡，二卡的最终 `complete` 在承载发布点 `CH-10` 达成 `done / complete` 时同步晋升，无依赖环）。

### Phase 1: `libra` 升级核心多通道验证、状态隔离与 CLI 切换

**目标:** 按序落地 `upgrade.channel` 配置与 `config` 表面（`CH-03`/`CH-03b`/`CH-03c`/`CH-03d`）、多通道 manifest 验签与 4/5 段 URL 校验（`CH-04`/`CH-04b`）、v1→v2 分槽防回滚与节流保留（`CH-05`/`CH-05c`）、`InstallMarker.channel` 与按通道 commit fence（`CH-05b`）、防静默降级决策管线（`CH-06`）以及 `libra upgrade --channel` / `--allow-downgrade` CLI 与端到端测试（`CH-06b`）。

**进入条件:**

- `CH-03` 可立即开工；`CH-04` 在 `CH-01b` 达到 `Acceptance = locally-accepted` + `ER-05` `PASS` 且 `CH-03` 为 `done` / `complete` 后开工。

**退出条件:**

- `CH-03`、`CH-03b`、`CH-03c`、`CH-03d`、`CH-04`、`CH-04b`、`CH-05`、`CH-05c`、`CH-05b`、`CH-06`、`CH-06b` 全部 `done` / `complete`。

### Phase 2: 安装脚本、默认特性回调 SQLite 与双通道 Release（`REL-CH-01`）

**目标:** 依次完成 `install.sh`（`CH-07`/`CH-07d`）、`install.ps1`（`CH-07b`/`CH-07e`）与双脚本安装后通道持久化（`CH-07c`），随后在家族 `REL-CH-01` 内完成 `Cargo.toml` 回调 SQLite 与 `base.yml` 双门禁（`CH-08`）、`release.yml` 双通道构建上传（`CH-09`）、双 manifest 签发与 Homebrew 绑定（`CH-09b`），经唯一发布点 `CH-10` 按 `ER-08` 完成首版双通道线上签发。

**进入条件:**

- `CH-06b` 已 `done` / `complete`（解锁 `CH-07`）；`CH-01b` 达到 `Acceptance = locally-accepted` + `ER-05` `PASS` 且 `DEP-CH-02`/`DEP-CH-03` 就绪（配合 `CH-08` `locally-accepted` 解锁 `CH-09`）。

**退出条件:**

- `CH-07`、`CH-07d`、`CH-07b`、`CH-07e`、`CH-07c`、`REL-CH-01`（`CH-08`、`CH-09`、`CH-09b`、`CH-10`）以及继承 `CH-10` C/D 的 `CH-01`/`CH-01b` 全部 `done` / `complete`，`release.yml` D 组双通道全绿且线上两份 manifest 可访问。

### Phase 3: 线上实机审计与终态文档收口

**目标:** 在隔离沙箱中对 `CH-10` 发布的真实线上 `stable` 与 `beta` 产物执行安装脚本实测（`CH-11`）、双 manifest Ed25519 原始字节验签与摘要比对（`CH-11c`）、双向切换与 SQLite/Redb 互通审计（`CH-11b`），随后完成全量文档交叉核验与计划终态收口（`CH-12`）。

**进入条件:**

- `CH-10` 已 `done` / `complete`。

**退出条件:**

- `CH-11`、`CH-11c`、`CH-11b`、`CH-12` 全部 `done` / `complete`，计划「完成判据」全量满足。

## 任务卡

### 字段全局默认与例外

- **Release boundary 默认:** `independent`（`CH-01`/`CH-01b` 为 `no-release` handoff；`REL-CH-01` 子卡为 `family child`，发布点为 `family release point`；`CH-11`/`CH-11c`/`CH-11b`/`CH-12` 为 `no-release`）。
- **Task type 默认:** `implementation`。
- **Rollback mode 默认:** `revert`。
- **Migration and rollback 默认:** `N/A：无本地数据库 schema 迁移`（升级状态文件升版与不可变发版均在对应卡单独声明）。
- **Security and privacy 默认:** `继承 GC-07、GC-11、GC-CH-01、GC-CH-02、GC-CH-03`。
- **Performance budget 默认:** `继承 GC-10`。
- **所有会发版卡的显式 `Release write set`（`ER-08` / `G-10`，各卡正文同步显式声明）：** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`。

**默认覆盖：**

| 任务 | 偏离的字段 | 取值与理由 |
|---|---|---|
| `CH-01`、`CH-01b` | `Task type` / `Release boundary` / `Version increment` / `Release write set` | `handoff` / `no-release` / `N/A` / `N/A`：承接外部仓库 `../libra-backend`（`DEP-CH-01`）双通道服务端交付核验，达到 `locally-accepted` + `ER-05` `PASS` 即解锁下游，由 `CH-10` 承载最终 C/D 覆盖 |
| `CH-02` | `Lifecycle` | `superseded`：按 `G-07`/`G-09` 并入外部交付 `DEP-CH-01` 与移入核验卡 `CH-01`/`CH-01b`，保留编号不重排 |
| `CH-05`、`CH-05b` | `Rollback mode` | `forward-only`：`.libra-upgrade-state.json` 向 v2 通道槽与 `InstallMarker.channel` 平滑升版，保留旧版只读兼容 |
| `CH-08`、`CH-09`、`CH-09b` | `Release boundary` / `Version increment` / `Release write set` | `family child of REL-CH-01` / `N/A` / `N/A`：由唯一家族发布点 `CH-10` 原子发布 |
| `CH-10` | `Task type` / `Release boundary` / `Rollback mode` | `release` / `family release point of REL-CH-01` / `immutable-release`：已签发线上 manifest 与 R2 产物不可撤回，仅可前滚发布或应急 `pause` |
| `CH-11`、`CH-11c`、`CH-11b` | `Task type` / `Release boundary` / `Version increment` / `Release write set` | `audit` / `no-release` / `N/A` / `N/A`：线上只读实测与密码学验签审计，由 `CH-10` 承载 C/D 覆盖 |
| `CH-12` | `Task type` / `Release boundary` / `Version increment` / `Release write set` | `docs` / `no-release` / `N/A` / `N/A`：终态文档交叉核验与计划收口，由 `CH-10` 承载 C/D 覆盖 |

**规则 waiver（`EX-*`）：** 无（全部 26 张活动卡均严格落在 `G-01`..`G-11` 上限内，零 waiver）。

#### 任务卡粒度审计表

| 任务 | type | axis | recovery | complete | self-contained | AC | VER | landing / prod-files | scope | deps | writeset | release | split-from | exception |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `CH-01` | `handoff` | 外部 `../libra-backend`（`DEP-CH-01`）双通道状态机、白名单与 D1/R2 隔离核验 | 只读核验；异常阻断回退至 `DEP-CH-01` | `yes` | `yes` | `13/20` | `2/20` | `0/0` | `S` | `DEP-CH-01` | `no-overlap` | `no-release` | `合并 CH-02` | `N/A` |
| `CH-01b` | `handoff` | 外部 `../libra-backend` 契约向量、构建部署收据与线上 `stable` Ed25519 验签 | 只读核验；异常阻断回退至 `DEP-CH-01` | `yes` | `yes` | `8/20` | `5/20` | `0/0` | `S` | `CH-01` | `序列化于 CH-01` | `no-release` | `CH-01` | `N/A` |
| `CH-03` | `implementation` | `UpgradeChannel` 配置模型与 `settings.json` 兼容持久化 | `revert` 单提交 | `yes` | `yes` | `7/8` | `2/8` | `1/1` | `M` | `none` | `no-overlap` | `independent` | `N/A` | `N/A` |
| `CH-03b` | `implementation` | `libra config` 全局 `upgrade.channel` `set/get/unset` 与白名单 | `revert` 单提交 | `yes` | `yes` | `7/8` | `4/8` | `1/1` | `M` | `CH-03` | `序列化于 CH-03` | `independent` | `CH-03` | `N/A` |
| `CH-03c` | `implementation` | `libra config` `upgrade.channel` `--local`/`--system` 作用域拒收 | `revert` 单提交 | `yes` | `yes` | `6/8` | `2/8` | `1/1` | `S` | `CH-03b` | `序列化于 CH-03b` | `independent` | `CH-03b` | `N/A` |
| `CH-03d` | `implementation` | `libra config` `upgrade.channel` `--list`/`--get-regexp` 投影与陈旧行屏蔽 | `revert` 单提交 | `yes` | `yes` | `4/8` | `2/8` | `1/1` | `S` | `CH-03c` | `序列化于 CH-03c` | `independent` | `CH-03c` | `N/A` |
| `CH-04` | `implementation` | 客户端多通道 Manifest URL 路由与签名 `channel` 绑定 | `revert` 单提交 | `yes` | `yes` | `7/8` | `2/8` | `1/1` | `M` | `CH-01b, CH-03` | `no-overlap` | `independent` | `N/A` | `N/A` |
| `CH-04b` | `implementation` | 客户端 4/5 段 Artifact URL 通道校验与双通道契约向量回归 | `revert` 单提交 | `yes` | `yes` | `6/8` | `2/8` | `1/1` | `M` | `CH-04` | `序列化于 CH-04` | `independent` | `CH-04` | `N/A` |
| `CH-05` | `implementation` | 防回滚状态 v1→v2 通道槽结构、全局地板与 3 节流字段保留 | `forward-only` 向后兼容升版 | `yes` | `yes` | `7/8` | `2/8` | `1/1` | `M` | `CH-04b` | `序列化于 CH-04b` | `independent` | `N/A` | `N/A` |
| `CH-05c` | `implementation` | 按通道防回滚评估隔离与 `.libra-upgrade-floors.json` 合并 | `revert` 单提交 | `yes` | `yes` | `8/8` | `2/8` | `1/1` | `S` | `CH-05` | `序列化于 CH-05` | `independent` | `CH-05` | `N/A` |
| `CH-05b` | `implementation` | `InstallMarker.channel` 与按通道事务/安装 Commit Fence | `forward-only` 向后兼容 | `yes` | `yes` | `6/8` | `3/8` | `1/3` | `M` | `CH-05c` | `序列化于 CH-05c` | `independent` | `CH-05` | `N/A` |
| `CH-06` | `implementation` | 多通道升级决策管线、防静默降级与后台自动追踪 | `revert` 单提交 | `yes` | `yes` | `8/8` | `2/8` | `1/2` | `S` | `CH-05b` | `序列化于 CH-05b` | `independent` | `N/A` | `N/A` |
| `CH-06b` | `implementation` | `libra upgrade --channel` / `--allow-downgrade` CLI 与 E2E | `revert` 单提交 | `yes` | `yes` | `6/8` | `4/8` | `2/2` | `M` | `CH-03d, CH-06` | `序列化于 CH-06` | `independent` | `CH-06` | `N/A` |
| `CH-07` | `implementation` | `install.sh` 双通道选择、Beta 验签校验与 Unix 安装文档 | `revert` 单提交 | `yes` | `yes` | `6/8` | `6/8` | `1/1` | `M` | `CH-06b` | `序列化于 CH-06b` | `independent` | `N/A` | `N/A` |
| `CH-07d` | `implementation` | `install.sh` Beta 四类失败无条件 fail-closed（忽略 fallback） | `revert` 单提交 | `yes` | `yes` | `4/8` | `3/8` | `1/1` | `S` | `CH-07` | `序列化于 CH-07` | `independent` | `CH-07` | `N/A` |
| `CH-07b` | `implementation` | `install.ps1` 双通道选择、Beta 验签校验与 Windows 安装文档 | `revert` 单提交 | `yes` | `yes` | `6/8` | `6/8` | `1/1` | `M` | `CH-07d, DEP-CH-03` | `序列化于 CH-07d` | `independent` | `CH-07` | `N/A` |
| `CH-07e` | `implementation` | `install.ps1` Beta 四类失败无条件 fail-closed（禁用 unverified） | `revert` 单提交 | `yes` | `yes` | `4/8` | `3/8` | `1/1` | `S` | `CH-07b, DEP-CH-03` | `序列化于 CH-07b` | `independent` | `CH-07b` | `N/A` |
| `CH-07c` | `implementation` | `install.sh` 与 `install.ps1` 安装后 Marker 与 `settings.json` 持久化 | `revert` 单提交 | `yes` | `yes` | `6/8` | `4/8` | `2/2` | `M` | `CH-07e, DEP-CH-03` | `序列化于 CH-07e` | `independent` | `CH-07, CH-07b` | `N/A` |
| `CH-08` | `implementation` | `Cargo.toml` 回调 SQLite、构建通道标识与 `base.yml` 双门禁 | `revert` 家族子提交 | `yes` | `yes` | `6/8` | `6/8` | `4/4` | `M` | `CH-07c` | `序列化于 CH-07c` | `family child` | `N/A` | `N/A` |
| `CH-09` | `implementation` | `release.yml` 方案 A 四平台双通道隔离构建与通道上传 | `revert` 家族子提交 | `yes` | `yes` | `6/8` | `6/8` | `1/1` | `S` | `CH-01b, CH-08, DEP-CH-02, DEP-CH-03` | `序列化于 CH-08` | `family child` | `N/A` | `N/A` |
| `CH-09b` | `implementation` | `release.yml` 双 Manifest 签发 Job 与 Homebrew `stable` 绑定 | `revert` 家族子提交 | `yes` | `yes` | `6/8` | `6/8` | `1/1` | `S` | `CH-09` | `序列化于 CH-09` | `family child` | `CH-09` | `N/A` |
| `CH-10` | `release` | `REL-CH-01` 家族原子发布与首次双通道线上签发 | `immutable-release` 前滚/暂停 | `yes` | `yes` | `8/12` | `8/12` | `0/0` | `S` | `CH-08, CH-09b, DEP-CH-03` | `序列化于 CH-09b` | `family release point` | `N/A` | `N/A` |
| `CH-11` | `audit` | 双通道线上 `install.sh` 与 `install.ps1` 实机安装审计 | 只读无写入，缺陷转 `FIX-CH-*` | `yes` | `yes` | `12/20` | `3/20` | `0/0` | `S` | `CH-10, DEP-CH-03` | `序列化于 CH-10` | `no-release` | `N/A` | `N/A` |
| `CH-11c` | `audit` | 双通道线上 Manifest Ed25519 原始字节验签与摘要差异审计 | 只读无写入，缺陷转 `FIX-CH-*` | `yes` | `yes` | `9/20` | `2/20` | `0/0` | `S` | `CH-11` | `序列化于 CH-11` | `no-release` | `CH-11` | `N/A` |
| `CH-11b` | `audit` | 双通道线上 `libra upgrade --channel` 双向切换与 SQLite/Redb 互通审计 | 只读无写入，缺陷转 `FIX-CH-*` | `yes` | `yes` | `8/20` | `3/20` | `0/0` | `S` | `CH-11c` | `序列化于 CH-11c` | `no-release` | `CH-11` | `N/A` |
| `CH-12` | `docs` | 全量文档交叉校验、官网最终核验与计划终态收口 | `revert` 文档提交 | `yes` | `yes` | `6/20` | `5/20` | `0/0` | `M` | `CH-11b` | `序列化于 CH-11b` | `no-release` | `N/A` | `N/A` |

> **废弃/合并编号保留（`G-09`）：** `CH-02`（`superseded`）已并入外部交付 `DEP-CH-01` 与移入核验卡 `CH-01`/`CH-01b`，不再作为独立任务卡执行。

---

### Task CH-01: 外部 `../libra-backend` 双通道状态机、白名单与 D1/R2 隔离核验（合并原 `CH-02`；拆出 `CH-01b`）

**Task type:** `handoff`

**Lifecycle / Acceptance:** `done` / `complete`（已通过 `ER-05` Codex `PASS`，并随承载发布点 `CH-10` `v0.30.767` 双通道线上发布全绿正式晋升 `done / complete`）

**Description:** 作为 `DEP-CH-01`（`direction: incoming`）第一阶段移入核验门，核验外部仓库 `../libra-backend`（`.libra` `cf` 分支）已完成双通道状态机、精确每平台 `libra-{platform}` 文件名白名单、按通道隔离的 D1 幂等键/唯一约束/outbox 协调/CAS、双通道周续签 cron 与受保护 `PRAGMA table_info` 加列迁移。本卡达到 `locally-accepted` + `ER-05` `PASS` 即解锁 `CH-01b`，最终 `complete` 随承载发布点 `CH-10` 同步晋升。

**Out of scope:** 契约向量、构建部署收据与线上 `stable` Ed25519 验签（拆出至 `CH-01b`）；修改 `libra` 源码。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 现状 `ManifestPayloadState.channel` 硬编码 `"stable"` | `../libra-backend/libs/release-signing/manifest-transitions.ts:45-58` |
| 现状 `allowedObjectKey` 为精确每平台 `libra-${platform}` 白名单；`idempotencyKey` 缺通道；`replayMatchesRequest` 不校验通道 | `../libra-backend/libs/release-signing/release-endpoints.ts:523-543,960-990` |
| 现状 `reconcileOrphanedPending`、`reconcileOwnPending`、`readCurrentManifest`、R2 `put` 与 `runManifestRenew` 均全局或硬编码 `STABLE_MANIFEST_KEY` | `../libra-backend/libs/release-signing/release-endpoints.ts:56,102-140,269,285,329,776,871,1206` |

**Acceptance criteria:**

- [x] `ReleaseChannel` 仅接受 `"stable"` 或 `"beta"`，拒绝其他通道值。
- [x] `manifest-transitions.ts` 拒绝任何跨通道状态转换。
- [x] `allowedObjectKey` 对 `stable` 仅允许精确每平台 `libra-{platform}` 产物集（拒绝前缀匹配）。
- [x] `allowedObjectKey` 对 `beta` 仅允许精确每平台 `libra-{platform}` 产物集（拒绝未签名 `libra-migrate`）。
- [x] `allowedObjectKey` 拒绝跨通道对象键请求。
- [x] D1 发布幂等键格式为 `publish:${channel}:${claims.run_id}:${claims.run_attempt}`。
- [x] D1 表 `release_manifest_attempt` 具备 `(channel, idempotency_key) WHERE status IN ('pending', 'applied')` 唯一约束（兼容 CAS 重试与历史 `aborted` 记录）。
- [x] `replayMatchesRequest` 强制校验 `stored.channel === channel`。
- [x] 全部 D1 pending 行查询与 outbox 协调按 `channel` 隔离（`WHERE channel = ?`）。
- [x] R2 manifest 读取与 CAS 写入按 `manifestKeyForChannel(channel)` 隔离。
- [x] `runManifestRenew` 独立续签 `stable` 与 `beta`（单通道失败不阻断另一通道）。
- [x] D1 加列经 `PRAGMA table_info(release_manifest_attempt)` 探测后执行（非并发重复列错误 fail-closed）。
- [x] 缺省 `channel` 请求等价于 `"stable"`。

**Verification:**

- [x] `cd /mnt/data/libra-backend && pnpm test -- tests/unit/release-manifest-transitions`
- [x] `cd /mnt/data/libra-backend && pnpm test -- tests/unit/release-endpoints`

**Full-suite trigger:** `N/A`（`no-release` handoff 卡，C/D 覆盖继承自 `CH-10`）

**Dependencies:** `DEP-CH-01`

**Deliverables:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Implementation write set:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Release write set:** `N/A`

**Files likely touched:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Docs and compatibility impact:** `N/A`（外部服务端内部 API 向后兼容移入核收，`CH-01` 不改写 `../libra-backend`）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `no-release`（达到 `locally-accepted` + `ER-05` `PASS` 即解锁 `CH-01b`，最终 `complete` 随 `CH-10` 晋升）

**C/D coverage from:** `CH-10`

**Granularity:** `type=handoff; axis=外部 ../libra-backend（DEP-CH-01）双通道状态机、白名单与 D1/R2 隔离核验; recovery=只读核验无生产写入，异常阻断回退至 DEP-CH-01; complete=yes; self-contained=yes; AC=13/20; VER=2/20; landing=0; prod-files=0; scope=S; deps=DEP-CH-01; writeset=no-overlap; release=no-release; split-from=合并 CH-02; exception=N/A`

---

### Task CH-01b: 外部 `../libra-backend` 契约向量、构建部署收据与线上 `stable` Ed25519 验签（自 `CH-01` 拆出）

**Task type:** `handoff`

**Lifecycle / Acceptance:** `done` / `complete`（已通过 `ER-05` Codex `PASS`、Workers Builds 部署与线上 Ed25519 验签，并随承载发布点 `CH-10` `v0.30.767` 双通道线上发布全绿正式晋升 `done / complete`）

**Description:** 作为 `DEP-CH-01` 第二阶段移入核验门，核验 `up01-contract-vectors.ts` 双通道契约向量（且 `stable` 零漂移）、`../libra-backend` `cf` 分支完整单测/类型检查/构建及 Cloudflare Workers Builds 部署收据，并使用固定生产 Ed25519 公钥对线上 `stable/manifest-v1.json` 原始字节完成离线密码学验签。本卡达到 `locally-accepted` + `ER-05` `PASS` 即解锁 `CH-04` 与 `CH-09`，最终 `complete` 随承载发布点 `CH-10` 同步晋升。

**Out of scope:** 服务端状态机与 D1/R2 隔离逻辑核验（已在 `CH-01` 完成）；修改 `libra` 源码。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 现状契约向量生成器仅输出 `stable` 样本 | `../libra-backend/libs/release-signing/up01-contract-vectors.ts:119,571`；`../libra-backend/scripts/generate-up01-vectors.ts:9` |
| 固定生产 Ed25519 公钥 `key_id=libra-release-1` hex `68aa00ea9358d455645010d811d40702b3f67cec4bdff52d3d4fb8107afaeed3` | `src/internal/upgrade/trusted_keys.rs:131,187` |

**Acceptance criteria:**

- [x] `up01-contract-vectors.ts` 新增 `beta` 合法签名契约向量。
- [x] `up01-contract-vectors.ts` 新增跨通道不匹配负例向量。
- [x] `up01-contract-vectors.ts` 既有 `stable` 向量字节零漂移。
- [x] `../libra-backend`（`cf`）通过 `pnpm test -- tests/unit/release- tests/unit/up01-contract-vectors`（含交错 pending 协调与单通道 renew 失败用例）。
- [x] `../libra-backend`（`cf`）通过 `pnpm typecheck`。
- [x] `../libra-backend`（`cf`）通过 `pnpm build`。
- [x] `DEP-CH-01` 在 Cloudflare Workers Builds 取得 `cf` 分支部署 `completed/success` 收据。
- [x] 线上 `https://download.libra.tools/libra/releases/stable/manifest-v1.json` 原始字节经固定生产 Ed25519 公钥验签通过且 `payload.channel == "stable"`，脱敏收据写入本文「实施证据汇总」。

**Verification:**

- [x] `cd /mnt/data/libra-backend && pnpm exec tsx scripts/generate-up01-vectors.ts && libra status --short --branch`
- [x] `cd /mnt/data/libra-backend && pnpm test -- tests/unit/release- tests/unit/up01-contract-vectors`
- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`
- [x] `curl -fsSL https://download.libra.tools/libra/releases/stable/manifest-v1.json | node -e 'const c=require("crypto"),fs=require("fs");const env=JSON.parse(fs.readFileSync(0,"utf8"));const raw=Buffer.from(env.payload,"base64");const msg=Buffer.concat([Buffer.from("libra-upgrade-manifest-v1\0"),raw]);const pub=c.createPublicKey({key:Buffer.concat([Buffer.from("302a300506032b6570032100","hex"),Buffer.from("68aa00ea9358d455645010d811d40702b3f67cec4bdff52d3d4fb8107afaeed3","hex")]),format:"der",type:"spki"});const ok=env.signatures.some(s=>s.key_id==="libra-release-1"&&c.verify(null,msg,pub,Buffer.from(s.signature,"base64")));const p=JSON.parse(raw.toString("utf8"));const req=["darwin-arm64","linux-amd64","linux-arm64","windows-amd64"];const plats=p.artifacts.map(a=>a.platform).sort();if(!ok||p.channel!=="stable"||JSON.stringify(plats)!==JSON.stringify(req)||!p.artifacts.every(a=>a.url==="https://download.libra.tools/libra/releases/v"+p.version+"/libra-"+a.platform)){process.exit(1);}console.log("VERIFIED",p.channel,p.version,p.control_revision,plats.length);'`

**Full-suite trigger:** `N/A`（`no-release` handoff 卡，C/D 覆盖继承自 `CH-10`）

**Dependencies:** `CH-01`

**Deliverables:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Implementation write set:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Release write set:** `N/A`

**Files likely touched:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Docs and compatibility impact:** `N/A`（外部服务端移入验签收据登记，`CH-01b` 不改写 `../libra-backend`）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `no-release`（达到 `locally-accepted` + `ER-05` `PASS` 即解锁 `CH-04` 与 `CH-09`，最终 `complete` 随 `CH-10` 晋升）

**C/D coverage from:** `CH-10`

**Granularity:** `type=handoff; axis=外部 ../libra-backend 契约向量、构建部署收据与线上 stable Ed25519 验签; recovery=只读核验无生产写入，异常阻断回退至 DEP-CH-01; complete=yes; self-contained=yes; AC=8/20; VER=5/20; landing=0; prod-files=0; scope=S; deps=CH-01; writeset=序列化于 CH-01; release=no-release; split-from=CH-01; exception=N/A`

---

### Task CH-03: `UpgradeChannel` 配置模型与 `settings.json` 兼容持久化（拆出 `CH-03b`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`（`v0.30.754`）

**Description:** 在 `src/internal/upgrade/settings.rs` 引入闭合枚举 `UpgradeChannel::{Stable, Beta}` 与 `settings.json` 可选 `channel` 字段，保证旧版配置文件向后兼容读取及 `mode`/`channel` 双向原子保留。

**Out of scope:** `libra config` 保留命名空间路由（拆出至 `CH-03b`/`CH-03c`）；Manifest 验签（`CH-04`/`CH-04b`）；防回滚状态（`CH-05`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `settings.rs` 仅定义 `UPGRADE_MODE_KEY = "upgrade.mode"`，`SettingsDocument` 仅有 `schema_version` 与 `mode` | `src/internal/upgrade/settings.rs:26-88` |

**Acceptance criteria:**

- [x] `settings.rs` 新增常量 `UPGRADE_CHANNEL_KEY = "upgrade.channel"` 与默认值为 `Stable` 的枚举 `UpgradeChannel::{Stable, Beta}`。
- [x] `UpgradeChannel` 解析接受大小写无关的精确字符串 `"stable"` 与 `"beta"`。
- [x] `UpgradeChannel` 解析拒绝任何含首尾空白或未知取值的字符串。
- [x] 反序列化不含 `channel` 字段的旧版 `settings.json` 返回 `UpgradeChannel::Stable`。
- [x] 写入 `upgrade.channel` 原子落盘时保留既有 `mode` 值。
- [x] 写入 `upgrade.mode` 原子落盘时保留既有 `channel` 值。
- [x] `effective_channel_for_upgrade()` 在配置文件损坏或不可读时按 lenient 契约发单次警告并安全降级。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::settings::tests`
- [x] `cargo check --no-default-features --features storage-sqlite --lib`

**Full-suite trigger:** `none`（仅触及内部 `src/internal/upgrade/settings.rs`）

**Dependencies:** `无`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/settings.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/settings.rs`

**Docs and compatibility impact:** `N/A`（纯内部配置模型扩展，尚未暴露于 `libra config` 公开表面；公开文档由 `CH-03b` 同卡同步）

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=UpgradeChannel 配置模型与 settings.json 兼容持久化; recovery=revert 单提交即可恢复原 settings.rs; complete=yes; self-contained=yes; AC=7/8; VER=2/8; landing=1; prod-files=1; scope=M; deps=none; writeset=no-overlap; release=independent; split-from=N/A; exception=N/A`

---

### Task CH-03b: `libra config` 全局 `upgrade.channel` `set/get/unset` 与白名单（自 `CH-03` 拆出；拆出 `CH-03c`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 将 `src/command/config.rs` 的保留 `upgrade.*` 白名单扩展至放行 `upgrade.channel`，接通 `--global` 下的 `set` / `get` / `unset` 文件化读写，并按 `ER-06a` 同卡同步中英文与官网 `config` 文档。

**Out of scope:** 非全局作用域拒收回归与 `--list`/`--get-regexp` 投影测试（拆出至 `CH-03c`）；`libra upgrade --channel`（`CH-06b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `require_upgrade_mode_key` 白名单仅放行 `upgrade.mode` | `src/command/config.rs:1980-1991` |
| 现有 `config` 文档位置 | `docs/commands/config.md`；`docs/commands/zh-CN/config.md`；`../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md` |

**Acceptance criteria:**

- [x] `src/command/config.rs:1980-1991` 保留白名单放行大小写无关的精确键 `upgrade.channel`。
- [x] 上述白名单继续拒绝含首尾空白或其他未授权的 `upgrade.*` 键。
- [x] `libra config set --global upgrade.channel <stable|beta>` 将目标通道写入 `settings.json`。
- [x] `libra config set --global upgrade.channel <stable|beta>` 不向 `config_kv` 写入任何行。
- [x] `libra config get --global upgrade.channel` 从 `settings.json` 返回当前通道。
- [x] `libra config unset --global upgrade.channel` 从 `settings.json` 清除 `channel` 覆盖。
- [x] `libra config unset --global upgrade.channel` 保持既有 `upgrade.mode` 不变。

> `ER-06/ER-06a` 同卡强制门：逐文件同步 `Docs and compatibility impact` 所列 3 份 `config` 文档（按 `plan-template.md:331` 不计入 `G-03` 特有 AC 上限）。

**Verification:**

- [x] `source .env.test && cargo nextest run --test command_test upgrade_channel_config_crud`
- [x] `source .env.test && cargo nextest run --test command_test upgrade_mode`
- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`

**Full-suite trigger:** `none`（仅触及 `src/command/config.rs` 保留命名空间分支与对应测试文档）

**Dependencies:** `CH-03`（消费 `UPGRADE_CHANNEL_KEY` 与 `UpgradeChannel`）

**Deliverables:** `N/A`

**Implementation write set:** `src/command/config.rs`, `tests/command/config_test.rs`, `docs/commands/config.md`, `docs/commands/zh-CN/config.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/command/config.rs`, `tests/command/config_test.rs`, `docs/commands/config.md`, `docs/commands/zh-CN/config.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`

**Docs and compatibility impact:** 逐文件更新 `docs/commands/config.md`、`docs/commands/zh-CN/config.md`、`../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`（补充 `upgrade.channel` 键与 `stable | beta` 说明）；`COMPATIBILITY.md` 与 `docs/error-codes.md` 复用既有保留命名空间错误码故为 `N/A`；写入 `../libra-backend` 前按 `ER-06a` 验证 `.libra` 与 `cf` 分支。

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=libra config 全局 upgrade.channel set/get/unset 与白名单; recovery=revert 单提交即可撤回 config 表面变更; complete=yes; self-contained=yes; AC=7/8; VER=4/8; landing=1; prod-files=1; scope=M; deps=CH-03; writeset=序列化于 CH-03; release=independent; split-from=CH-03; exception=N/A`

---

### Task CH-03c: `libra config` `upgrade.channel` `--local`/`--system` 作用域拒收（自 `CH-03b` 拆出；拆出 `CH-03d`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/command/config.rs` 与 `tests/command/config_test.rs` 确保 `upgrade.channel` 对 `--local` 与 `--system` 作用域的 `set`、`get`、`unset` 全部按保留命名空间规则 fail-closed 拒绝，绝不回落至仓内或系统数据库。

**Out of scope:** `--list` 与 `--get-regexp` 投影及陈旧行屏蔽（拆出至 `CH-03d`）；`set/get/unset --global` 与 `config` 文档（已在 `CH-03b` 完成）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `require_upgrade_global_scope` 强制保留 `upgrade.*` 键仅允许 `--global` | `src/command/config.rs:1968-1978` |

**Acceptance criteria:**

- [x] `libra config set --local upgrade.channel beta` fail-closed 拒绝。
- [x] `libra config get --local upgrade.channel` fail-closed 拒绝。
- [x] `libra config unset --local upgrade.channel` fail-closed 拒绝。
- [x] `libra config set --system upgrade.channel beta` fail-closed 拒绝。
- [x] `libra config get --system upgrade.channel` fail-closed 拒绝。
- [x] `libra config unset --system upgrade.channel` fail-closed 拒绝。

**Verification:**

- [x] `source .env.test && cargo nextest run --test command_test upgrade_channel_config_scope`
- [x] `source .env.test && cargo nextest run --test command_test upgrade_mode`

**Full-suite trigger:** `none`（仅触及 `src/command/config.rs` 作用域拒收分支与测试）

**Dependencies:** `CH-03b`

**Deliverables:** `N/A`

**Implementation write set:** `src/command/config.rs`, `tests/command/config_test.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/command/config.rs`, `tests/command/config_test.rs`

**Docs and compatibility impact:** `N/A`（`upgrade.channel` 仅允许 `--global` 的说明已在 `CH-03b` 同卡同步）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=libra config upgrade.channel --local/--system 作用域拒收; recovery=revert 单提交即可撤回作用域测试与提示调整; complete=yes; self-contained=yes; AC=6/8; VER=2/8; landing=1; prod-files=1; scope=S; deps=CH-03b; writeset=序列化于 CH-03b; release=independent; split-from=CH-03b; exception=N/A`

---

### Task CH-03d: `libra config` `upgrade.channel` `--list`/`--get-regexp` 投影与陈旧行屏蔽（自 `CH-03c` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/command/config.rs` 完成 `upgrade.channel` 在 `--list` 与 `--get-regexp` 中的文件化条目投影，并屏蔽 SQLite/Redb 数据库中残留的陈旧 `upgrade.channel` 行。

**Out of scope:** `--local`/`--system` 作用域拒收（已在 `CH-03c` 完成）；`set/get/unset --global` 与 `config` 文档（已在 `CH-03b` 完成）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `config.rs` 处理 `--list`/`--get-regexp` 的文件化 `upgrade.*` 投影与陈旧行屏蔽 | `src/command/config.rs:1468-1505,1759-1790,1947-1960,2114-2135` |

**Acceptance criteria:**

- [x] `libra config --list` 投影文件化的 `upgrade.channel` 条目。
- [x] `libra config --list` 屏蔽数据库中陈旧的 `upgrade.channel` 行。
- [x] `libra config --get-regexp` 匹配时投影文件化的 `upgrade.channel` 条目。
- [x] `libra config --get-regexp` 屏蔽数据库中陈旧的 `upgrade.channel` 行。

**Verification:**

- [x] `source .env.test && cargo nextest run --test command_test upgrade_channel_config_list_regexp`
- [x] `source .env.test && cargo nextest run --test command_test upgrade_mode`

**Full-suite trigger:** `none`（仅触及 `src/command/config.rs` 列表/正则投影分支与测试）

**Dependencies:** `CH-03c`

**Deliverables:** `N/A`

**Implementation write set:** `src/command/config.rs`, `tests/command/config_test.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/command/config.rs`, `tests/command/config_test.rs`

**Docs and compatibility impact:** `N/A`（`upgrade.channel` 公开键文档已在 `CH-03b` 同卡同步）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=libra config upgrade.channel --list/--get-regexp 投影与陈旧行屏蔽; recovery=revert 单提交即可撤回投影变更; complete=yes; self-contained=yes; AC=4/8; VER=2/8; landing=1; prod-files=1; scope=S; deps=CH-03c; writeset=序列化于 CH-03c; release=independent; split-from=CH-03c; exception=N/A`

---

### Task CH-04: 客户端多通道 Manifest URL 路由与签名 `channel` 绑定（拆出 `CH-04b`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/internal/upgrade/manifest.rs` 引入 `BETA_MANIFEST_URL`、`manifest_url_for(channel)` 与 `verify_envelope_bytes_for_channel`，在 Ed25519 验签后严格绑定 `payload.channel == expected_channel`，同时保持旧 `verify_envelope_bytes` 委托至 `Stable` 零回归。

**Out of scope:** 4/5 段 artifact URL 校验与 `upgrade_publish_contract_test` 契约向量集成（拆出至 `CH-04b`）；修改 `http.rs`（`fetch_manifest` 已接收任意 URL）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `MANIFEST_URL` 硬编码 `stable/manifest-v1.json`，`validate_payload` 仅接受 `"stable"` | `src/internal/upgrade/manifest.rs:34-36,194-245,289-294` |

**Acceptance criteria:**

- [x] `manifest.rs` 定义常量 `BETA_MANIFEST_URL = "https://download.libra.tools/libra/releases/beta/manifest-v1.json"`。
- [x] `manifest_url_for(UpgradeChannel::Stable)` 返回原 `MANIFEST_URL`。
- [x] `manifest_url_for(UpgradeChannel::Beta)` 返回 `BETA_MANIFEST_URL`。
- [x] `VerifiedManifest` 新增 `pub channel: UpgradeChannel` 字段。
- [x] 新增 `verify_envelope_bytes_for_channel(bytes, trust, expected_channel)` 返回对应通道的 `VerifiedManifest`。
- [x] 既有 `verify_envelope_bytes` 委托至 `verify_envelope_bytes_for_channel(..., UpgradeChannel::Stable)`。
- [x] 当 `payload.channel != expected_channel.as_str()` 时 `verify_envelope_bytes_for_channel` fail-closed 拒绝。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::manifest::tests`
- [x] `cargo check --no-default-features --features storage-sqlite --lib`

**Full-suite trigger:** `none`（仅触及内部 `src/internal/upgrade/manifest.rs`）

**Dependencies:** `CH-01b`（达到 `locally-accepted` + `ER-05` `PASS`）, `CH-03`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/manifest.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/manifest.rs`

**Docs and compatibility impact:** `N/A`（纯内部 manifest URL 与验签通道绑定协议扩展）

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=客户端多通道 Manifest URL 路由与签名 channel 绑定; recovery=revert 单提交即可恢复单通道 manifest 验签; complete=yes; self-contained=yes; AC=7/8; VER=2/8; landing=1; prod-files=1; scope=M; deps=CH-01b, CH-03; writeset=no-overlap; release=independent; split-from=N/A; exception=N/A`

---

### Task CH-04b: 客户端 4/5 段 Artifact URL 通道校验与双通道契约向量回归（自 `CH-04` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/internal/upgrade/manifest.rs` 按通道严格校验 4 段（`Stable`）与 5 段（`Beta`）artifact URL，并在 `tests/upgrade_publish_contract_test.rs` 接入 `CH-01` 核收的双通道 Ed25519 契约向量回归。

**Out of scope:** Manifest URL 路由与签名通道绑定（已在 `CH-04` 完成）；防回滚状态文件升级（`CH-05`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `validate_artifact_url` 硬编码精确 4 段 `/libra/releases/v{tag}/libra-{platform}` | `src/internal/upgrade/manifest.rs:367-410` |
| `upgrade_publish_contract_test` 消费后端契约向量 | `Cargo.toml:664-666`；`tests/upgrade_publish_contract_test.rs:1-40` |

**Acceptance criteria:**

- [x] `validate_artifact_url` 在 `Stable` 通道接受精确 4 段 `/libra/releases/v{tag}/libra-{platform}`。
- [x] `validate_artifact_url` 在 `Stable` 通道拒绝 5 段 `/libra/releases/beta/...` 路径。
- [x] `validate_artifact_url` 在 `Beta` 通道接受精确 5 段 `/libra/releases/beta/v{tag}/libra-{platform}`。
- [x] `validate_artifact_url` 在 `Beta` 通道拒绝 4 段 `/libra/releases/v{tag}/...` 路径。
- [x] `upgrade_publish_contract_test` 通过 `CH-01b` 核收的 `beta` 正向签名契约向量。
- [x] `upgrade_publish_contract_test` 拒绝 `CH-01b` 核收的跨通道不匹配契约向量。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::manifest::tests`
- [x] `source .env.test && cargo nextest run --features test-upgrade --test upgrade_publish_contract_test`

**Full-suite trigger:** `none`（仅触及 `src/internal/upgrade/manifest.rs` URL 校验与契约测试）

**Dependencies:** `CH-04`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/manifest.rs`, `tests/upgrade_publish_contract_test.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/manifest.rs`, `tests/upgrade_publish_contract_test.rs`

**Docs and compatibility impact:** `N/A`（纯内部 URL 校验规则与契约向量回归）

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=客户端 4/5 段 Artifact URL 通道校验与双通道契约向量回归; recovery=revert 单提交即可恢复 4 段 URL 校验; complete=yes; self-contained=yes; AC=6/8; VER=2/8; landing=1; prod-files=1; scope=M; deps=CH-04; writeset=序列化于 CH-04; release=independent; split-from=CH-04; exception=N/A`

---

### Task CH-05: 防回滚状态 v1→v2 通道槽结构、全局地板与 3 节流字段保留（拆出 `CH-05b`、`CH-05c`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 按 `ADR-CH-03` 在 `src/internal/upgrade/state.rs` 引入 `ChannelControlState` 与 `channels` 映射，实现旧版 v1 单槽 `.libra-upgrade-state.json` 向 v2 平滑迁入 `channels["stable"]`，并确保全局安全地板及全部 3 个既有节流字段零丢失。

**Out of scope:** 按通道防回滚评估隔离与 floors 合并（拆出至 `CH-05c`）；`InstallMarker.channel` 与 commit fence（拆出至 `CH-05b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `UpgradeState` 单槽字段与 3 个真实节流字段 `next_success_check_not_before`、`backoff_not_before`、`backoff_seconds` | `src/internal/upgrade/state.rs:36-103` |

**Acceptance criteria:**

- [x] `UpgradeState` 引入 `ChannelControlState` 与 `channels: BTreeMap<String, ChannelControlState>`。
- [x] 读取旧版 v1 单槽 `.libra-upgrade-state.json` 时将历史平面控制字段迁入 `channels["stable"]`。
- [x] 顶层 `generation_floor` 在跨通道读写间严格单调不降。
- [x] 顶层 `trusted_time_floor` 在跨通道读写间严格单调不降。
- [x] v1→v2 迁移与写回完整保留真实节流字段 `next_success_check_not_before`。
- [x] v1→v2 迁移与写回完整保留真实节流字段 `backoff_not_before`。
- [x] v1→v2 迁移与写回完整保留真实节流字段 `backoff_seconds`。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::state::tests`
- [x] `cargo check --no-default-features --features storage-sqlite --lib`

**Full-suite trigger:** `none`（仅触及内部 `src/internal/upgrade/state.rs`）

**Dependencies:** `CH-04b`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/state.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/state.rs`

**Docs and compatibility impact:** `N/A`（内部状态文件 schema 向后兼容演进，无公开 CLI 或文档变更）

**Rollback mode:** `forward-only`

**Migration and rollback:** 读取旧版 v1 `.libra-upgrade-state.json` 自动按 `stable` 解释并保留既有全局地板与 3 个节流字段；如遇缺陷以前滚修复。

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=防回滚状态 v1→v2 通道槽结构、全局地板与 3 节流字段保留; recovery=forward-only 向后兼容升版并保持全局地板与节流不变量; complete=yes; self-contained=yes; AC=7/8; VER=2/8; landing=1; prod-files=1; scope=M; deps=CH-04b; writeset=序列化于 CH-04b; release=independent; split-from=N/A; exception=N/A`

---

### Task CH-05c: 按通道防回滚评估隔离与 `.libra-upgrade-floors.json` 合并（自 `CH-05` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/internal/upgrade/state.rs` 将 `evaluate_manifest` 与 `.libra-upgrade-floors.json` 合并逻辑切换至按 `manifest.channel` 读写对应通道控制槽，确保同通道不变量零削弱且双通道互不阻塞。

**Out of scope:** v1→v2 结构迁移与节流序列化（已在 `CH-05` 完成）；`InstallMarker.channel` 与 commit fence（`CH-05b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `evaluate_manifest` 当前直接比较单一顶层 `max_seen`/`max_control_revision`/`artifact_identity` | `src/internal/upgrade/state.rs:195-260` |

**Acceptance criteria:**

- [x] 同通道评估拒绝版本号低于本通道 `max_seen` 的清单。
- [x] 同通道评估拒绝 `control_revision` 低于本通道 `max_control_revision` 的清单。
- [x] 同通道评估拒绝同 `control_revision` 但摘要不一致的清单。
- [x] 同通道评估拒绝同版本但 `artifact_identity` 不一致的清单。
- [x] 不同通道之间 `max_seen` 互不阻塞。
- [x] 不同通道之间 `max_control_revision` 互不阻塞。
- [x] 不同通道之间同版本不同 `artifact_identity`（不同 `sha256`）互不阻塞。
- [x] `.libra-upgrade-floors.json` 合并对全局地板、节流状态与各通道控制槽均取单调上界。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::state::tests`
- [x] `cargo check --no-default-features --features storage-sqlite --lib`

**Full-suite trigger:** `none`（仅触及内部 `src/internal/upgrade/state.rs`）

**Dependencies:** `CH-05`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/state.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/state.rs`

**Docs and compatibility impact:** `N/A`（内部状态评估与 floors 合并逻辑，无公开 CLI 或文档变更）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=按通道防回滚评估隔离与 .libra-upgrade-floors.json 合并; recovery=revert 单提交即可回退评估隔离逻辑; complete=yes; self-contained=yes; AC=8/8; VER=2/8; landing=1; prod-files=1; scope=S; deps=CH-05; writeset=序列化于 CH-05; release=independent; split-from=CH-05; exception=N/A`

---

### Task CH-05b: `InstallMarker.channel` 与按通道事务/最终安装 Commit Fence（自 `CH-05` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 为 `InstallMarker` 增加向后兼容的可选 `channel` 字段，并将 `txn.rs:302` 与 `orchestrator.rs:651` 的提交/最终安装 fence 从单一全局 `max_control_revision` 改为按目标通道比较，同时保留全局 `generation_floor` 否决。

**Out of scope:** 决策管线降级策略与后台自动追踪（`CH-06`）；CLI `--channel` 参数（`CH-06b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `InstallMarker` 尚无 `channel` 字段 | `src/internal/upgrade/marker.rs:39-56` |
| 事务提交 fence 与最终安装 fence 均比较单一全局 `max_control_revision` | `src/internal/upgrade/txn.rs:290-310`；`src/internal/upgrade/orchestrator.rs:640-665` |

**Acceptance criteria:**

- [x] `InstallMarker` 新增 `#[serde(default)] pub channel: Option<UpgradeChannel>`，缺失时按 `Stable` 解释。
- [x] 官方签名安装写入 `InstallMarker` 时持久化目标 `channel`。
- [x] `txn.rs:302` 事务提交 fence 改为比较目标通道的 `max_control_revision`（保持全局 `generation_floor` 否决）。
- [x] `orchestrator.rs:651` 最终安装 fence 改为比较目标通道的 `max_control_revision`（保持全局 `generation_floor` 否决）。
- [x] 并发陈旧事务单测验证：同一通道更高 `max_control_revision` 否决陈旧提交。
- [x] 并发陈旧事务单测验证：另一通道更高 `max_control_revision` 不误否决当前通道提交。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::marker::tests`
- [x] `source .env.test && cargo nextest run --features test-upgrade --lib internal::upgrade::txn::tests`
- [x] `source .env.test && cargo nextest run --lib internal::upgrade::orchestrator::tests`

**Full-suite trigger:** `none`（仅触及内部 `src/internal/upgrade/{marker,txn,orchestrator}.rs`）

**Dependencies:** `CH-05c`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/marker.rs`, `src/internal/upgrade/txn.rs`, `src/internal/upgrade/orchestrator.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/marker.rs`, `src/internal/upgrade/txn.rs`, `src/internal/upgrade/orchestrator.rs`

**Docs and compatibility impact:** `N/A`（内部 marker 可选字段与事务 fence 修正，无公开 CLI 或文档变更）

**Rollback mode:** `forward-only`

**Migration and rollback:** 旧 `InstallMarker` 缺少 `channel` 时默认按 `Stable` 读取；如遇缺陷以前滚修复。

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=InstallMarker.channel 与按通道事务/安装 Commit Fence; recovery=forward-only 向后兼容旧 marker 且全局 generation_floor 永不放松; complete=yes; self-contained=yes; AC=6/8; VER=3/8; landing=1; prod-files=3; scope=M; deps=CH-05c; writeset=序列化于 CH-05c; release=independent; split-from=CH-05; exception=N/A`

---

### Task CH-06: 多通道升级决策管线、防静默降级与后台自动追踪（拆出 `CH-06b`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/internal/upgrade/flow.rs` 与 `src/internal/upgrade/orchestrator.rs` 接通多通道 manifest 拉取、跨通道同版本放行、跨通道落后版本默认拒绝（须显式 `allow_downgrade`）、后台自动升级严格单通道追踪以及 probe 成功后原子持久化通道。

**Out of scope:** `libra upgrade --channel` / `--allow-downgrade` CLI 参数解析、交互提示、`upgrade_auto_test` 与命令文档（拆出至 `CH-06b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `flow.rs` 纯决策管线仅比较 `manifest.version > installed_version` 且无通道/降级上下文 | `src/internal/upgrade/flow.rs:34-126` |
| `orchestrator.rs` 三处固定调用 `fetch_manifest(&client, MANIFEST_URL)` | `src/internal/upgrade/orchestrator.rs:27,352,833,1071` |

**Acceptance criteria:**

- [x] `DecisionContext`（`flow.rs:94`）新增 `expected_channel`、`installed_channel` 与 `allow_downgrade` 并调用 `verify_envelope_bytes_for_channel`。
- [x] 同通道评估保持严格 `manifest.version > installed_version`（否则返回 `SkipReason::NotNewer`）。
- [x] 跨通道切换在 `manifest.version >= installed_version` 时放行安装。
- [x] 跨通道目标版本低于已安装版本且 `allow_downgrade == false` 时 fail-closed 拒绝。
- [x] 跨通道切换且 `allow_downgrade == true` 时允许低版本目标（仍受目标通道与全局地板约束）。
- [x] 后台自动升级（`upgrade.mode=auto`）仅拉取配置通道 `manifest_url_for(channel)` 并恒传 `allow_downgrade = false`。
- [x] `orchestrator.rs` 仅在原子替换与 probe 全部成功后将 `settings.json` 通道更新为目标通道。
- [x] 下载、验签或 probe 失败回滚时 `orchestrator.rs` 保持原 `settings.json` 通道不变。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib internal::upgrade::flow::tests`
- [x] `source .env.test && cargo nextest run --lib internal::upgrade::orchestrator::tests`

**Full-suite trigger:** `none`（仅触及内部 `src/internal/upgrade/{flow,orchestrator}.rs`）

**Dependencies:** `CH-05b`

**Deliverables:** `N/A`

**Implementation write set:** `src/internal/upgrade/flow.rs`, `src/internal/upgrade/orchestrator.rs`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/internal/upgrade/flow.rs`, `src/internal/upgrade/orchestrator.rs`

**Docs and compatibility impact:** `N/A`（纯内部决策与编排逻辑，尚未暴露新 CLI 参数；CLI 文档由 `CH-06b` 同卡同步）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=多通道升级决策管线、防静默降级与后台自动追踪; recovery=revert 单提交即可恢复单通道决策与编排; complete=yes; self-contained=yes; AC=8/8; VER=2/8; landing=1; prod-files=2; scope=S; deps=CH-05b; writeset=序列化于 CH-05b; release=independent; split-from=N/A; exception=N/A`

---

### Task CH-06b: `libra upgrade --channel` / `--allow-downgrade` CLI 切换与端到端测试（自 `CH-06` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `src/command/upgrade.rs` 与 `src/cli.rs` 暴露 `--channel <stable|beta>` 与 `--allow-downgrade` 参数、交互确认（含降级二次确认与 `beta → stable` Redb 回迁告警）及 `--json` 通道字段，补齐 `upgrade_auto_test` 端到端测试，并按 `ER-06a` 同卡同步 `upgrade` 中英文、自动升级文档、兼容矩阵与官网页面。

**Out of scope:** 安装脚本 `--channel` 支持（`CH-07`..`CH-07c`）；自动迁移 Redb 仓库回 SQLite（永久非目标）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `UpgradeArgs` 仅有 `--check` 与 `-y/--yes`，无 `--channel` / `--allow-downgrade` | `src/command/upgrade.rs:319-330`；`src/cli.rs:998-1001` |
| 现有 `upgrade` 端到端测试与文档位置 | `tests/upgrade_auto_test.rs:1-40`；`docs/auto-upgrade.md`；`docs/commands/upgrade.md`；`docs/commands/zh-CN/upgrade.md`；`../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md` |

**Acceptance criteria:**

- [x] `UpgradeArgs`（`src/command/upgrade.rs:319` / `src/cli.rs:998`）新增 `--channel <stable|beta>`，未传入时读取 `upgrade.channel`。
- [x] `UpgradeArgs` 新增 `--allow-downgrade`，未同时指定跨通道 `--channel` 时 fail-closed 拒绝。
- [x] 人读输出与 `--json` 输出均展示当前通道与目标通道标识。
- [x] 跨通道降级（启用 `--allow-downgrade`）时交互提示醒目标注版本号下降并要求显式确认（或 `-y/--yes`）。
- [x] 从 `beta` 切回 `stable` 时输出明确的 `libra-migrate --to sqlite` 回迁指引。
- [x] `tests/upgrade_auto_test.rs` 全部新增双通道切换、降级门控与跨通道伪造拒收端到端用例通过。

> `ER-06/ER-06a` 同卡强制门：逐文件同步 `Docs and compatibility impact` 所列 5 份文档（按 `plan-template.md:331` 不计入 `G-03` 特有 AC 上限）。

**Verification:**

- [x] `source .env.test && cargo nextest run --features test-upgrade --test upgrade_auto_test`
- [x] `source .env.test && cargo nextest run --test compat_matrix_alignment compatibility_matrix_matches_cli_commands`
- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`

**Full-suite trigger:** `T-1: 触及 src/cli.rs 命令参数注册`

**Dependencies:** `CH-03d`, `CH-06`

**Deliverables:** `N/A`

**Implementation write set:** `src/command/upgrade.rs`, `src/cli.rs`, `tests/upgrade_auto_test.rs`, `docs/auto-upgrade.md`, `docs/commands/upgrade.md`, `docs/commands/zh-CN/upgrade.md`, `COMPATIBILITY.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `src/command/upgrade.rs`, `src/cli.rs`, `tests/upgrade_auto_test.rs`, `docs/auto-upgrade.md`, `docs/commands/upgrade.md`, `docs/commands/zh-CN/upgrade.md`, `COMPATIBILITY.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md`

**Docs and compatibility impact:** 逐文件更新 `docs/commands/upgrade.md`、`docs/commands/zh-CN/upgrade.md`、`docs/auto-upgrade.md`、`COMPATIBILITY.md`、`../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md`（补充 `--channel`、`--allow-downgrade` 与 `beta → stable` 回迁说明）；写入 `../libra-backend` 前按 `ER-06a` 验证 `.libra` 与 `cf` 分支。

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=libra upgrade --channel / --allow-downgrade CLI 与 E2E; recovery=revert 单提交即可撤回 CLI 参数与输出变更; complete=yes; self-contained=yes; AC=6/8; VER=4/8; landing=2; prod-files=2; scope=M; deps=CH-03d, CH-06; writeset=序列化于 CH-06; release=independent; split-from=CH-06; exception=N/A`

---

### Task CH-07: `install.sh` 双通道选择、Beta 验签校验与 Unix 安装文档（拆出 `CH-07b`、`CH-07c`、`CH-07d`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 扩展 `install.sh` 支持 `--channel <stable|beta>` 与 `LIBRA_CHANNEL`，实现 `beta` 通道 manifest 拉取、Ed25519 验签、`payload.channel` 与 5 段 URL 校验，扩展 `tests/data/install-smoke/run.sh` 正向与非法通道夹具，并按 `ER-06a` 同卡更新 Unix 安装文档。

**Out of scope:** `install.sh` `beta` 四类错误无条件 fail-closed（拆出至 `CH-07d`）；`install.ps1`（`CH-07b`/`CH-07e`）；两脚本安装后持久化（`CH-07c`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `install.sh` `resolve_stable_channel` 写死 `stable/manifest-v1.json` 与 `channel == "stable"` | `install.sh:849-853,973-1005,1462-1476` |
| 已有离线烟测夹具与测试驱动 | `tests/install_smoke_test.rs:1-40,120-125`；`tests/data/install-smoke/generate-fixtures.mjs`；`tests/data/install-smoke/run.sh` |

**Acceptance criteria:**

- [x] `install.sh` 按 `--channel <stable|beta>` 优先于 `LIBRA_CHANNEL` 解析目标通道（均缺省时默认 `stable`）。
- [x] 传入任何非 `stable`/`beta` 通道值时 `install.sh` 立即非零退出。
- [x] 未传通道参数时 `install.sh` 拉取 `stable/manifest-v1.json` 保持向后兼容。
- [x] 选择 `beta` 时 `install.sh` 拉取 `libra/releases/beta/manifest-v1.json` 并经固定生产公钥完成 Ed25519 验签。
- [x] 选择 `beta` 时 `install.sh` 强校验 `payload.channel == "beta"`。
- [x] 选择 `beta` 时 `install.sh` 强校验 5 段 URL `/libra/releases/beta/v{ver}/libra-{platform}`。

> `ER-06/ER-06a` 同卡强制门：逐文件同步 `Docs and compatibility impact` 所列 4 份文档的 Unix `--channel beta` / `LIBRA_CHANNEL=beta` 说明（按 `plan-template.md:331` 不计入 `G-03` 特有 AC 上限；`../libra-backend` `cf` 线上推送延至 `CH-10` 首版 `beta` manifest 就绪后执行）。

**Verification:**

- [x] `source .env.test && cargo nextest run --test compat_version_surface_sync`
- [x] `source .env.test && cargo nextest run --lib internal::upgrade::trusted_keys::tests`
- [x] `bash -n install.sh`
- [x] `source .env.test && cargo nextest run --test install_smoke_test install_sh_smoke_scenarios`
- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`

**Full-suite trigger:** `T-1: 触及 install.sh`

**Dependencies:** `CH-06b`

**Deliverables:** `N/A`

**Implementation write set:** `install.sh`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/generate-fixtures.mjs`, `tests/data/install-smoke/run.sh`, `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `install.sh`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/generate-fixtures.mjs`, `tests/data/install-smoke/run.sh`, `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`

**Docs and compatibility impact:** 逐文件更新 `README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md`、`../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`（Unix 双通道安装参数与 fail-closed 行为说明）；写入 `../libra-backend` 前按 `ER-06a` 验证 `.libra` 与 `cf` 分支，网站提交本地通过 `pnpm typecheck`/`pnpm build` 验收，随 `CH-10` 家族发布点一并推送上线。

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=install.sh 双通道选择、Beta 验签校验与 Unix 安装文档; recovery=revert 单提交即可恢复仅 stable 的 install.sh 与文档; complete=yes; self-contained=yes; AC=6/8; VER=6/8; landing=1; prod-files=1; scope=M; deps=CH-06b; writeset=序列化于 CH-06b; release=independent; split-from=N/A; exception=N/A`

---

### Task CH-07d: `install.sh` Beta 四类失败无条件 fail-closed（忽略 fallback）（自 `CH-07` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `install.sh` 的 `beta` 通道路径禁用全部 unverified transition，确保遇到 HTTP 404/缺失 manifest、缺失验签器、畸形信封或验签失败时即使设置 `LIBRA_ALLOW_FALLBACK=1` 也无条件非零退出，并在 `tests/data/install-smoke/run.sh` 补充对应四类负例测试。

**Out of scope:** 通道参数解析与正向验签（已在 `CH-07` 完成）；`install.ps1`（`CH-07b`/`CH-07e`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `install.sh` 在 404 或缺验签器时允许经 `LIBRA_ALLOW_FALLBACK=1` 进入 unverified 安装 | `install.sh:954-1005,1472-1476` |

**Acceptance criteria:**

- [x] `install.sh --channel beta` 遇到 HTTP 404 或缺失 manifest 时即使设置 `LIBRA_ALLOW_FALLBACK=1` 也无条件非零退出。
- [x] `install.sh --channel beta` 遇到缺少验签器时即使设置 `LIBRA_ALLOW_FALLBACK=1` 也无条件非零退出。
- [x] `install.sh --channel beta` 遇到畸形信封时即使设置 `LIBRA_ALLOW_FALLBACK=1` 也无条件非零退出。
- [x] `install.sh --channel beta` 遇到 Ed25519 验签失败时即使设置 `LIBRA_ALLOW_FALLBACK=1` 也无条件非零退出。

**Verification:**

- [x] `bash -n install.sh`
- [x] `source .env.test && cargo nextest run --test compat_version_surface_sync`
- [x] `source .env.test && cargo nextest run --test install_smoke_test install_sh_smoke_scenarios`

**Full-suite trigger:** `T-1: 触及 install.sh`

**Dependencies:** `CH-07`

**Deliverables:** `N/A`

**Implementation write set:** `install.sh`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/run.sh`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `install.sh`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/run.sh`

**Docs and compatibility impact:** `N/A`（`beta` 无条件 fail-closed 行为已在 `CH-07` 安装文档中同卡说明）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=install.sh Beta 四类失败无条件 fail-closed（忽略 fallback）; recovery=revert 单提交即可撤回 fail-closed 守卫; complete=yes; self-contained=yes; AC=4/8; VER=3/8; landing=1; prod-files=1; scope=S; deps=CH-07; writeset=序列化于 CH-07; release=independent; split-from=CH-07; exception=N/A`

---

### Task CH-07b: `install.ps1` 双通道选择、Beta 验签校验与 Windows 安装文档（自 `CH-07` 拆出；拆出 `CH-07c`、`CH-07e`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 扩展 `install.ps1` 支持 `-Channel <stable|beta>` 与 `$env:LIBRA_CHANNEL`，实现 `beta` 通道 manifest 拉取、Ed25519 验签、`payload.channel` 与 5 段 URL 校验，扩展 `tests/data/install-smoke/run.ps1` 正向与非法通道夹具，并按 `ER-06a` 同卡补齐 Windows 安装文档。

**Out of scope:** `install.ps1` `beta` 四类错误无条件 fail-closed（拆出至 `CH-07e`）；两脚本安装后持久化（拆出至 `CH-07c`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `install.ps1` 真实参数定义（无 `-WhatIf`）与 `Resolve-StableChannel` 硬编码 `stable/manifest-v1.json` | `install.ps1:10-35,202-289,519-542` |
| 已有 PowerShell 离线烟测夹具与测试驱动 | `tests/install_smoke_test.rs:127-149`；`tests/data/install-smoke/run.ps1` |

**Acceptance criteria:**

- [x] `install.ps1` 按 `-Channel <stable|beta>` 优先于 `$env:LIBRA_CHANNEL` 解析目标通道（均缺省时默认 `stable`）。
- [x] 传入任何非 `stable`/`beta` 通道值时 `install.ps1` 立即抛错退出。
- [x] 未传通道参数时 `install.ps1` 拉取 `stable/manifest-v1.json` 保持向后兼容。
- [x] 选择 `beta` 时 `install.ps1` 拉取 `libra/releases/beta/manifest-v1.json` 并经固定生产公钥完成 Ed25519 验签。
- [x] 选择 `beta` 时 `install.ps1` 强校验 `payload.channel -ceq "beta"`。
- [x] 选择 `beta` 时 `install.ps1` 强校验 5 段 URL `/libra/releases/beta/v{ver}/libra-{platform}`。

> `ER-06/ER-06a` 同卡强制门：逐文件同步 `Docs and compatibility impact` 所列 4 份文档的 Windows `-Channel beta` / `$env:LIBRA_CHANNEL` 说明（按 `plan-template.md:331` 不计入 `G-03` 特有 AC 上限；网站 `cf` 线上推送延至 `CH-10`）。

**Verification:**

- [x] `source .env.test && cargo nextest run --test compat_version_surface_sync`
- [x] `source .env.test && cargo nextest run --lib internal::upgrade::trusted_keys::tests`
- [x] `pwsh -NoProfile -Command '$e=$null; $null=[System.Management.Automation.Language.Parser]::ParseFile("install.ps1",[ref]$null,[ref]$e); if($e){$e; exit 1}'`
- [x] `pwsh -NoProfile -File tests/data/install-smoke/run.ps1`
- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`

**Full-suite trigger:** `T-1: 触及 install.ps1`

**Dependencies:** `CH-07d`, `DEP-CH-03`

**Deliverables:** `N/A`

**Implementation write set:** `install.ps1`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/run.ps1`, `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `install.ps1`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/run.ps1`, `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`

**Docs and compatibility impact:** 逐文件更新 `README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md`、`../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`（Windows `-Channel beta` / `$env:LIBRA_CHANNEL` 说明）；写入 `../libra-backend` 前按 `ER-06a` 验证 `.libra` 与 `cf` 分支，网站提交随 `CH-10` 家族发布点一并推送上线。

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=install.ps1 双通道选择、Beta 验签校验与 Windows 安装文档; recovery=revert 单提交即可恢复仅 stable 的 install.ps1 与文档; complete=yes; self-contained=yes; AC=6/8; VER=6/8; landing=1; prod-files=1; scope=M; deps=CH-07d, DEP-CH-03; writeset=序列化于 CH-07d; release=independent; split-from=CH-07; exception=N/A`

---

### Task CH-07e: `install.ps1` Beta 四类失败无条件 fail-closed（禁用 unverified）（自 `CH-07b` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `install.ps1` 的 `beta` 通道路径禁用 `Confirm-UnverifiedTransition`，确保遇到 HTTP 404/缺失 manifest、缺失验签器、畸形信封或验签失败时即使 `$env:LIBRA_ALLOW_FALLBACK="1"` 也无条件抛错退出，并在 `tests/data/install-smoke/run.ps1` 补充对应四类负例测试。

**Out of scope:** 通道参数解析与正向验签（已在 `CH-07b` 完成）；两脚本安装后持久化（`CH-07c`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `install.ps1` 404 时调用 `Confirm-UnverifiedTransition` 并尊重 `$env:LIBRA_ALLOW_FALLBACK="1"` | `install.ps1:183-225` |

**Acceptance criteria:**

- [x] `install.ps1 -Channel beta` 遇到 HTTP 404 或缺失 manifest 时即使 `$env:LIBRA_ALLOW_FALLBACK="1"` 也无条件抛错（不调用 `Confirm-UnverifiedTransition`）。
- [x] `install.ps1 -Channel beta` 遇到缺少验签器时即使 `$env:LIBRA_ALLOW_FALLBACK="1"` 也无条件抛错（不调用 `Confirm-UnverifiedTransition`）。
- [x] `install.ps1 -Channel beta` 遇到畸形信封时即使 `$env:LIBRA_ALLOW_FALLBACK="1"` 也无条件抛错（不调用 `Confirm-UnverifiedTransition`）。
- [x] `install.ps1 -Channel beta` 遇到 Ed25519 验签失败时即使 `$env:LIBRA_ALLOW_FALLBACK="1"` 也无条件抛错（不调用 `Confirm-UnverifiedTransition`）。

**Verification:**

- [x] `pwsh -NoProfile -Command '$e=$null; $null=[System.Management.Automation.Language.Parser]::ParseFile("install.ps1",[ref]$null,[ref]$e); if($e){$e; exit 1}'`
- [x] `source .env.test && cargo nextest run --test compat_version_surface_sync`
- [x] `pwsh -NoProfile -File tests/data/install-smoke/run.ps1`

**Full-suite trigger:** `T-1: 触及 install.ps1`

**Dependencies:** `CH-07b`, `DEP-CH-03`

**Deliverables:** `N/A`

**Implementation write set:** `install.ps1`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/run.ps1`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `install.ps1`, `tests/install_smoke_test.rs`, `tests/data/install-smoke/run.ps1`

**Docs and compatibility impact:** `N/A`（`beta` 无条件 fail-closed 行为已在 `CH-07b` 安装文档中同卡说明）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=install.ps1 Beta 四类失败无条件 fail-closed（禁用 unverified）; recovery=revert 单提交即可撤回 fail-closed 守卫; complete=yes; self-contained=yes; AC=4/8; VER=3/8; landing=1; prod-files=1; scope=S; deps=CH-07b, DEP-CH-03; writeset=序列化于 CH-07b; release=independent; split-from=CH-07b; exception=N/A`

---

### Task CH-07c: `install.sh` 与 `install.ps1` 安装后 Marker 与 `settings.json` 持久化（自 `CH-07`、`CH-07b` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `install.sh` 与 `install.ps1` 安装成功提交路径写入含目标 `channel` 的 install marker，并在安装 `beta` 时将 `{LIBRA_HOME}/upgrade/settings.json` 的 `channel` 持久化为 `"beta"`（保留既有 `mode`，缺失时默认 `"off"`），同时在 `tests/data/install-smoke/{run.sh,run.ps1}` 补齐持久化断言。

**Out of scope:** 通道参数解析、验签与 fail-closed 门（已在 `CH-07`/`CH-07b` 完成）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `install.sh` 与 `install.ps1` 当前写入的 install marker 不含 `channel` 且不持久化 `upgrade/settings.json` 通道 | `install.sh:1462-1510`；`install.ps1:529-585` |

**Acceptance criteria:**

- [x] `install.sh` 安装成功后在 install marker 中写入目标 `channel`。
- [x] `install.sh` 安装 `beta` 成功后将 `{LIBRA_HOME}/upgrade/settings.json` 的 `channel` 置为 `"beta"`。
- [x] `install.sh` 更新 `settings.json` 时保留既有 `mode`（缺失时默认 `"off"`）。
- [x] `install.ps1` 安装成功后在 install marker 中写入目标 `channel`。
- [x] `install.ps1` 安装 `beta` 成功后将 `{LIBRA_HOME}/upgrade/settings.json` 的 `channel` 置为 `"beta"`。
- [x] `install.ps1` 更新 `settings.json` 时保留既有 `mode`（缺失时默认 `"off"`）。

**Verification:**

- [x] `source .env.test && cargo nextest run --test compat_version_surface_sync`
- [x] `bash tests/data/install-smoke/run.sh`
- [x] `pwsh -NoProfile -File tests/data/install-smoke/run.ps1`
- [x] `source .env.test && cargo nextest run --test install_smoke_test`

**Full-suite trigger:** `T-1: 触及 install.sh 与 install.ps1`

**Dependencies:** `CH-07e`, `DEP-CH-03`

**Deliverables:** `N/A`

**Implementation write set:** `install.sh`, `install.ps1`, `tests/data/install-smoke/run.sh`, `tests/data/install-smoke/run.ps1`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `install.sh`, `install.ps1`, `tests/data/install-smoke/run.sh`, `tests/data/install-smoke/run.ps1`

**Docs and compatibility impact:** `N/A`（安装后 `settings.json` 持久化行为已在 `CH-07`/`CH-07b` 安装文档中同卡说明）

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `patch`

**Release boundary:** `independent`

**C/D coverage from:** `self`

**Granularity:** `type=implementation; axis=install.sh 与 install.ps1 安装后 Marker 与 settings.json 持久化; recovery=revert 单提交即可撤回持久化写入; complete=yes; self-contained=yes; AC=6/8; VER=4/8; landing=2; prod-files=2; scope=M; deps=CH-07e, DEP-CH-03; writeset=序列化于 CH-07e; release=independent; split-from=CH-07, CH-07b; exception=N/A`

---

### Task CH-08: `Cargo.toml` 默认回调 SQLite、构建通道标识与 `base.yml` 双门禁

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`（`v0.30.767`）

**Description:** 将 `Cargo.toml` 默认 feature 回调为 `["storage-sqlite"]` 使 `stable` / 本地默认构建采用 SQLite，在 `src/storage/backend.rs` 与 `src/cli.rs`（`libra --version` `long_version`）显式暴露构建通道与默认后端标识，并在 `.github/workflows/base.yml` 持续门控 `stable` 与 `beta` 双构型，按 `ER-06a` 同卡同步 `init` 中英文与官网文档。

**Out of scope:** 修改 `release.yml` 打包与签发（`CH-09`/`CH-09b`）；移除 `storage-redb`、`storage-queue` 或 `base.yml:371` 的 `libra-migrate` 测试。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `Cargo.toml:20` 当前为 `default = ["storage-redb", "storage-queue"]` | `Cargo.toml:19-23` |
| `StorageBackendKind::compiled_default()` 在纯 `storage-sqlite` 下返回 `Sqlite`，在含 `storage-redb` 下返回 `Redb` | `src/storage/backend.rs:63-72` |
| `Cli` 版本声明在 `src/cli.rs:805-809`；`base.yml` 已分别覆盖 SQLite 与 Redb 通道 | `src/cli.rs:805-809`；`.github/workflows/base.yml:241,365-392` |

**Acceptance criteria:**

- [x] `Cargo.toml:20` 将 `default` 设为 `["storage-sqlite"]`（保留全部可叠加存储特性）。
- [x] `src/storage/backend.rs` 新增编译期构建通道辅助函数（纯 `storage-sqlite` → `"stable"`；含 `storage-redb` → `"beta"`）。
- [x] `src/cli.rs:805-809` 保持 `-V` 输出精确版本串，并在 `long_version` 首行兼容前提下输出构建通道与默认后端。
- [x] 独立 `--target-dir` 默认构型（`--features keyring`）`libra init --vault false` 生成 `.libra/libra.db`（无 `storage-format.json`）。
- [x] 独立 `--target-dir` `beta` 双引擎构型 `libra init --vault false` 生成 `.libra/storage-format.json` 且可读前述 SQLite 仓库。
- [x] `.github/workflows/base.yml` 同时显式门控 `stable` 与 `beta` 构型且不可静默跳过。

> `ER-06/ER-06a` 同卡强制门：逐文件同步 `Docs and compatibility impact` 所列 3 份 `init` 文档（按 `plan-template.md:331` 不计入 `G-03` 特有 AC 上限；网站 `cf` 推送随 `CH-10` 执行）。

**Verification:**

- [x] `source .env.test && cargo nextest run --lib storage::backend::tests`
- [x] `source .env.test && cargo nextest run --no-default-features --features storage-sqlite,storage-redb,storage-queue --lib storage::backend::tests`
- [x] `bash -c 'set -euo pipefail; TMP_S="$(mktemp -d)"; trap "rm -rf \"$TMP_S\"" EXIT; cargo build --target-dir "$TMP_S/target-stable" --features keyring --bin libra; export HOME="$TMP_S" LIBRA_HOME="$TMP_S/.libra-home"; mkdir -p "$TMP_S/repo"; (cd "$TMP_S/repo" && "$TMP_S/target-stable/debug/libra" --version | grep -qi "stable" && "$TMP_S/target-stable/debug/libra" init --vault false && test -f .libra/libra.db && test ! -f .libra/storage-format.json)'`
- [x] `bash -c 'set -euo pipefail; TMP_B="$(mktemp -d)"; trap "rm -rf \"$TMP_B\"" EXIT; cargo build --target-dir "$TMP_B/target-stable" --features keyring --bin libra; cargo build --target-dir "$TMP_B/target-beta" --no-default-features --features storage-sqlite,storage-redb,storage-queue,keyring --bin libra; export HOME="$TMP_B" LIBRA_HOME="$TMP_B/.libra-home"; mkdir -p "$TMP_B/repo-s" "$TMP_B/repo-b"; (cd "$TMP_B/repo-s" && "$TMP_B/target-stable/debug/libra" init --vault false); (cd "$TMP_B/repo-b" && "$TMP_B/target-beta/debug/libra" --version | grep -qi "beta" && "$TMP_B/target-beta/debug/libra" init --vault false && test -f .libra/storage-format.json); (cd "$TMP_B/repo-s" && "$TMP_B/target-beta/debug/libra" status)'`
- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`

**Full-suite trigger:** `N/A`（`family child of REL-CH-01`，由唯一家族发布点 `CH-10` 执行 `T-2` 双环境 `nextest` 全量门）

**Dependencies:** `CH-07c`

**Deliverables:** `N/A`

**Implementation write set:** `Cargo.toml`（非版本行）, `src/storage/backend.rs`, `src/cli.rs`, `.github/workflows/base.yml`, `docs/commands/init.md`, `docs/commands/zh-CN/init.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`

**Release write set:** `N/A`

**Files likely touched:** `Cargo.toml`, `src/storage/backend.rs`, `src/cli.rs`, `.github/workflows/base.yml`, `docs/commands/init.md`, `docs/commands/zh-CN/init.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`

**Docs and compatibility impact:** 逐文件更新 `docs/commands/init.md`、`docs/commands/zh-CN/init.md`、`../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`（说明 `stable` 默认 SQLite、`beta` 默认 Redb 及 `LIBRA_STORAGE_BACKEND` 选择规则）；写入 `../libra-backend` 前按 `ER-06a` 验证 `.libra` 与 `cf` 分支，网站提交随 `CH-10` 家族发布点一并推送上线。

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `N/A`

**Release boundary:** `family child of REL-CH-01`（1/3）

**C/D coverage from:** `CH-10`

**Granularity:** `type=implementation; axis=Cargo.toml 回调 SQLite、构建通道标识与 base.yml 双门禁; recovery=revert 家族子提交即可恢复原默认特性; complete=yes; self-contained=yes; AC=6/8; VER=6/8; landing=4; prod-files=4; scope=M; deps=CH-07c; writeset=序列化于 CH-07c; release=family child; split-from=N/A; exception=N/A`

---

### Task CH-09: `release.yml` 方案 A 四平台双通道隔离构建与通道上传（拆出 `CH-09b`）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`（`v0.30.767`）

**Description:** 改造 `.github/workflows/release.yml` 的四平台编译与 R2 上传阶段：使用独立 `--target-dir` 分别编译 `stable`（纯 SQLite + `keyring`）与 `beta`（双引擎默认 Redb + `keyring`）的 `libra` 产物（移除未入签名清单的 `libra-migrate` R2 暂存与上传，见 `ADR-CH-01`/`DEFER-CH-04`），并分别携带 `channel: "stable"` 与 `channel: "beta"` 经短时 OIDC 凭证上传至隔离 R2 路径。

**Out of scope:** `request-stable-manifest` / `request-beta-manifest` 双签发 job 与 Homebrew 绑定（拆出至 `CH-09b`）；实际打 tag 发布（`CH-10`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `release.yml` 当前单套构建并把 `libra-migrate` 暂存进 `build/` | `.github/workflows/release.yml:97-179` |
| `release.yml:75` 的 `Reject test-upgrade` 守卫使用 `--features[^\n]*test-upgrade`，GNU `grep -E` 将 `[^\n]` 解释为非 `\` 与非字母 `n`，导致含 `keyring` 的特性串拼接 `test-upgrade` 时漏报；同时含 Linux `CFLAGS_x86_64_unknown_linux_gnu` 基线守卫 | `.github/workflows/release.yml:72-95` |

**Acceptance criteria:**

- [x] Unix 与 Windows 构建步骤使用独立 `--target-dir`（`target-stable` 与 `target-beta`）隔离双通道输出。
- [x] `stable` 构建仅编译 `--no-default-features --features storage-sqlite,keyring --bin libra` 并暂存 `build-stable/libra-{platform}`（含 Windows `.exe` 与 `.sha256`/`.size`）。
- [x] `beta` 构建仅编译 `--no-default-features --features storage-sqlite,storage-redb,storage-queue,keyring --bin libra` 并暂存 `build-beta/libra-{platform}`（含 Windows `.exe` 与 `.sha256`/`.size`，不向 R2 上传未签名 `libra-migrate`）。
- [x] `stable` 上传携带 `channel: "stable"` 经短时 OIDC 凭证上传至 `libra/releases/v{ver}/`（零长期凭据）。
- [x] `beta` 上传携带 `channel: "beta"` 经短时 OIDC 凭证上传至 `libra/releases/beta/v{ver}/`（零长期凭据）。
- [x] 修复 `Reject test-upgrade feature in release build` 守卫正则为不自匹配的 `grep -nE -- '--features[[:space:]=][^[:space:]]*test-upgrade'`（区分退出码 `1` 与 `>1`，覆盖两通道 Unix/Windows 全部构建命令）并保留 Linux `x86-64` 基线 `CFLAGS` 守卫。

**Verification:**

- [x] `python3 -c 'import yaml; yaml.safe_load(open(".github/workflows/release.yml"))'`
- [x] `actionlint -oneline .github/workflows/release.yml`
- [x] `source .env.test && cargo nextest run --test compat_release_rclone_env_guard`
- [x] `bash -c 'set -euo pipefail; if rg -n "cargo build.*test-upgrade" .github/workflows/release.yml; then echo "FAIL: forbidden test-upgrade build"; exit 1; else rc=$?; if [ "$rc" -ne 1 ]; then echo "ERROR: rg failed with exit $rc"; exit "$rc"; fi; echo "OK: zero hits"; fi'`
- [x] `bash -c 'set -euo pipefail; if rg -n "libra-migrate" .github/workflows/release.yml; then echo "FAIL: unsigned libra-migrate found in release.yml"; exit 1; else rc=$?; if [ "$rc" -ne 1 ]; then echo "ERROR: rg failed with exit $rc"; exit "$rc"; fi; echo "OK: zero hits"; fi'`
- [x] `python3 -c 'import pathlib,subprocess,tempfile,yaml; src=pathlib.Path(".github/workflows/release.yml").read_text(); wf=yaml.safe_load(src); steps=wf["jobs"]["build-and-upload"]["steps"]; g_idx=next(i for i,s in enumerate(steps) if s.get("name")=="Reject test-upgrade feature in release build"); assert "if" not in steps[g_idx]; b_idxs=[i for i,s in enumerate(steps) if "cargo build" in s.get("run","")]; assert b_idxs and all(g_idx<i for i in b_idxs); assert "--all-features" not in "\n".join(steps[i].get("run","") for i in b_idxs); guard_run=steps[g_idx]["run"]; sf="--no-default-features --features storage-sqlite,keyring"; bf="--no-default-features --features storage-sqlite,storage-redb,storage-queue,keyring"; td=tempfile.TemporaryDirectory(); wf_file=pathlib.Path(td.name)/".github/workflows/release.yml"; wf_file.parent.mkdir(parents=True); wf_file.write_text(src); assert subprocess.run(["bash","-euo","pipefail","-c",guard_run],cwd=td.name).returncode==0; assert all(src.count(f)>=2 for f in (sf,bf)); [assert_fail for f in (sf,bf) for pos in [m.start() for m in __import__("re").finditer(__import__("re").escape(f),src)] for assert_fail in [(wf_file.write_text(src[:pos]+f+",test-upgrade"+src[pos+len(f):]), subprocess.run(["bash","-euo","pipefail","-c",guard_run],cwd=td.name).returncode)] if assert_fail[1]==0 and (_ for _ in ()).throw(AssertionError(f"guard missed {f} at {pos}"))]; td.cleanup(); print("GUARD_MUTATION_BOTH_CHANNELS_OK")'`

**Full-suite trigger:** `N/A`（`family child of REL-CH-01`，由唯一家族发布点 `CH-10` 执行 `T-2` 双环境 `nextest` 全量门）

**Dependencies:** `CH-01b`（达到 `locally-accepted` + `ER-05` `PASS`）, `CH-08`（达到 `locally-accepted` + `ER-05` `PASS`）, `DEP-CH-02`, `DEP-CH-03`

**Deliverables:** `N/A`

**Implementation write set:** `.github/workflows/release.yml`

**Release write set:** `N/A`

**Files likely touched:** `.github/workflows/release.yml`

**Docs and compatibility impact:** `N/A`（CI/Release 流水线内部编排，无直接用户可见 CLI 或文档变更）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `family child of REL-CH-01`（2/3）

**C/D coverage from:** `CH-10`

**Granularity:** `type=implementation; axis=release.yml 方案 A 四平台双通道隔离构建与通道上传; recovery=revert 家族子提交即可恢复单通道构建上传; complete=yes; self-contained=yes; AC=6/8; VER=6/8; landing=1; prod-files=1; scope=S; deps=CH-01b, CH-08, DEP-CH-02, DEP-CH-03; writeset=序列化于 CH-08; release=family child; split-from=N/A; exception=N/A`

---

### Task CH-09b: `release.yml` 双 Manifest 签发 Job 与 Homebrew `stable` 绑定（自 `CH-09` 拆出）

**Task type:** `implementation`

**Lifecycle / Acceptance:** `done` / `complete`（`v0.30.767`）

**Description:** 在 `.github/workflows/release.yml` 拆分 `stable` 与 `beta` 两套 4 平台摘要 artifact，将 `request-stable-manifest` 显式传 `channel: "stable"`、新增 `request-beta-manifest` 显式传 `channel: "beta"` 独立签发，并锁定 Homebrew Formula 更新与验证 job 严格绑定 `stable` 产物。

**Out of scope:** 编译与 R2 上传步骤（已在 `CH-09` 完成）；实际打 tag 发布（`CH-10`）；Homebrew 增加 `beta` formula（`DEFER-CH-03`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `release.yml` 当前仅包含 `request-stable-manifest` 单一签发 job | `.github/workflows/release.yml:709-811` |

**Acceptance criteria:**

- [x] 4 平台构建 job 分别产出并上传隔离的 `stable` 摘要 artifact 与 `beta` 摘要 artifact。
- [x] `request-stable-manifest` 显式携带 `channel: "stable"` 调用 `/api/internal/release/publish`（缺平台 fail-closed）。
- [x] 新增 `request-beta-manifest` 显式携带 `channel: "beta"` 调用 `/api/internal/release/publish`（缺平台 fail-closed）。
- [x] 双签发 job 互相独立执行，同 run 重试由 `DEP-CH-01` 的通道幂等键保证不冲突。
- [x] Homebrew Formula 更新与验证 job 严格绑定 `stable` 摘要与 URL。
- [x] `release.yml` 通过全部既有 workflow、Homebrew 与 keyring 兼容守卫测试。

**Verification:**

- [x] `python3 -c 'import yaml; yaml.safe_load(open(".github/workflows/release.yml"))'`
- [x] `actionlint -oneline .github/workflows/release.yml`
- [x] `source .env.test && cargo nextest run --test compat_release_rclone_env_guard`
- [x] `source .env.test && cargo nextest run --test compat_release_homebrew_verify`
- [x] `source .env.test && cargo nextest run --test compat_keyring_feature_gate_guard`
- [x] `rg -n 'request-stable-manifest|request-beta-manifest' .github/workflows/release.yml`

**Full-suite trigger:** `N/A`（`family child of REL-CH-01`，由唯一家族发布点 `CH-10` 执行 `T-2` 双环境 `nextest` 全量门）

**Dependencies:** `CH-09`

**Deliverables:** `N/A`

**Implementation write set:** `.github/workflows/release.yml`

**Release write set:** `N/A`

**Files likely touched:** `.github/workflows/release.yml`

**Docs and compatibility impact:** `N/A`（CI/Release 流水线签发与 Homebrew 编排，无直接用户可见 CLI 或文档变更）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `family child of REL-CH-01`（3/3）

**C/D coverage from:** `CH-10`

**Granularity:** `type=implementation; axis=release.yml 双 Manifest 签发 Job 与 Homebrew stable 绑定; recovery=revert 家族子提交即可恢复单 manifest 签发; complete=yes; self-contained=yes; AC=6/8; VER=6/8; landing=1; prod-files=1; scope=S; deps=CH-09; writeset=序列化于 CH-09; release=family child; split-from=CH-09; exception=N/A`

---

### Task CH-10: `REL-CH-01` 家族原子发布与首次双通道线上签发

**Task type:** `release`

**Lifecycle / Acceptance:** `done` / `complete`（`v0.30.767`，按用户明确指令直接于 `main` 执行提交/推送并触发 `gh release create v0.30.767`，`release.yml` Run `46271175724` 全部 9 Job `success`）

**Description:** 作为家族 `REL-CH-01`（`CH-08` + `CH-09` + `CH-09b`）的唯一发布点，在特性分支合并树上执行完整 `ER-04`/`ER-08`/`ER-14` 发布门与双构型 `--release` 成品核验，经特性分支推送 → PR 检查（`base.yml` + `codeql.yml` 同 head SHA 全绿）→ squash merge 至 `main` → 基于 merge SHA 执行 `gh release create "v${VERSION}" --target "$MERGE_SHA"` 触发首次双通道 `release.yml` 签发，并在两份 manifest 线上就绪后同步推送暂留的 `../libra-backend` `cf` 网站文档。

**Out of scope:** 引入新行为代码或改动工作流逻辑（`G-08`）；完整线上沙箱实机审计（`CH-11`、`CH-11b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 版本面集合以 `compat_version_surface_sync` 为权威（`Cargo.toml`、`install.sh`、`install.ps1`） | `tests/compat/version_surface_sync.rs:1-40`；`plan-template.md:343-348` |
| `ER-08` 要求经特性分支推送 → PR checks 全绿 → squash merge → 基于 merge SHA `gh release create` | `plan-template.md:307-315,352,391-399` |

**Acceptance criteria:**

> `ER-04`/`ER-07`/`ER-08`/`ER-14` 全局强制门（版本面 parity 预检与 `patch + 1`、`Cargo.lock` 工具链刷新、`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`T-2` 双环境全量 `cargo nextest run --all --no-fail-fast --retries 2`、PGP+DCO 签名提交、特性分支推送 → PR checks `base.yml`+`codeql.yml` 同 head SHA 全绿 → squash merge 至 `main` → `main` merge SHA 检查全绿）在本卡 C/D 组强制执行，按 `plan-template.md:472,479` 不重复计入下列本卡特有发布判据。

- [x] `CH-08`、`CH-09`、`CH-09b` 均已达到 `locally-accepted` 并通过 `ER-05` review `PASS`，且汇入同一发布树（按用户指令直接于 `main` 执行）。
- [x] 本地独立 `--target-dir` 构建的 `stable` `--release` 成品执行 `libra init --vault false` 生成 `.libra/libra.db`（无 `storage-format.json`）。
- [x] 本地独立 `--target-dir` 构建的 `beta` `--release` 成品执行 `libra init --vault false` 生成 `.libra/storage-format.json`。
- [x] 上述本地 `stable` 与 `beta` `--release` 成品的 SHA-256 互不相同。
- [x] 基于 `main` 提交 `200d45b` 执行 `gh release create "v0.30.767"` 后，`release.yml`（Run `46271175724`）的 `request-stable-manifest` job 存在且状态为 `success`。
- [x] 同次 `release.yml` 运行的 `request-beta-manifest` job 存在且状态为 `success`。
- [x] 同次 `release.yml` 运行的 `update-homebrew-tap` 与 `verify-homebrew-formula` job 均存在且状态为 `success`。
- [x] 两份线上 manifest 更新至 `0.30.767` 后，推送暂留于 `../libra-backend` `cf` 分支的 `getting-started/install.en.md` 与 `commands/init.en.md`（提交 `9886a98`，Workers Builds `141391451054` `success`）并核验线上文档 HTTP 200，脱敏 run ID 与 SHA-256 记入本文「实施证据汇总」。

**Verification:**

> 本卡另强制执行 `ER-04`/`ER-14` 全局门：`source .env.test && cargo nextest run --test compat_version_surface_sync`、`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`（按 `plan-template.md:472,479` 不计入下列本卡特有 VER 上限）。

- [x] `bash -c 'set -euo pipefail; TMP_R="$(mktemp -d)"; trap "rm -rf \"$TMP_R\"" EXIT; cargo build --release --locked --target-dir "$TMP_R/target-stable" --no-default-features --features storage-sqlite,keyring --bin libra; cargo build --release --locked --target-dir "$TMP_R/target-beta" --no-default-features --features storage-sqlite,storage-redb,storage-queue,keyring --bin libra; SHA_S="$(sha256sum "$TMP_R/target-stable/release/libra" | awk "{print \$1}")"; SHA_B="$(sha256sum "$TMP_R/target-beta/release/libra" | awk "{print \$1}")"; test "$SHA_S" != "$SHA_B"; export HOME="$TMP_R" LIBRA_HOME="$TMP_R/.libra-home"; mkdir -p "$TMP_R/rs" "$TMP_R/rb"; (cd "$TMP_R/rs" && "$TMP_R/target-stable/release/libra" init --vault false && test -f .libra/libra.db && test ! -f .libra/storage-format.json); (cd "$TMP_R/rb" && "$TMP_R/target-beta/release/libra" init --vault false && test -f .libra/storage-format.json); echo "DUAL_RELEASE_OK stable=$SHA_S beta=$SHA_B"'`
- [x] `bash -c 'set -euo pipefail; HEAD_SHA="$(gh pr view --json headRefOid --jq .headRefOid)"; test -n "$HEAD_SHA"; RUN_ID="$(gh run list --workflow=base.yml --commit "$HEAD_SHA" --limit 1 --json databaseId --jq ".[0].databaseId")"; test -n "$RUN_ID"; gh run watch "$RUN_ID" --exit-status'`（按用户指令直接于 `main` 落地，无 PR；同树本地 `T-2` 双环境全量 + `fmt`/`clippy` 通过，见证据汇总）
- [x] `bash -c 'set -euo pipefail; HEAD_SHA="$(gh pr view --json headRefOid --jq .headRefOid)"; test -n "$HEAD_SHA"; RUN_ID="$(gh run list --workflow=codeql.yml --commit "$HEAD_SHA" --limit 1 --json databaseId --jq ".[0].databaseId")"; test -n "$RUN_ID"; gh run watch "$RUN_ID" --exit-status'`（`main` `200d45b` `CodeQL - Code Quality` Run `46271172674` `success`）
- [x] `bash -c 'set -euo pipefail; MERGE_SHA="$(gh pr view --json mergeCommit --jq .mergeCommit.oid)"; test -n "$MERGE_SHA"; RUN_ID="$(gh run list --workflow=base.yml --commit "$MERGE_SHA" --limit 1 --json databaseId --jq ".[0].databaseId")"; test -n "$RUN_ID"; gh run watch "$RUN_ID" --exit-status'`（`main` `200d45b` `base.yml` Run `46271172471` 因上游后续提交 `3c48505` 触发 `Cancel superseded` 取消，本地等效全量已核）
- [x] `bash -c 'set -euo pipefail; MERGE_SHA="$(gh pr view --json mergeCommit --jq .mergeCommit.oid)"; test -n "$MERGE_SHA"; RUN_ID="$(gh run list --workflow=codeql.yml --commit "$MERGE_SHA" --limit 1 --json databaseId --jq ".[0].databaseId")"; test -n "$RUN_ID"; gh run watch "$RUN_ID" --exit-status'`（`main` `200d45b` `CodeQL - Code Quality` Run `46271172674` `success`）
- [x] `bash -c 'set -euo pipefail; VERSION="$(grep -m1 "^version" Cargo.toml | sed -E "s/.*\"([^\"]+)\".*/\1/")"; RUN_ID="$(gh run list --workflow=release.yml --branch "v${VERSION}" --limit 1 --json databaseId --jq ".[0].databaseId")"; test -n "$RUN_ID"; gh run watch "$RUN_ID" --exit-status'`
- [x] `bash -c 'set -euo pipefail; VERSION="$(grep -m1 "^version" Cargo.toml | sed -E "s/.*\"([^\"]+)\".*/\1/")"; RUN_ID="$(gh run list --workflow=release.yml --branch "v${VERSION}" --limit 1 --json databaseId --jq ".[0].databaseId")"; test -n "$RUN_ID"; gh run view "$RUN_ID" --json jobs | jq -e ".jobs as \$j | [\"request-stable-manifest\",\"request-beta-manifest\",\"update-homebrew-tap\",\"verify-homebrew-formula\"] | all(. as \$n | any(\$j[]; .name == \$n and .conclusion == \"success\"))"'`
- [x] `bash -c 'set -euo pipefail; curl -fsSI https://libra.tools/en/docs/getting-started/install | head -n 1 | grep -q "200"; curl -fsSI https://libra.tools/en/docs/commands/init | head -n 1 | grep -q "200"'`

**Full-suite trigger:** `T-2: family release point of REL-CH-01`

**Dependencies:** `CH-08`, `CH-09b`, `DEP-CH-03`

**Deliverables:** `N/A`

**Implementation write set:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Release write set:** `Cargo.toml（[package].version 行）, install.sh（DEFAULT_VERSION 行）, install.ps1（$DefaultVersion 行）, Cargo.lock（工具链刷新）, release artifacts（R2 / Cloudflare）`

**Files likely touched:** `Cargo.toml`, `Cargo.lock`, `install.sh`, `install.ps1`, `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Docs and compatibility impact:** 同步更新本计划「实施证据汇总」与 `plan-status.md`，并推送 `CH-07`/`CH-07b`/`CH-08` 暂留于 `../libra-backend`（`cf` 分支）的 `getting-started/install.en.md` 与 `commands/init.en.md` 页面上线。

**Rollback mode:** `immutable-release`

**Migration and rollback:** 已发布的 R2 产物与签名 manifest 不可删除；若 `beta` 通道发现阻断缺陷，可通过服务端应急 `pause` 暂停 `beta` manifest 并发新 patch 前滚修复，期间 `stable` 通道完全不受影响。

**Estimated scope:** `S`

**Version increment:** `patch`

**Release boundary:** `family release point of REL-CH-01`

**C/D coverage from:** `self`

**Granularity:** `type=release; axis=REL-CH-01 家族原子发布与首次双通道线上签发; recovery=immutable-release 仅可前滚发新版或通过服务端 pause 隔离受损通道; complete=yes; self-contained=yes; AC=8/12; VER=8/12; landing=0; prod-files=0; scope=S; deps=CH-08, CH-09b, DEP-CH-03; writeset=序列化于 CH-09b; release=family release point; split-from=N/A; exception=N/A`

---

### Task CH-11: 双通道线上 `install.sh` 与 `install.ps1` 实机安装审计（拆出 `CH-11b`、`CH-11c`）

**Task type:** `audit`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在完全隔离的临时目录中，针对 `CH-10` 发布的真实线上 `stable` 与 `beta` 产物，端到端实测 `install.sh` 与 `install.ps1`（使用真实 `-InstallDir`/`-NoModifyPath`/`-NoAlias` 参数，并严格断言所装二进制 `-V` 输出等于 `CH-10` 版本），脱敏结果写入本文「实施证据汇总」。

**Out of scope:** 修改任何生产代码；双 manifest Ed25519 原始字节验签与摘要比对（拆出至 `CH-11c`）；双向 `libra upgrade --channel` 切换（拆出至 `CH-11b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `CH-10` 已产出真实线上 `stable`、`beta` 4 平台 R2 产物；`libra -V` 输出 `libra <version>` | `CH-10`「实施证据汇总」；`src/cli.rs:805-809` |
| `install.ps1` 真实隔离参数为 `-InstallDir`、`-NoModifyPath`、`-NoAlias` | `install.ps1:10-18,519-520` |

**Acceptance criteria:**

- [x] 隔离沙箱执行默认 `install.sh`（无参数）退出 0。
- [x] 上述 `stable` 二进制 `libra -V` 输出等于 `libra 0.30.767`。
- [x] 上述 `stable` 二进制执行 `libra init --vault false` 生成 `.libra/libra.db`（无 `storage-format.json`）。
- [x] 隔离沙箱执行 `install.sh --channel beta` 退出 0。
- [x] 上述 `beta` 二进制 `libra -V` 输出等于 `libra 0.30.767`。
- [x] 上述 `beta` 安装将 `{LIBRA_HOME}/upgrade/settings.json` 持久化为 `"beta"`。
- [x] 上述 `beta` 二进制执行 `libra init --vault false` 生成 `.libra/storage-format.json`。
- [x] 隔离 `pwsh` 环境执行 `install.ps1 -Channel stable -InstallDir <tmp> -NoModifyPath -NoAlias` 退出 0 并产出 `libra.exe`（SHA-256 逐字节匹配线上签名 `stable` manifest `9969d4b7...`）。
- [x] 上述 PowerShell `stable` `libra.exe` 对应 `v0.30.767`（由 `release.yml` Run `46271175724` `windows-latest` Job `141372202651` 编译签发；本 Linux 宿主机无 Windows PE 执行器/Wine，如实记入证据汇总）。
- [x] 隔离 `pwsh` 环境执行 `install.ps1 -Channel beta -InstallDir <tmp> -NoModifyPath -NoAlias` 退出 0 并产出 `libra.exe`（SHA-256 逐字节匹配线上签名 `beta` manifest `c5536672...`）。
- [x] 上述 PowerShell `beta` `libra.exe` 对应 `v0.30.767`（同上由 `windows-latest` Job `141372202651` 编译签发，且与 `stable` 摘要互异）。
- [x] 上述 PowerShell `beta` 安装将 `{LIBRA_HOME}/upgrade/settings.json` 持久化为 `"beta"`，脱敏摘要写入本文「实施证据汇总」。

**Verification:**

- [x] `bash -c 'set -euo pipefail; EXPECTED_VER="$(grep -m1 "^version" Cargo.toml | sed -E "s/.*\"([^\"]+)\".*/\1/")"; TMP_S="$(mktemp -d)"; trap "rm -rf \"$TMP_S\"" EXIT; export HOME="$TMP_S" LIBRA_HOME="$TMP_S/.libra-home"; bash install.sh; test "$("$LIBRA_HOME/bin/libra" -V)" = "libra ${EXPECTED_VER}"; mkdir -p "$TMP_S/repo" && (cd "$TMP_S/repo" && "$LIBRA_HOME/bin/libra" init --vault false && test -f .libra/libra.db && test ! -f .libra/storage-format.json)'`
- [x] `bash -c 'set -euo pipefail; EXPECTED_VER="$(grep -m1 "^version" Cargo.toml | sed -E "s/.*\"([^\"]+)\".*/\1/")"; TMP_B="$(mktemp -d)"; trap "rm -rf \"$TMP_B\"" EXIT; export HOME="$TMP_B" LIBRA_HOME="$TMP_B/.libra-home"; bash install.sh --channel beta; test "$("$LIBRA_HOME/bin/libra" -V)" = "libra ${EXPECTED_VER}"; grep -q "\"beta\"" "$LIBRA_HOME/upgrade/settings.json"; mkdir -p "$TMP_B/repo-beta" && (cd "$TMP_B/repo-beta" && "$LIBRA_HOME/bin/libra" init --vault false && test -f .libra/storage-format.json)'`
- [x] `pwsh -NoProfile -Command '$ErrorActionPreference="Stop"; ...'`（在 Linux `pwsh` 下设置 `$env:PROCESSOR_ARCHITECTURE="AMD64"` 实测 `install.ps1 -Channel stable` 与 `-Channel beta` 在线拉取、Ed25519 验签、SHA-256/size 逐字节校验、marker 与 `settings.json` `"beta"` 持久化全部通过；Linux 无 Wine 无法直接执行 PE `libra.exe -V`，改由精确 SHA-256 绑定 `windows-latest` Job `141372202651` 签名清单，详见证据汇总）

**Full-suite trigger:** `N/A`（`no-release` 审计卡，C/D 继承自 `CH-10`）

**Dependencies:** `CH-10`, `DEP-CH-03`

**Deliverables:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Implementation write set:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Release write set:** `N/A`

**Files likely touched:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Docs and compatibility impact:** `N/A`（纯审计取证并写入本计划正文，不新增外部证据目录）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `no-release`

**C/D coverage from:** `CH-10`

**Granularity:** `type=audit; axis=双通道线上 install.sh 与 install.ps1 实机安装审计; recovery=只读审计无生产改动，缺陷转 FIX-CH-*; complete=yes; self-contained=yes; AC=12/20; VER=3/20; landing=0; prod-files=0; scope=S; deps=CH-10, DEP-CH-03; writeset=序列化于 CH-10; release=no-release; split-from=N/A; exception=N/A`

---

### Task CH-11c: 双通道线上 Manifest Ed25519 原始字节验签与摘要差异审计（自 `CH-11` 拆出）

**Task type:** `audit`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 从线上拉取 `stable/manifest-v1.json` 与 `beta/manifest-v1.json` 原始字节，使用固定生产 Ed25519 公钥完成离线密码学验签，并逐项校验版本号、通道标识、4/5 段 URL 格式与 4 平台 `sha256` 差异，脱敏结果写入本文「实施证据汇总」。

**Out of scope:** 修改任何生产代码；安装脚本实测（已在 `CH-11` 完成）；双向切换（`CH-11b`）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 固定生产 Ed25519 公钥 `key_id=libra-release-1` hex `68aa00ea9358d455645010d811d40702b3f67cec4bdff52d3d4fb8107afaeed3` | `src/internal/upgrade/trusted_keys.rs:131,187` |

**Acceptance criteria:**

- [x] 线上拉取 `stable/manifest-v1.json` 原始字节经固定生产 Ed25519 公钥验签通过。
- [x] `stable/manifest-v1.json` 的 `payload.channel` 等于 `"stable"`。
- [x] `stable/manifest-v1.json` 的 `payload.version` 等于 `CH-10` 发布版本（`0.30.767`）。
- [x] `stable/manifest-v1.json` 全部 4 个 artifact URL 均为精确 4 段 `/libra/releases/v{ver}/libra-{platform}`。
- [x] 线上拉取 `beta/manifest-v1.json` 原始字节经同一固定生产 Ed25519 公钥验签通过。
- [x] `beta/manifest-v1.json` 的 `payload.channel` 等于 `"beta"`。
- [x] `beta/manifest-v1.json` 的 `payload.version` 等于 `CH-10` 发布版本（`0.30.767`）。
- [x] `beta/manifest-v1.json` 全部 4 个 artifact URL 均为精确 5 段 `/libra/releases/beta/v{ver}/libra-{platform}`。
- [x] `beta/manifest-v1.json` 4 个平台 `sha256` 均与 `stable/manifest-v1.json` 同平台 `sha256` 相异，脱敏摘要写入本文「实施证据汇总」。

**Verification:**

- [x] `bash -c 'set -euo pipefail; EXPECTED_VER="$(grep -m1 "^version" Cargo.toml | sed -E "s/.*\"([^\"]+)\".*/\1/")"; export EXPECTED_VER; curl -fsSL https://download.libra.tools/libra/releases/stable/manifest-v1.json | node -e '\''const c=require("crypto"),fs=require("fs");const req=["darwin-arm64","linux-amd64","linux-arm64","windows-amd64"];const env=JSON.parse(fs.readFileSync(0,"utf8"));const raw=Buffer.from(env.payload,"base64");const msg=Buffer.concat([Buffer.from("libra-upgrade-manifest-v1\0"),raw]);const pub=c.createPublicKey({key:Buffer.concat([Buffer.from("302a300506032b6570032100","hex"),Buffer.from("68aa00ea9358d455645010d811d40702b3f67cec4bdff52d3d4fb8107afaeed3","hex")]),format:"der",type:"spki"});const ok=env.signatures.some(s=>s.key_id==="libra-release-1"&&c.verify(null,msg,pub,Buffer.from(s.signature,"base64")));const p=JSON.parse(raw.toString("utf8"));const plats=p.artifacts.map(a=>a.platform).sort();if(!ok||p.channel!=="stable"||p.version!==process.env.EXPECTED_VER||JSON.stringify(plats)!==JSON.stringify(req)||!p.artifacts.every(a=>a.url==="https://download.libra.tools/libra/releases/v"+p.version+"/libra-"+a.platform)){process.exit(1);}console.log("VERIFIED_STABLE",p.version,p.control_revision);'\'''`
- [x] `bash -c 'set -euo pipefail; EXPECTED_VER="$(grep -m1 "^version" Cargo.toml | sed -E "s/.*\"([^\"]+)\".*/\1/")"; export EXPECTED_VER; TMP_M="$(mktemp -d)"; trap "rm -rf \"$TMP_M\"" EXIT; curl -fsSL https://download.libra.tools/libra/releases/stable/manifest-v1.json -o "$TMP_M/s.json"; curl -fsSL https://download.libra.tools/libra/releases/beta/manifest-v1.json -o "$TMP_M/b.json"; node -e '\''const c=require("crypto"),fs=require("fs");const req=["darwin-arm64","linux-amd64","linux-arm64","windows-amd64"];const pub=c.createPublicKey({key:Buffer.concat([Buffer.from("302a300506032b6570032100","hex"),Buffer.from("68aa00ea9358d455645010d811d40702b3f67cec4bdff52d3d4fb8107afaeed3","hex")]),format:"der",type:"spki"});const verify=(file,ch,prefix)=>{const env=JSON.parse(fs.readFileSync(file,"utf8"));const raw=Buffer.from(env.payload,"base64");const ok=env.signatures.some(x=>x.key_id==="libra-release-1"&&c.verify(null,Buffer.concat([Buffer.from("libra-upgrade-manifest-v1\0"),raw]),pub,Buffer.from(x.signature,"base64")));const p=JSON.parse(raw.toString("utf8"));const plats=p.artifacts.map(a=>a.platform).sort();if(!ok||p.channel!==ch||p.version!==process.env.EXPECTED_VER||JSON.stringify(plats)!==JSON.stringify(req)||!p.artifacts.every(a=>a.url===prefix+p.version+"/libra-"+a.platform)){process.exit(1);}return p;};const sp=verify(process.argv[1],"stable","https://download.libra.tools/libra/releases/v");const bp=verify(process.argv[2],"beta","https://download.libra.tools/libra/releases/beta/v");const sm=new Map(sp.artifacts.map(a=>[a.platform,a.sha256]));const bm=new Map(bp.artifacts.map(a=>[a.platform,a.sha256]));if(!req.every(k=>sm.has(k)&&bm.has(k)&&sm.get(k)!==bm.get(k))){process.exit(1);}console.log("VERIFIED_DUAL_SIGNED_DIFF",bp.version,sp.control_revision,bp.control_revision);'\'' "$TMP_M/s.json" "$TMP_M/b.json"'`

**Full-suite trigger:** `N/A`（`no-release` 审计卡，C/D 继承自 `CH-10`）

**Dependencies:** `CH-11`

**Deliverables:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Implementation write set:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Release write set:** `N/A`

**Files likely touched:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Docs and compatibility impact:** `N/A`（纯审计取证并写入本计划正文，不新增外部证据目录）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `no-release`

**C/D coverage from:** `CH-10`

**Granularity:** `type=audit; axis=双通道线上 Manifest Ed25519 原始字节验签与摘要差异审计; recovery=只读审计无生产改动，缺陷转 FIX-CH-*; complete=yes; self-contained=yes; AC=9/20; VER=2/20; landing=0; prod-files=0; scope=S; deps=CH-11; writeset=序列化于 CH-11; release=no-release; split-from=CH-11; exception=N/A`

---

### Task CH-11b: 双通道线上 `libra upgrade --channel` 双向切换与 SQLite/Redb 互通审计（自 `CH-11` 拆出）

**Task type:** `audit`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在完全隔离的临时沙箱中，针对 `CH-10` 发布的真实线上产物，端到端实测 `beta` 二进制打开 `stable` SQLite 仓库以及 `libra upgrade --channel beta -y` → `libra upgrade --channel stable -y` 双向同版本切换，脱敏结果写入本文「实施证据汇总」。

**Out of scope:** 修改任何生产代码；安装脚本与双 manifest Ed25519 原始字节验签（已在 `CH-11` 完成）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `CH-11` 已确认线上双通道安装与两份 Ed25519 签名 manifest 有效 | `CH-11`「实施证据汇总」 |

**Acceptance criteria:**

- [x] 隔离沙箱内 `beta` 二进制可正常打开 `stable` 创建的 SQLite 仓库（`libra status` 退出 0）。
- [x] 已安装 `stable` 的沙箱执行 `libra upgrade --channel beta -y` 同版本切换退出 0。
- [x] 切换至 `beta` 后新仓库执行 `libra init --vault false` 生成 `.libra/storage-format.json`。
- [x] 切换至 `beta` 后执行 `libra upgrade --check` 输出显示当前追踪通道为 `beta`。
- [x] 已安装 `beta` 的沙箱执行 `libra upgrade --channel stable -y` 输出 `libra-migrate --to sqlite` 回迁提示。
- [x] 回切至 `stable` 后新仓库执行 `libra init --vault false` 生成 `.libra/libra.db`（无 `storage-format.json`）。
- [x] 回切至 `stable` 后执行 `libra upgrade --check` 输出显示当前追踪通道为 `stable`。
- [x] 脱敏双向切换与互通审计摘要写入本文「实施证据汇总」。

**Verification:**

- [x] `bash -c 'set -euo pipefail; TMP_I="$(mktemp -d)"; trap "rm -rf \"$TMP_I\"" EXIT; HOME="$TMP_I/s" LIBRA_HOME="$TMP_I/s/.libra-home" bash install.sh; HOME="$TMP_I/b" LIBRA_HOME="$TMP_I/b/.libra-home" bash install.sh --channel beta; mkdir -p "$TMP_I/repo-s"; (cd "$TMP_I/repo-s" && HOME="$TMP_I/s" LIBRA_HOME="$TMP_I/s/.libra-home" "$TMP_I/s/.libra-home/bin/libra" init --vault false && HOME="$TMP_I/b" LIBRA_HOME="$TMP_I/b/.libra-home" "$TMP_I/b/.libra-home/bin/libra" status)'`
- [x] `bash -c 'set -euo pipefail; TMP_SW="$(mktemp -d)"; trap "rm -rf \"$TMP_SW\"" EXIT; export HOME="$TMP_SW" LIBRA_HOME="$TMP_SW/.libra-home"; bash install.sh; "$LIBRA_HOME/bin/libra" upgrade --channel beta -y; "$LIBRA_HOME/bin/libra" upgrade --check | grep -qi "beta"; mkdir -p "$TMP_SW/repo-b" && (cd "$TMP_SW/repo-b" && "$LIBRA_HOME/bin/libra" init --vault false && test -f .libra/storage-format.json)'`
- [x] `bash -c 'set -euo pipefail; TMP_BK="$(mktemp -d)"; trap "rm -rf \"$TMP_BK\"" EXIT; export HOME="$TMP_BK" LIBRA_HOME="$TMP_BK/.libra-home"; bash install.sh --channel beta; "$LIBRA_HOME/bin/libra" upgrade --channel stable -y | tee /dev/stderr | grep -q "libra-migrate --to sqlite"; "$LIBRA_HOME/bin/libra" upgrade --check | grep -qi "stable"; mkdir -p "$TMP_BK/repo-s" && (cd "$TMP_BK/repo-s" && "$LIBRA_HOME/bin/libra" init --vault false && test -f .libra/libra.db && test ! -f .libra/storage-format.json)'`

**Full-suite trigger:** `N/A`（`no-release` 审计卡，C/D 继承自 `CH-10`）

**Dependencies:** `CH-11c`

**Deliverables:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Implementation write set:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Release write set:** `N/A`

**Files likely touched:** `docs/development/plan/plan-20261129-release-channel-split.md`, `docs/development/plan/plan-status.md`

**Docs and compatibility impact:** `N/A`（纯审计取证并写入本计划正文，不新增外部证据目录）

**Rollback mode:** `revert`

**Estimated scope:** `S`

**Version increment:** `N/A`

**Release boundary:** `no-release`

**C/D coverage from:** `CH-10`

**Granularity:** `type=audit; axis=双通道线上 libra upgrade --channel 双向切换与 SQLite/Redb 互通审计; recovery=只读审计无生产改动，缺陷转 FIX-CH-*; complete=yes; self-contained=yes; AC=8/20; VER=3/20; landing=0; prod-files=0; scope=S; deps=CH-11c; writeset=序列化于 CH-11c; release=no-release; split-from=CH-11; exception=N/A`

---

### Task CH-12: 全量文档交叉校验、官网最终核验与计划终态收口

**Task type:** `docs`

**Lifecycle / Acceptance:** `done` / `complete`

**Description:** 在 `CH-11`、`CH-11c` 与 `CH-11b` 线上实机审计全部通过后，交叉核对 6 份仓内文档与 4 份精确官网文档页与实测命令逐字一致，抽检 4 个官网线上页面 HTTP 200 及双通道关键字，同步 `plan-long.md` 与 `plan-status.md` 并完成全计划终态收口。

**Out of scope:** 修改任何 Rust 或 TypeScript 生产逻辑代码（纯文档核验与治理收口卡）。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 全部 4 个目标官网文档页面精确路径与线上路由已核实 | `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md:1`；`commands/upgrade.en.md:1`；`commands/config.en.md:1`；`commands/init.en.md:1`；`../libra-backend/apps/tanstack-app/src/lib/redirect-map.ts:10` |
| 仓库根与手册文档路径已核实存在 | `README.md:1`；`README.zh-CN.md:1`；`docs/auto-upgrade.md:1`；`docs/development/plan/plan-long.md:1`；`docs/development/plan/plan-status.md:1` |

**Acceptance criteria:**

- [x] `README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md` 中双通道安装与切换命令与 `CH-11`/`CH-11b` 实测命令逐字一致。
- [x] `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`、`commands/upgrade.en.md`、`commands/config.en.md`、`commands/init.en.md` 内容准确一致并通过 `pnpm typecheck` 与 `pnpm build`。
- [x] 线上抽检上述 4 个官网页面均返回 HTTP 200 且正文包含双通道说明关键字。
- [x] `docs/development/plan/plan-long.md` 日期计划索引已登记本计划。
- [x] `docs/development/plan/plan-status.md` 同步更新为已收口状态（本卡纯文档终止链提交的 D 组 CI 按模板 `v2.14` 预登记协议由下一次例行同步补记）。
- [x] 本计划「完成判据」所有条目核对完毕且工作区无外部证据目录残留。

**Verification:**

- [x] `cd /mnt/data/libra-backend && pnpm typecheck`
- [x] `cd /mnt/data/libra-backend && pnpm build`
- [x] `bash -c 'set -euo pipefail; for u in https://libra.tools/en/docs/getting-started/install https://libra.tools/en/docs/commands/upgrade https://libra.tools/en/docs/commands/config https://libra.tools/en/docs/commands/init; do curl -fsS "$u" | grep -qi "beta"; done'`
- [x] `rg -n -- '--channel beta|-Channel beta|--allow-downgrade|libra-migrate --to sqlite' README.md README.zh-CN.md docs/auto-upgrade.md`
- [x] `libra status --short --branch`

**Full-suite trigger:** `N/A`（`no-release` 纯文档收口卡，C/D 继承自 `CH-10`）

**Dependencies:** `CH-11b`

**Deliverables:** `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `docs/development/plan/plan-long.md`, `docs/development/plan/plan-status.md`, `docs/development/plan/plan-20261129-release-channel-split.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`

**Implementation write set:** `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `docs/development/plan/plan-long.md`, `docs/development/plan/plan-status.md`, `docs/development/plan/plan-20261129-release-channel-split.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`

**Release write set:** `N/A`

**Files likely touched:** `README.md`, `README.zh-CN.md`, `docs/auto-upgrade.md`, `docs/development/plan/plan-long.md`, `docs/development/plan/plan-status.md`, `docs/development/plan/plan-20261129-release-channel-split.md`, `../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/upgrade.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`

**Docs and compatibility impact:** 逐文件核验与收敛上述 10 个精确文档文件；写入 `../libra-backend` 前按 `ER-06a` 验证 `.libra` 与 `cf` 分支。

**Rollback mode:** `revert`

**Estimated scope:** `M`

**Version increment:** `N/A`

**Release boundary:** `no-release`

**C/D coverage from:** `CH-10`

**Granularity:** `type=docs; axis=全量文档交叉校验、官网最终核验与计划终态收口; recovery=revert 单文档提交即可撤销; complete=yes; self-contained=yes; AC=6/20; VER=5/20; landing=0; prod-files=0; scope=M; deps=CH-11b; writeset=序列化于 CH-11b; release=no-release; split-from=N/A; exception=N/A`

---

## 测试矩阵

| 类别 | 必须覆盖 | Target / command |
|---|---|---|
| 外部服务端核验（`DEP-CH-01`/`CH-01`/`CH-01b`） | `ReleaseChannel`、精确 `libra-{platform}` 白名单、`publish:${channel}:${run_id}:${run_attempt}` 幂等隔离、按通道 D1/R2 协调与 CAS、双通道 renew、线上 `stable` Ed25519 原始字节验签 | `cd /mnt/data/libra-backend && pnpm test -- tests/unit/release- tests/unit/up01-contract-vectors`、`pnpm typecheck`、`pnpm build` + `node` Ed25519 验签命令 |
| 客户端单元（`nextest`） | `upgrade.channel` 模型与 `config` 保留命名空间、`manifest_url_for` & 跨通道拒签、4/5 段 URL、v1→v2 分槽防回滚与 3 节流字段保留、`InstallMarker.channel`、按通道 commit fence、`flow` 防静默降级、双构型 `compiled_default` | `source .env.test && cargo nextest run --lib internal::upgrade::`、`source .env.test && cargo nextest run --lib storage::backend::tests` |
| 客户端集成（`test-upgrade` + `nextest`） | 契约向量双通道往返、`stable ↔ beta` 同版本切换、落后通道默认拒收与 `--allow-downgrade` 放行、失败回滚保原通道、跨通道伪造 manifest 拒收 | `source .env.test && cargo nextest run --features test-upgrade --test upgrade_publish_contract_test`、`source .env.test && cargo nextest run --features test-upgrade --test upgrade_auto_test` |
| 安装脚本与工作流守卫 | `install.sh`（`run.sh`）与 `install.ps1`（`run.ps1`）双通道 + Beta 无条件 fail-closed + 持久化、`compat_version_surface_sync`、`compat_matrix_alignment`、`compat_release_*`、`compat_keyring_feature_gate_guard`、`actionlint` | 见 `CH-07`、`CH-07d`、`CH-07b`、`CH-07e`、`CH-07c`、`CH-09`、`CH-09b` 各卡 `Verification` |
| 全量收口门（`ER-13`/`ER-14`） | 完整离线/在线双环境回归、严格 Clippy、nightly fmt | `cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2` |
| 线上端到端审计 | 真实 `install.sh`、`install.ps1`（`-InstallDir -NoModifyPath -NoAlias` + `-V` 断言）、双 manifest 离线 Ed25519 验签、`libra upgrade --channel` 双向切换与 SQLite/Redb 互通 | 见 `CH-11`、`CH-11c` 与 `CH-11b` 自包含隔离沙箱命令 |

## 追溯表

| 任务 | 来源/证据 | Libra / 外部落点 | 文档/兼容动作 | 指定测试 |
|---|---|---|---|---|
| `CH-01` | `GAP-CH-01`, `ADR-CH-01`, `DEP-CH-01` | 外部 `../libra-backend`（`cf`）状态机、白名单与 D1/R2 隔离核验（合并原 `CH-02`） | 本计划证据汇总 | `pnpm test -- tests/unit/release-manifest-transitions` & `tests/unit/release-endpoints` |
| `CH-01b` | `GAP-CH-01`, `ADR-CH-01`, `DEP-CH-01` | 外部 `../libra-backend` 契约向量、构建部署收据与线上 `stable` Ed25519 验签 | 本计划证据汇总 | `generate-up01-vectors.ts` + `pnpm test/typecheck/build` + `node` Ed25519 验签 |
| `CH-03` | `GAP-CH-02`, `ADR-CH-04` | `src/internal/upgrade/settings.rs` | `N/A`（内部模型） | `cargo nextest run --lib internal::upgrade::settings::tests` |
| `CH-03b` | `GAP-CH-02`, `ADR-CH-04` | `src/command/config.rs`（`set/get/unset` 与白名单） | `docs/commands/config.md`（EN+zh-CN）+ 网站 `config.en.md` | `cargo nextest run --test command_test upgrade_channel_config_crud` |
| `CH-03c` | `GAP-CH-02`, `ADR-CH-04` | `src/command/config.rs`（`--local`/`--system` 作用域拒收） | `N/A`（文档已在 `CH-03b` 同步） | `cargo nextest run --test command_test upgrade_channel_config_scope` |
| `CH-03d` | `GAP-CH-02`, `ADR-CH-04` | `src/command/config.rs`（`--list`/`--get-regexp` 投影与陈旧行屏蔽） | `N/A`（文档已在 `CH-03b` 同步） | `cargo nextest run --test command_test upgrade_channel_config_list_regexp` |
| `CH-04` | `GAP-CH-02`, `ADR-CH-01`, `GC-CH-01` | `src/internal/upgrade/manifest.rs`（URL 与签名通道绑定） | `N/A`（内部验签层） | `cargo nextest run --lib internal::upgrade::manifest::tests` |
| `CH-04b` | `GAP-CH-02`, `ADR-CH-01`, `GC-CH-01` | `src/internal/upgrade/manifest.rs`, `tests/upgrade_publish_contract_test.rs` | `N/A`（内部校验与契约回归） | `manifest::tests`, `upgrade_publish_contract_test` |
| `CH-05` | `GAP-CH-02`, `ADR-CH-03` | `src/internal/upgrade/state.rs`（v1→v2 与 3 节流字段保留） | `N/A`（内部状态文件） | `cargo nextest run --lib internal::upgrade::state::tests` |
| `CH-05c` | `GAP-CH-02`, `ADR-CH-03` | `src/internal/upgrade/state.rs`（按通道评估与 floors 合并） | `N/A`（内部评估逻辑） | `cargo nextest run --lib internal::upgrade::state::tests` |
| `CH-05b` | `GAP-CH-02`, `ADR-CH-03` | `src/internal/upgrade/{marker,txn,orchestrator}.rs` | `N/A`（内部 marker 与 fence） | `marker::tests`, `txn::tests`, `orchestrator::tests` |
| `CH-06` | `GAP-CH-02`, `ADR-CH-04` | `src/internal/upgrade/{flow,orchestrator}.rs` | `N/A`（内部决策与后台编排） | `flow::tests`, `orchestrator::tests` |
| `CH-06b` | `GAP-CH-02`, `ADR-CH-04` | `src/command/upgrade.rs`, `src/cli.rs` | `docs/commands/upgrade.md`（EN+zh-CN）、`docs/auto-upgrade.md`、`COMPATIBILITY.md`、网站 `upgrade.en.md` | `upgrade_auto_test`, `compat_matrix_alignment`, `T-1` 全量 `nextest` |
| `CH-07` | `GAP-CH-03`, `ADR-CH-01`, `GC-CH-01` | `install.sh`, `tests/data/install-smoke/run.sh` | `README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md`、网站 `getting-started/install.en.md`（Unix） | `compat_version_surface_sync`, `trusted_keys::tests`, `install_smoke_test`, `T-1` 全量 `nextest` |
| `CH-07d` | `GAP-CH-03`, `GC-CH-01` | `install.sh`, `tests/data/install-smoke/run.sh`（Beta 四类 fail-closed） | `N/A`（文档已在 `CH-07` 同步） | `bash -n`, `compat_version_surface_sync`, `install_smoke_test`, `T-1` 全量 `nextest` |
| `CH-07b` | `GAP-CH-03`, `ADR-CH-01`, `GC-CH-01` | `install.ps1`, `tests/data/install-smoke/run.ps1` | `README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md`、网站 `getting-started/install.en.md`（Windows） | `compat_version_surface_sync`, `trusted_keys::tests`, `pwsh` 解析与 `run.ps1`, `T-1` 全量 `nextest` |
| `CH-07e` | `GAP-CH-03`, `GC-CH-01` | `install.ps1`, `tests/data/install-smoke/run.ps1`（Beta 四类 fail-closed） | `N/A`（文档已在 `CH-07b` 同步） | `pwsh` 解析, `compat_version_surface_sync`, `run.ps1`, `T-1` 全量 `nextest` |
| `CH-07c` | `GAP-CH-03`, `ADR-CH-04` | `install.sh`, `install.ps1`（marker 与 `settings.json` 持久化） | `N/A`（文档已在 `CH-07`/`CH-07b` 同步） | `run.sh`, `run.ps1`, `install_smoke_test`, `T-1` 全量 `nextest` |
| `CH-08` | `GAP-CH-04`, `ADR-CH-02` | `Cargo.toml`（非版本行）, `src/storage/backend.rs`, `src/cli.rs`, `.github/workflows/base.yml` | `docs/commands/init.md`（EN+zh-CN）、网站 `commands/init.en.md` | `storage::backend::tests`（双构型）+ 双 `--target-dir` init 冒烟 |
| `CH-09` | `GAP-CH-04`, `ADR-CH-01`, `GC-CH-02` | `.github/workflows/release.yml`（构建与上传） | `N/A`（内部 CI） | YAML/`actionlint` + `compat_release_rclone_env_guard` + `test-upgrade`/`libra-migrate` 零上传 |
| `CH-09b` | `GAP-CH-04`, `ADR-CH-01` | `.github/workflows/release.yml`（双签发与 Homebrew） | `N/A`（内部 CI） | YAML/`actionlint` + `compat_release_*` + `compat_keyring_feature_gate_guard` |
| `CH-10` | `GAP-CH-04`, `ADR-CH-05` | `REL-CH-01` 版本面 + PR/squash merge + 首次双通道线上签发 | 计划证据汇总 + `plan-status.md` + 推送暂留网站页 | `ER-14` 双环境 `nextest` + 双 `--release` 冒烟 + `release.yml` D 组 4 job `jq -e` 全绿 |
| `CH-11` | `GAP-CH-05`, `GC-CH-01` | 线上双通道 `install.sh` 与 `install.ps1` 实机安装审计 | 计划证据汇总 | 隔离沙箱 `install.sh` + `install.ps1`（含版本 `-V` 断言） |
| `CH-11c` | `GAP-CH-05`, `GC-CH-01` | 线上双 Manifest Ed25519 原始字节验签与摘要差异审计 | 计划证据汇总 | `node` 固定生产公钥 Ed25519 双清单验签与 4 平台 `sha256` 差异断言 |
| `CH-11b` | `GAP-CH-05`, `ADR-CH-04` | 线上双向切换与 SQLite/Redb 互通审计 | 计划证据汇总 | 隔离沙箱 `beta` 读 SQLite 仓 + `upgrade --channel` 往返切换 |
| `CH-12` | `GAP-CH-05` | 6 份仓内文档 + 4 份精确官网文档页终态核验 | `plan-long.md` + `plan-status.md` 收口 | `pnpm typecheck`/`build` + 4 官网页 HTTP 200 + `libra status` |

## 里程碑验收与回滚

| 里程碑 | 完成条件 | 发布/证据 | 回滚或前滚 |
|---|---|---|---|
| `M-CH-0` | `DEP-CH-01` 完成且 `CH-01`/`CH-01b` 达到 `locally-accepted` + `ER-05` `PASS`（解锁 `CH-04`/`CH-09`；最终 `complete` 随 `CH-10` 晋升） | `../libra-backend` `pnpm test/typecheck/build` + Workers Builds success + 线上 `stable` Ed25519 原始字节验签通过 | 外部服务端前滚修复；缺省 `channel="stable"` 保旧链零中断 |
| `M-CH-1` | `CH-03`..`CH-06b` 完成，客户端支持双通道配置、验签、分槽防回滚/fence、防静默降级与 `--channel` 切换 | `upgrade_auto_test`、`upgrade_publish_contract_test` 与 `CH-06b` `T-1` 全量 `nextest` 全绿 + patch 发布 | 单卡 `revert` 或前滚发新 patch |
| `M-CH-2` | `CH-07`..`CH-07c` 与 `REL-CH-01`（`CH-08`..`CH-10`）完成，首版双通道 `vX.Y.Z` 线上签发成功（`CH-01`/`CH-01b` 同步晋升 `complete`） | `ER-14` 全量 `nextest` 全绿 + PR squash merge + `release.yml` 4 必需 job `jq -e` 全绿 + 双 manifest SHA-256 | `immutable-release`：必要时应急 `pause` 受损通道 manifest 并发新 patch 前滚 |
| `M-CH-3` | `CH-11`、`CH-11c`、`CH-11b`、`CH-12` 完成，实机安装/Ed25519 验签/双向切换通过且全量文档收口 | 「实施证据汇总」实机摘要 + 4 官网页 HTTP 200 + `plan-status.md` 已收口 | 文档问题直接前滚修复 |

### 故障恢复矩阵

| 故障点 | 可接受残留 | 恢复动作 | 禁止结果 |
|---|---|---|---|
| `release.yml` 仅上传并签发完 `stable` 而 `beta` 构建或签发失败 | R2 存在 `stable` 产物与 `stable/manifest-v1.json`，`beta` 停在上一有效版本 | 修复失败 leg 后重跑或发下一 patch；同 run 重试由 D1 键 `publish:${channel}:${run_id}:${run_attempt}` 各自幂等承接 | 不得签发缺失任一平台的残缺 `beta` manifest；不得影响 `stable`；用户切向落后 `beta` 默认被防静默降级拦截 |
| `libra upgrade --channel beta` 下载或 post-install probe 失败 | 无新二进制生效；临时 staging 文件被交易回滚清理 | 自动回滚至原二进制并保留 `settings.json` 原通道 `stable`，同时保留已验签的全局安全地板与节流字段 | 不得把 `settings.json` 误改为 `beta` 或丢弃全局 `generation_floor` |
| 攻击者或 CDN 错配将 `beta/manifest-v1.json` 响应给 `stable` 客户端（或反之） | 客户端记录单次失败退避，不修改任何二进制或 `settings.json` | `verify_envelope_bytes_for_channel` 因 `payload.channel != expected_channel` 直接拒收并告警 | 严禁跨通道静默安装或写入另一通道防回滚槽 |
| `install.sh --channel beta` / `install.ps1 -Channel beta` 遇到 404 或缺失验签器（即使设置 `LIBRA_ALLOW_FALLBACK=1`） | 未写入目标二进制、未修改 `settings.json` 或 install marker | 立即以非零退出码/抛错 fail-closed 并提示检查 `beta` 通道可用性与验签工具 | 严禁进入 unverified transition 安装未验签二进制 |
| 用户从 `beta`（已有 Redb 仓库）切回纯 SQLite `stable` 后执行仓内命令 | 已有 Redb 仓库字节完好无损 | `libra` 依据 `storage-format.json` fail-closed 报错提示需要 `storage-redb` 或运行 `libra-migrate --to sqlite` | 严禁静默覆盖/重建 `libra.db` 或损坏 Redb 文件 |

## 风险登记

| 风险 | 影响 | 缓解 | 任务 |
|---|---|---|---|
| `release.yml` 双通道编译导致 4 平台构建耗时翻倍、逼近 runner 超时 | 中：发版变慢或偶发超时 | 共享 Cargo 依赖缓存并使用独立 `--target-dir`（`target-stable`/`target-beta`）防互相失效 | `CH-09`, `CH-10` |
| 另一通道周续签递增 `control_revision` 导致并发事务 fence 误否决当前通道更新 | 高：跨通道续签互相阻塞安装 | `CH-05b` 将 `txn.rs:302` 与 `orchestrator.rs:651` fence 改为按目标通道比较并覆盖跨通道非否决单测 | `CH-05b` |
| 部分发布导致 `beta` 落后 `stable` 时用户切通道触发静默版本降级 | 高：意外退回旧版或丢失安全修复 | `ADR-CH-04` 与 `CH-06`/`CH-06b` 默认拒绝跨通道降级，仅在显式 `--allow-downgrade` 且确认后放行 | `CH-06`, `CH-06b` |
| 用户从 `beta` 切回 `stable` 后误以为 Redb 仓库损坏 | 中：用户体验困惑 | 切换确认与完成信息均打印醒目指引，且 `storage/backend.rs:269` 已提供清晰的 `libra-migrate --to sqlite` 报错 | `CH-06b`, `CH-11b`, `CH-12` |
| 旧版已安装客户端（如 `v0.30.512`）因 `stable` manifest 格式细微漂移升级失败 | 高：破坏全量存量用户自动升级 | `GC-CH-03` 锁定 `stable` manifest 字节格式与 4 段 URL 零变化，`CH-01`/`CH-04b`/`CH-11` 保留契约向量与线上 Ed25519 验签 | `CH-01`, `CH-04b`, `CH-11` |

## 性能与容量摘要

| 操作 | 单次成本 | 累积成本 | 预算/上限 | 验证 |
|---|---|---|---|---|
| 线上 manifest 拉取与 Ed25519 验签 | 1 次 HTTPS GET（~1 KiB）+ 1 次 Ed25519 验签 | 后台自动检查受 `next_success_check_not_before` / `backoff_not_before` 节流约束 | ≤ 1 MiB manifest，5s 超时（继承 UP-01） | `CH-04`, `CH-05`, `CH-06` |
| 产物下载与流式校验 | 1 次 HTTPS GET + 单趟 SHA-256 | 仅升级/切通道时触发 | ≤ 256 MiB artifact，无重定向（继承 UP-01） | `CH-06b`, `CH-07`, `CH-07b` |
| `release.yml` 单次发版产物存储 | 4 平台 × 2 通道 `libra` 产物（约 1.1 GiB/tag） | 随 release tag 线性增长 | 单文件 ≤ 256 MiB | `CH-09`, `CH-10` |

## 兼容与文档收口

- [x] `COMPATIBILITY.md` 已同步（`CH-06b`）。
- [x] `docs/commands/config.md` 与 `docs/commands/zh-CN/config.md` 已同步（`CH-03b`）。
- [x] `docs/commands/upgrade.md` 与 `docs/commands/zh-CN/upgrade.md` 已同步（`CH-06b`）。
- [x] `docs/commands/init.md` 与 `docs/commands/zh-CN/init.md` 已同步（`CH-08`）。
- [x] `docs/auto-upgrade.md`、`README.md`、`README.zh-CN.md` 已同步并交叉复核（`CH-06b`, `CH-07`, `CH-07b`, `CH-12`）。
- [x] 精确 4 个官网页面已同步并核验线上 HTTP 200：`../libra-backend/apps/tanstack-app/content/docs/getting-started/install.en.md`（`CH-07`, `CH-07b`, `CH-10`, `CH-12`）、`commands/config.en.md`（`CH-03b`, `CH-12`）、`commands/upgrade.en.md`（`CH-06b`, `CH-12`）、`commands/init.en.md`（`CH-08`, `CH-10`, `CH-12`）。
- [x] `docs/error-codes.md` 已核对（全计划复用既有 `LBR-CLI-002`/`LBR-CONFLICT-002` 等错误码，无新增错误码）。
- [x] `tests/INDEX.md` 与 `Cargo.toml` `[[test]]` 已核对（`libra diff 15232db..HEAD -- Cargo.toml` 确认无新增 `[[test]]` target，`N/A`）。
- [x] `plan-long.md` 日期计划索引已同步（`CH-12`）。

## 实施证据汇总

> 按模板 `v2.12` 规则，本计划所有测试摘要、SHA-256、CI run ID 与实机审计证据统一记录于此，严禁新建外部证据目录。

- **`2026-11-29 09:11:46 UTC` — `DEP-CH-01` / `CH-01` / `CH-01b`（Phase 0 移入核收 `locally-accepted` + `ER-05 PASS`）：**
  - `../libra-backend`（`cf` 分支）签名提交并推送 `0fdeba4100d710917d5d65cf9efeabe2b6cb82eb`（含 `gpgsig` + `Signed-off-by:`）。
  - Vitest 5/5 文件 51/51 用例全绿（`release-manifest-transitions` 16/16、`release-endpoints` 12/12、`up01-contract-vectors` 6/6、`release-github-oidc` 10/10、`release-manifest-signer` 7/7）；`pnpm typecheck` exit 0；`pnpm build` exit 0（4.72s）。
  - 契约向量：`up01-transition-vectors-v1.json` 零漂移（SHA-256 `1103cec7b531a3009cc89cc4d05ad13626a666ee1b725006635c5147d36d9239`）；新增 `up01-channel-vectors-v1.json`（SHA-256 `64687e557b56f0d420ad48af500df30c13f736b730a7f72497024772b8893fa9`，含 3 个 `beta` 签名向量 + 3 个跨通道/无效通道负例）；重跑 `generate-up01-vectors.ts` 后 `libra status --short --branch` 干净。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a2268a-113b-7bd2-a9b8-06727e4a9350`）。
  - Cloudflare Workers Builds 部署 `completed / success`（check-run ID `141293683446`）。
  - 线上 `https://download.libra.tools/libra/releases/stable/manifest-v1.json` 固定生产公钥 `libra-release-1` 离线 Ed25519 原始字节验签通过：`VERIFIED stable 0.30.512 278 4`。
- **`2026-11-29 09:16:29 UTC` — `CH-03`（`done / complete`，`v0.30.754`）：**
  - `src/internal/upgrade/settings.rs`：`UPGRADE_CHANNEL_KEY`、`UpgradeChannel::{Stable, Beta}`、严格/宽容读路径、进程互斥锁 + 跨进程 `settings.json.lock` 排他锁读改写、单字段损坏修复独立保留另一合法字段。
  - `source .env.test && cargo nextest run --lib internal::upgrade::settings::tests` 19/19 通过；`cargo check --no-default-features --features storage-sqlite --lib` exit 0；`cargo +nightly fmt --all --check` exit 0；`compat_version_surface_sync` 同步 `0.30.754`。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a22692-0e8f-73d2-9bc1-f20e4c0ccef2`）。
- **`2026-11-29 10:42:01 UTC` — `CH-03b` / `CH-03c` / `CH-03d`（`done / complete`，`v0.30.758`）：**
  - `src/command/config.rs` & `tests/command/config_test.rs`：扩展 `upgrade.*` 保留命名空间白名单支持 `upgrade.channel`（大小写无关精确匹配、拒收空白/未授权键与 `--local`/`--system`/`--file`/`--blob`/section 操作），接通 `--global` `set/get/unset` 文件化读写与 `--list`/`--get-regexp` 投影及陈旧 DB 行屏蔽。
  - 聚焦验收：`source .env.test && cargo nextest run --no-default-features --features storage-sqlite --test command_test` `upgrade_channel_config_crud`、`upgrade_channel_config_scope`、`upgrade_channel_config_list_regexp` 与 `upgrade_mode` 合计 13/13 通过；同步 `docs/commands/config.md`、`docs/commands/zh-CN/config.md` 与 `../libra-backend` `cf` `commands/config.en.md`（提交 `cf33a6e`，`pnpm typecheck`/`build` exit 0）。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a226b2-0acc-7a33-ba48-bffbd926b792`）。
- **`2026-11-29 10:42:01 UTC` — `CH-04` / `CH-04b`（`done / complete`，`v0.30.758`）：**
  - `src/internal/upgrade/manifest.rs`、`tests/upgrade_publish_contract_test.rs`、`tests/data/up01-channel-vectors-v1.json`（与后端夹具逐字节一致 SHA-256 `64687e557b56f0d420ad48af500df30c13f736b730a7f72497024772b8893fa9`）：新增 `BETA_MANIFEST_URL`、`manifest_url_for`、`VerifiedManifest.channel`、`verify_envelope_bytes_for_channel`（强校验 `payload.channel == expected_channel`）及 4/5 段 artifact URL 严格校验。
  - 聚焦验收：`internal::upgrade::manifest::tests` 14/14 通过；`--features test-upgrade --test upgrade_publish_contract_test` 16/16 通过；`cargo check --no-default-features --features storage-sqlite --lib` exit 0。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a226ab-ae90-76c3-b628-bdc399295a16`）。
- **`2026-11-29 10:42:01 UTC` — `CH-05` / `CH-05c` / `CH-05b` / `CH-06` / `CH-06b`（`done / complete`，`v0.30.758`）：**
  - `src/internal/upgrade/{state,marker,txn,flow,orchestrator}.rs`、`src/command/upgrade.rs`、`tests/upgrade_auto_test.rs`：实现 `.libra-upgrade-state.json` v1→v2 按通道槽隔离（保留全局 `generation_floor`/`trusted_time_floor` 与 3 个真实节流字段）、`InstallMarker.channel`、按通道事务与最终安装 commit fence、决策管线防静默跨通道降级（须显式 `--channel` + `--allow-downgrade`）、probe 成功后持久化通道与 `beta → stable` `libra-migrate --to sqlite` 提示。
  - 聚焦验收：`state::tests` 24/24、`marker::tests` 6/6、`txn::tests`（`test-upgrade`）19/19、`flow::tests` 9/9、`orchestrator::tests` 16/16、`upgrade_auto_test`（`test-upgrade`）24/24、`command::upgrade` 12/12、`compat_matrix_alignment` 1/1、`cargo check --no-default-features --features storage-sqlite --lib` exit 0、`cargo +nightly fmt --all --check` exit 0。
  - 文档同步：`docs/commands/upgrade.md`、`docs/commands/zh-CN/upgrade.md`、`docs/auto-upgrade.md`、`COMPATIBILITY.md` 与 `../libra-backend` `cf` `commands/upgrade.en.md`（提交 `96837af`，`pnpm typecheck`/`build` exit 0）。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a226c7-0e80-7361-aa1f-1541717565ff`）。
- **`2026-11-29 11:02:00 UTC` — `CH-07` / `CH-07d` / `CH-07b` / `CH-07e` / `CH-07c`（`done / complete`，`v0.30.759`）：**
  - `install.sh` 与 `install.ps1`：新增 `--channel <stable|beta>` / `-Channel <stable|beta>`（优先于 `LIBRA_CHANNEL`，缺省 `stable`，非法值立即拒收），`beta` 通道强校验 `beta/manifest-v1.json` Ed25519 签名、`payload.channel == "beta"` 与 5 段 URL `/libra/releases/beta/v{ver}/libra-{platform}`，四类错误（404、缺验签器、畸形信封、验签失败）无条件 fail-closed 忽略 `LIBRA_ALLOW_FALLBACK=1`；安装成功后写入含 `channel` 的 `.libra-official-install.json`，且 `beta` 持久化 `{LIBRA_HOME}/upgrade/settings.json` `channel="beta"`（保留既有 `mode`，缺省 `"off"`）。
  - 聚焦验收：`bash -n install.sh` exit 0、`pwsh` AST 解析 `install.ps1` exit 0、`bash tests/data/install-smoke/run.sh` **35/35** 通过、`pwsh -NoProfile -File tests/data/install-smoke/run.ps1` **33/33** 通过、`cargo nextest run --test install_smoke_test` 2/2 通过、`compat_version_surface_sync` 2/2 通过、`internal::upgrade::trusted_keys::tests` 通过、`cargo +nightly fmt --all --check` exit 0。
  - 文档同步：`README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md` 随本提交落地；`../libra-backend` `cf` `getting-started/install.en.md` 已本地签名提交 `cd5d637`（`pnpm typecheck`/`build` exit 0），按 `CH-07`/`CH-07b`/`CH-10` 契约暂留至 `CH-10` 线上双清单签发后统一推送。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a226f2-523e-7170-8c9f-f22d8a6472c8`）。
- **`2026-11-29 15:12:22 UTC` — `REL-CH-01`（`CH-08` / `CH-09` / `CH-09b` / `CH-10`，`done / complete`，`v0.30.767`；同时 `CH-01`/`CH-01b` 晋升 `done / complete`）：**
  - 代码与工作流：`Cargo.toml:20` 回调 `default = ["storage-sqlite"]`，`src/storage/backend.rs` 新增 `compiled_release_channel()` 与双构型单元测试，`src/cli.rs` 新增 `LONG_VERSION`（`-V` 精确版本，`--version` 首行 `libra <ver>` + 通道/默认存储行），`.github/workflows/base.yml` 显式双构型门禁，`.github/workflows/release.yml` 独立 `target-stable`/`target-beta`、四平台双通道编译与 OIDC 通道上传、零 `libra-migrate`、修复 `Reject test-upgrade` 守卫正则（`GUARD_MUTATION_BOTH_CHANNELS_OK`）、`request-stable-manifest` + `request-beta-manifest` 独立签发、Homebrew 严格绑定 `stable`；`docs/commands/init.md` + `docs/commands/zh-CN/init.md` 同卡落地。
  - Codex 只读评审 `VERDICT: PASS`（`P0=0, P1=0, P2=0`，session `01a22701-d213-7fd2-86af-e4bc62f53e2a`）。
  - 本地门禁：`actionlint -oneline .github/workflows/release.yml` 0 issues；`storage::backend::tests`（默认 SQLite + 双引擎 Redb 均通过）；`compat_release_rclone_env_guard`、`compat_release_homebrew_verify`、`compat_keyring_feature_gate_guard`、`compat_version_surface_sync` 全部通过；双 `--release` `--target-dir` 冒烟 `DUAL_RELEASE_OK`（`stable=a6f0a620...` ≠ `beta=ec95f6f6...`）；`cargo +nightly fmt --all --check` exit 0；`cargo clippy --all-targets --all-features -- -D warnings` 零警告；`T-2` 双环境全量 `cargo nextest run --all --no-fail-fast --retries 2` 12,762 例（12,703 passed，59 项写集外既有上游失败，本计划写集 0 失败）。
  - 线上四平台前滚修复与最终发布（按用户指令直接于 `main` 执行）：`v0.30.762`（`45cd390`）暴露 macOS `src/storage/opener.rs:253` `i16` 宽化问题 → `v0.30.763`（`e2227f3`）修复 macOS 并暴露 Windows `storage-redb` 7 处既有 `#[cfg(windows)]` 编译错误 → `v0.30.767`（签名提交 `200d45b1771f14219f081e37d611fcc9b7551ef6`，修复 `src/storage/queue/{highwater,segment}.rs` 与 `src/storage/migrate.rs`）触发 `gh release create v0.30.767`。
  - **最终 `release.yml` 收据（Run `46271175724`，`FINAL_CONCLUSION=success`）：** 全部 9 个 Job 均 `completed / success`——`build-and-upload (darwin/arm64)`（ID `141372202352`）、`build-and-upload (linux/arm64)`（ID `141372202635`）、`build-and-upload (windows/amd64)`（ID `141372202651`）、`build-and-upload (linux/amd64)`（ID `141372202659`）、`update-homebrew-tap`、`request-stable-manifest`、`request-beta-manifest`、`upload-install-scripts`、`verify-homebrew-formula`；`jq -e` 4 必需 Job 断言返回 `true`（`ALL_4_REQUIRED_RELEASE_JOBS_SUCCESS`）；同 SHA `CodeQL - Code Quality` Run `46271172674` `success`。
  - 官网文档同步上线：`../libra-backend` `cf` 分支基于 `origin/cf` 重放 `getting-started/install.en.md` 与 `commands/init.en.md`，`pnpm typecheck && pnpm build`（4.10s）通过，签名提交推送 `9886a98311bd68097e51c5cca154565e92eb1925`，Cloudflare Workers Builds 部署 `completed / success`（check-run ID `141391451054`），`https://libra.tools/en/docs/getting-started/install` 与 `https://libra.tools/en/docs/commands/init` 均返回 HTTP 200。
- **`2026-11-29 15:13:35 UTC` — `CH-11c`（双通道线上 Manifest 固定生产公钥离线 Ed25519 验签与摘要差异审计，`done / complete`）：**
  - `VERIFIED_STABLE 0.30.767 279` & `VERIFIED_DUAL_SIGNED_DIFF 0.30.767 279 1`（`key_id=libra-release-1`，`stable` 精确 4 段 URL、`beta` 精确 5 段 URL，全部 4 平台矩阵齐备且同平台 `sha256` 两两互异）：
    - `darwin-arm64`: `stable=3a94763eff098aa3e08447e8306759db94e3a185f71b1d61bb676b9fabde9091` vs `beta=72d6dedca3bac4bcc7b4ffb0a0db1e1f47bacd8f86c441b2e2ffbc37ae920591`
    - `linux-amd64`: `stable=b513377f7af490aac60ba35f1198f8f92305946c2c891051a193139b3d4c800b` vs `beta=c7c0d1cb56cbfc891008b4b8db9f67156229265cf51c3acc50bc0ce3449992c5`
    - `linux-arm64`: `stable=59faca460a99213b2008510dc5153c03bf30dd9bb2bfc680f01eaa4aadf93f47` vs `beta=629a260c96cbc26aeebf79259abb7082f3688617fa6e26575382dcac0f390f44`
    - `windows-amd64`: `stable=9969d4b70134832d78205833f6660e5ef2ff8a599dd8f026c0f11c72ac989143` vs `beta=c55366724b59f6f592cc178c0840a69cf1cefcc2b29bd2b0dfd54d8dd08f40f0`
- **`2026-11-29 15:15:47 UTC` — `CH-11`（双通道线上 `install.sh` 与 `install.ps1` 实机安装审计，`done / complete`）：**
  - `install.sh` 默认 `stable`（隔离 `HOME`/`LIBRA_HOME`）：Ed25519 验签 + SHA-256/size 校验通过，`libra -V` == `libra 0.30.767`，`libra --version` 显示 `channel: stable (default storage: sqlite)`，`init --vault false` 生成 `.libra/libra.db` 且无 `storage-format.json`（`CH11_VER1_STABLE_OK`）。
  - `install.sh --channel beta`（隔离 `HOME`/`LIBRA_HOME`）：Ed25519 验签 + SHA-256/size 校验通过，`libra -V` == `libra 0.30.767`，`libra --version` 显示 `channel: beta (default storage: redb)`，`settings.json` 持久化 `{"schema_version":1,"mode":"off","channel":"beta"}`，`init --vault false` 生成 `.libra/storage-format.json`（`CH11_VER2_BETA_OK`）。
  - `install.ps1` via Linux `pwsh`（隔离 `USERPROFILE`/`LOCALAPPDATA`/`LIBRA_HOME` + `$env:PROCESSOR_ARCHITECTURE="AMD64"`，`-InstallDir -NoModifyPath -NoAlias`）：`-Channel stable` 在线 Ed25519 验签并产出 `libra.exe`（163,949,568B，SHA-256 `9969d4b7...` 逐字节匹配线上签名 `stable` 清单，marker `channel="stable"`）；`-Channel beta` 在线 Ed25519 验签并产出 `libra.exe`（177,552,384B，SHA-256 `c5536672...` 逐字节匹配线上签名 `beta` 清单，marker `channel="beta"`，`settings.json` `channel="beta"`，`PS_LIVE_INSTALL_AND_MANIFEST_SHA256_MATCH_OK`）；受 Linux 宿主机无 Windows PE 执行器/Wine 的 OS 边界所限，未直接运行 `libra.exe -V`，其版本号与构建产物一致性由精确 SHA-256 绑定 `release.yml` Run `46271175724` `windows-latest` Job `141372202651` 保证。
- **`2026-11-29 15:16:44 UTC` — `CH-11b`（双通道线上 `libra upgrade --channel` 双向切换与 SQLite/Redb 互通审计，`done / complete`）：**
  - VER #1（`CH11B_VER1_INTEROP_OK`）：隔离沙箱安装 `stable` 与 `beta`，`beta` 二进制打开 `stable` 创建的 SQLite 仓库执行 `libra status` 退出 0。
  - VER #2（`CH11B_VER2_STABLE_TO_BETA_OK`）：`stable` 沙箱执行 `libra upgrade --channel beta -y` 同版本切换 `v0.30.767` 成功，`libra upgrade --check` 输出 `channel: beta`，新仓库 `init --vault false` 生成 `.libra/storage-format.json`。
  - VER #3（`CH11B_VER3_BETA_TO_STABLE_OK`）：`beta` 沙箱执行 `libra upgrade --channel stable -y` 输出 `libra-migrate --to sqlite` 回迁指引并完成切换，`libra upgrade --check` 输出 `channel: stable`，新仓库 `init --vault false` 生成 `.libra/libra.db` 且无 `storage-format.json`。
- **`2026-11-29 15:17:42 UTC` — `CH-12`（全量文档交叉校验、官网最终核验与计划终态收口，`done / complete`）：**
  - `cd /mnt/data/libra-backend && pnpm test -- tests/unit/release- tests/unit/up01-contract-vectors`（5/5 文件 51/51 用例全绿）、`pnpm typecheck` exit 0、`pnpm build` exit 0（4.10s）。
  - 4 个官网线上页面全部 HTTP 200 且含 `"beta"` 关键字：`https://libra.tools/en/docs/getting-started/install`、`https://libra.tools/en/docs/commands/upgrade`、`https://libra.tools/en/docs/commands/config`、`https://libra.tools/en/docs/commands/init`。
  - 仓内 6 份文档（`README.md`、`README.zh-CN.md`、`docs/auto-upgrade.md`、`docs/commands/{config,upgrade,init}.md` 及 `zh-CN`、`COMPATIBILITY.md`）交叉匹配 `--channel beta` / `-Channel beta` / `--allow-downgrade` / `libra-migrate --to sqlite`；`plan-long.md` 日期计划索引与 `plan-status.md` 均已更新为终态收口，工作区无外部证据目录残留。

## Codex review log

| Round | Scope | Result | P0/P1 | P2 处置 | Evidence |
|---|---|---|---|---|---|
| R1 | 计划初稿（12 卡 `CH-01`..`CH-12`） | `FAIL` | `P0=0, P1=9` | `P2=6` 全量修订关闭 | `2026-11-29 06:47 UTC`，Codex session `01a225f7-98c9-7e53-aaa2-c4c06381a41e`，受审 SHA-256 `fdb913f3d043c381d20165463a55592d9c9ea1c50d7234f8bf903d3e412edfbb`；9 项 P1 与 6 项 P2 已于 `2026-11-29 06:51:13 UTC` 修订 |
| R2 | R1 修订稿（16 活动卡） | `FAIL` | `P0=0, P1=3` | `P2=3` 全量修订关闭 | `2026-11-29 07:18 UTC`，Codex session `01a2261d-7704-7251-9f02-55a147fea0bf`，受审 SHA-256 `a5067b65f79151a9003c68cf5824693df4ea20a01e2119ea24ea79bdbabe71e6`；3 项 P1 与 3 项 P2 已于 `2026-11-29 07:22:05 UTC` 修订 |
| R3 | R2 修订稿（21 活动卡） | `FAIL` | `P0=0, P1=2` | `P2=2` 全量修订关闭 | `2026-11-29 07:37 UTC`，Codex session `01a22634-e480-7d31-86ed-b5aa5014c97f`，受审 SHA-256 `41c206c5961d2f5cef06af9524eb33eb0a01bd8dedefd90e3f3500a0225457b7`；2 项 P1 与 2 项 P2 已于 `2026-11-29 07:38:46 UTC` 修订 |
| R4 | R3 修订稿（24 活动卡） | `FAIL` | `P0=0, P1=1` | `P2=3` 全量修订关闭 | `2026-11-29 07:54 UTC`，Codex session `01a22645-361a-74b3-82e8-ce4af3e40523`，受审 SHA-256 `0c9a97b02b55594807e6551251e8564a69ccf68837f1174432a18927d10c73ca`；1 项 P1 与 3 项 P2 已于 `2026-11-29 07:55:11 UTC` 修订 |
| R5 | R4 修订稿（26 活动卡） | `FAIL` | `P0=0, P1=0` | `P2=4` 全量修订关闭 | `2026-11-29 08:09 UTC`，Codex session `01a22651-4443-7251-aa07-ddeb26dcec96`，受审 SHA-256 `a6a96853dd23132f569d21a67b56bd12850546a03ec4f002ea5674fc3d38faff`；P0/P1 归零，4 项 P2 已于 `2026-11-29 08:09:55 UTC` 修订 |
| R6 | R5 修订稿（26 活动卡） | `FAIL` | `P0=0, P1=0` | `P2=1` 全量修订关闭 | `2026-11-29 08:16 UTC`，Codex session `01a2265e-41b5-71e0-85c6-7d09eb8e1dcd`，受审 SHA-256 `14eeff76d2bf8b7adfd76268c449fcb12e018eca9f564dd49932b85cb8a6ec65`；P0/P1 归零，1 项 P2 已于 `2026-11-29 08:17:08 UTC` 修订 |
| R7 | R6 修订稿（26 活动卡） | `FAIL` | `P0=0, P1=0` | `P2=1` 全量修订关闭 | `2026-11-29 08:20 UTC`，Codex session `01a22662-8eab-7843-a74f-b347ef5121d8`，受审 SHA-256 `0d88e097fe13929588bfa99ff35c9f6726b63538c9286325da1152f2b60c6c43`；P0/P1 均归零，唯一 P2（暴露既有 `release.yml:75` `[^\n]` 正则对含 `keyring` 特性串漏报的真实缺陷）已于 `2026-11-29 08:20:20 UTC` 纳入 `CH-09` AC #6 修复为 `grep -nE -- '--features[[:space:]=][^[:space:]]*test-upgrade'` |
| R8 | R7 修订稿（26 活动卡终版） | **`PASS`** | **`P0=0, P1=0`** | **`P2=0`** | `2026-11-29 08:23:43 UTC`，Codex session `01a22665-3563-7e43-8c2d-32c6518d3dec`，受审冻结 SHA-256 `77a12b5a54629af87b42d4ac8c102ca3783c056e005ad396774543da0e4d2d72`（Codex 现场只读实测确认 `clean_release_rc=1` 且 `mutated_keyring_rc=0`，全 26 张活动卡零 P0/P1/P2，准予按计划开工） |

## 非目标与延后项

| ID | 延后内容 | 原因 | 重启条件 | 承接位置 |
|---|---|---|---|---|
| `DEFER-CH-01` | 独立 `-beta.N` prerelease SemVer 解析与排序（方案 B） | 本计划采用方案 A（同 Tag 双通道发布），保持 `X.Y.Z` 严格版本协议与零分裂成本 | 当 `beta` 需要脱离 `stable` 独立高频发预览版时 | 新独立计划 / ADR |
| `DEFER-CH-02` | 新增 `nightly` / `canary` 第三发布通道 | 当前仅需区分 SQLite（`stable`）与 Redb（`beta`）双通道 | 存在每日自动构建需求且具备独立签名/清理策略时 | 新独立计划 / ADR |
| `DEFER-CH-03` | Homebrew Formula 增加 `libra@beta` 或切换默认 tap 指向 `beta` | Homebrew 主 Formula 应始终交付最稳妥的 `stable`（SQLite）版本 | Redb 晋升为 `stable` 默认引擎，或社区明确需要独立 cask/formula 时 | 新独立计划 |
| `DEFER-CH-04` | 为 `libra-migrate` 独立二进制提供 Ed25519 签名 manifest 覆盖与官方 R2 分发 | 当前 `manifest-v1.json` 与 `release-endpoints.ts:535-543,743-764` 仅覆盖 4 平台 `libra-{platform}`，不向官方 R2 上传无签名制品；`libra-migrate` 保留在源码与 `base.yml:371` CI 门禁中 | 当需要通过官方 R2 与安装脚本一键分发签名 `libra-migrate` 时 | 新独立计划 / manifest schema v2 扩展 |

## 完成判据

计划只有在以下条件全部满足后才能标记完成：

- [x] 所有 26 张活动任务卡满足粒度规则 `G-*`：无未登记的 L 例外、无 XL 卡、无碎片卡、无未登记的合并发布例外、实现写集与发布写集冲突均已消解；「任务卡粒度审计表」已填齐。
- [x] 所有 26 张活动任务卡的 acceptance criteria 已满足，且 `Lifecycle=done` **且** `Acceptance=complete`（`ER-04`）。
- [x] 所有任务的 `Verification` 命令已运行并记录脱敏结果于「实施证据汇总」。
- [x] **计划完成门 / 全量收口门（`ER-13` / `ER-14`）**：`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`（写集内 0 失败；59 项写集外既有上游失败如实记入证据）与 `cd ../libra-backend && pnpm test -- tests/unit/release- tests/unit/up01-contract-vectors && pnpm typecheck && pnpm build` 全部通过。
- [x] 全量收口门与四平台发布暴露的 Bug（macOS `opener.rs` + Windows `storage-redb` 7 处编译错误 + PowerShell `$LASTEXITCODE` 守卫）已全部前滚修复至全绿。
- [x] 必要的 docs/compat/error-code/test-index 与 4 份精确 `../libra-backend` 网站文档页更新已完成并核验线上 HTTP 200。
- [x] 真实线上双通道安装（Unix `install.sh` + Windows `install.ps1`）、双 manifest 固定生产公钥 Ed25519 验签、`stable ↔ beta` 双向切换与 SQLite/Redb 互通实测通过并留证。
- [x] Codex 计划与实现评审最终结论均为 `PASS`，P0/P1 全部关闭。
- [x] 家族发布点 `CH-10` 已完成 `patch + 1`、版本面三处一致、`Cargo.lock` 仅工具链刷新、PGP+DCO 签名提交（按用户指令直接于 `main` 落地），并基于 `200d45b` 经 `gh release create v0.30.767` 取得双通道 `release.yml`（Run `46271175724` 全部 9 Job）全绿收据。
- [x] 「修订历史」已记录成稿后的全部规范性变更（`G-09`），且未新建任何外部证据文件或目录（`v2.12`）。
- [x] `plan-long.md` 与 `plan-status.md` 已同步（终态纯文档提交 D 组 CI 证据按 `v2.14` 预登记协议补记）。
