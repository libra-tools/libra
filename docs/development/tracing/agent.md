# `libra agent` 开发设计

> **Coverage-v2 source version:** The coverage-v2 descriptions below refer to the Libra 0.30.50 source line and later compatible versions. This is not a stable-release announcement; check the [official releases](https://github.com/libra-tools/libra/releases) and `libra --version` for installed support. Other sections retain their own version requirements. Coverage-v2 does not prove native origin or authorize native reasoning artifacts.

> **现行边界（2026-09-20 起）：** 本文保留 AG 系列实施时的设计与历史对比；其中关于内部 `libra code` AgentRuntime、Web Code UI、MCP/control 和 mutating fix bridge 的现在时叙述均是拆除前的历史状态，不能作为当前可用命令或执行路径。当前只保留外部 Agent 捕获与 `refs/libra/traces`；命令以 [`agent.md`](../../commands/agent.md)、移除范围以 [`plan-20260920.md`](../plan/plan-20260920.md) 为准。

> **B3-10:** repository commit references are Libra tagged `repo-commit:<kind>:<kind-native hex>` (stored on `ai_index_task_run.base_commit_ref`); agent-bridge/traces/checkpoint OID parsers accept tagged or bare kind-native hex under the repository kind. git-internal `IntegrityHash` stays SHA-256-only.


> 本文件是 `libra agent`（外部 Agent 捕获子系统）的**公共 CLI/行为事实源**，已从 [`docs/development/internal/code-agent-runtime.md`](../internal/code-agent-runtime.md) 拆入 external-agent 捕获需要的 entireio/cli 对齐契约、AG-16~AG-24a 任务卡、E1–E10 wire contract、checkpoint/export、review/investigate 与验收命令。`docs/development/internal/code-agent-runtime.md` 继续负责内部 AgentRuntime、Web-only 迁移、MCP/control-plane 边界和 Gate 8 的总览追踪；两份文档任一处修改 public surface、E 契约、AG-16~AG-24a 或有意差异时，必须同一 PR 同步。

> **术语与特性边界澄清**：本文档中的 "SubagentStart / SubagentEnd" 与 checkpoint `scope = 'subagent'` 专指**被观测的外部 Agent**（Claude Code 等）在其 transcript 中产生的子代理事件，由 `libra agent` 捕获。**与此正交**的是 Cargo feature `subagent-scaffold`（CEX-S2-10，Step 2 子代理契约 schema-only 脚手架），它用于 `src/internal/ai/agent/`、`goal/` 等内部 AgentRuntime 的子代理合约定义，当前受 CP-4 gate 保护。Cargo.toml 中的注释引用本文档 "Step 2 audit closure" 应理解为外部捕获计划为整体子代理事件面提供上下文；内部 scaffold 的实际实现与审计位于内部 AI 模块与 `docs/development/internal/code-agent-runtime.md`。新增/修改任一 "subagent" 语义时，必须同步更新 Cargo 注释与两份文档。

## Claude Code hook registry (CC-01)

Claude hook classification lives in one registry (`providers/claude/events.rs`). The parser does not copy that taxonomy. Control-sensitive `WorktreeCreate`, `WorktreeRemove`, and `PreModelSwitch` are known and are not on the current observe ingress. Deprecated aliases `SessionStop`, `ModelUpdate`, and `Compaction` still parse and are not installable. Unknown events and unknown fields are partial without a payload diagnostic. The installer writes every safely installable event. `SessionEnd` omits the host timeout. `FileChanged` omits the matcher and does not emit `watchPaths`. `agent doctor` lists each known event as installable or excluded. `agent hooks claude-code observe` uses that registry and the existing capture coordinator, prints nothing, and exits 0 on controllable success or failure. MessageDisplay stops after 128 batches per session, counted in `metadata_kv` scope `agent_display_batch_count` across hook processes; a dropped batch logs `display_batch_dropped` and reserves no catalog revision. Live capture and import both call `normalize_claude_transcript`. A non-empty decoded `thinking` string is kept as readable reasoning. `thinking.signature` and `redacted_thinking.data` stay on the ordinary transcript bytes and are Unproven without native proof. An empty shell is not data-obtained. Metadata and redaction reports omit the thinking text. Authorized checkpoint show and ordinary export return the redacted thinking text and signature. List and graph do not. Live capture, import, and snapshot recovery read those attached fields from the original JSONL, with provider, session, turn, record, and content index. A duplicate key rejects that record and leaves retained bytes in place. A mismatched session file is not associated. Ordinary retention does not create a native artifact. An explicit `libra agent doctor --repair` appends one coverage revision for an authorized legacy Claude checkpoint. The revision key binds that checkpoint and the ordinary transcript content. Repeating the repair with the same content leaves the revision and the stored objects in place. Erase and the cloud mirror keep that replacement together with the old checkpoint reference, and a tombstone blocks revival.

## 捕获概念结构图（Session / turn / checkpoint / transcript）

下图说明外部 Agent 捕获各概念之间的关联：生命周期事件如何驱动写入、`agent_session` 与 `agent_checkpoint` 的从属关系、checkpoint 如何落到 `refs/libra/traces` 上的 commit/tree/blob，以及 transcript 快照、usage、辅助日志和 cloud 可见性的位置。事实源：schema `sql/migrations/2026050303_agent_capture.sql`、写入器 `src/internal/ai/capture/live_pipeline.rs`（`ingest_agent_traces_payload_with_scope`）与 `src/internal/ai/capture/live_checkpoint.rs`（`write_committed_checkpoint`），hook 入口 `src/internal/ai/hooks/runtime.rs`。

```mermaid
flowchart TD
    subgraph LE["生命周期事件 LifecycleEvent（hook / RPC 归一化）"]
        SS["SessionStart"]
        TS["TurnStart（UserPromptSubmit）"]
        TE["TurnEnd（Stop）"]
        SE["SessionEnd"]
        TU["ToolUse"]
        SAE["SubagentStart / SubagentEnd"]
    end

    subgraph CAT["SQLite 捕获目录（raw SQL，无 SeaORM entity）"]
        SESS["agent_session<br/>session_id 主键<br/>state: active / stopped / condensed ...<br/>working_dir、metadata_json、redaction_report"]
        CKPT["agent_checkpoint<br/>checkpoint_id 主键<br/>session_id 外键（ON DELETE CASCADE）<br/>parent_checkpoint_id 链<br/>scope: temporary / committed / subagent<br/>tree_oid、traces_commit"]
        USAGE["agent_usage_stats<br/>token / cost 聚合"]
    end

    subgraph OBJ["Libra 对象存储 · refs/libra/traces"]
        COMMIT["checkpoint commit<br/>（refs/libra/traces 链）"]
        TREE["tree"]
        META["metadata.json blob"]
        TXN["redacted transcript blob<br/>（该时刻 agent 完整磁盘 transcript 快照）"]
    end

    AUX[".libra/sessions/agent/ 会话目录<br/>events.jsonl 辅助事件日志"]
    OIDX["object_index<br/>cloud sync 可见性边界"]

    SS -->|"upsert，state=active"| SESS
    TS -->|"更新 metadata / last_event_at；不写 checkpoint"| SESS
    TE -->|"写 committed checkpoint"| CKPT
    SE -->|"写 committed checkpoint，state=stopped"| CKPT
    TU -.->|"规划：temporary checkpoint"| CKPT
    SAE -->|"已实现：subagent checkpoint（A0-02 boundary；M5 content 走独立发现路径）"| CKPT

    SESS ==>|"1 : N 包含"| CKPT
    CKPT -->|"parent_checkpoint_id 自链"| CKPT
    CKPT --> COMMIT
    COMMIT --> TREE
    TREE --> META
    TREE --> TXN
    CKPT -.->|"OID 指针"| OIDX
    SESS --> USAGE
    SESS -.->|"按 session_id"| AUX
```

**关联关系说明**：

- **session 1 ── N checkpoint**：一个 `agent_session` 包含 0..N 个 `agent_checkpoint`；`agent_checkpoint.session_id` 是非空外键且 `ON DELETE CASCADE`（删除 session 会连带删除其全部 checkpoint）。索引 `idx_agent_checkpoint_session(session_id, created_at)` 专为「按时间列出某 session 的多个 checkpoint」设计。
- **checkpoint 自链**：checkpoint 之间用 `parent_checkpoint_id` 串成链，为 `libra agent checkpoint rewind` 提供 turn 级回放粒度。
- **turn 与 checkpoint 的关系**：turn 是 `TurnStart`(UserPromptSubmit) 到 `TurnEnd`(Stop) 的交互区间；**committed checkpoint 在 `TurnEnd` 落盘**（`SessionEnd` 再收尾一个），`TurnStart` 本身只更新 `agent_session`（`metadata_json` / `last_event_at`），不产生 checkpoint。换算：N 个完成的 turn → N 个 TurnEnd checkpoint + 1 个 SessionEnd checkpoint。
- **checkpoint 与对象存储**：每个 committed checkpoint 在 `refs/libra/traces` 上 append 一个 commit，其 tree 携带 `metadata.json` 和该时刻 agent **完整磁盘 transcript 的脱敏快照**（不是单轮增量）；SQLite 行只存摘要与 OID 指针（`tree_oid` / `traces_commit`），不存正文。
- **transcript**：外部 agent 自己产生的原始会话文件（可能很大、含敏感信息），落盘前必经 redaction，默认 metadata-first 读取；redacted 正文走显式 detail/transcript 路径（size cap/streaming/redaction 约束），未脱敏 raw 仅经 `--allow-raw` + audit。
- **scope 三类**：`committed`（TurnEnd / SessionEnd，已实现）、`subagent`（两类独立证据：A0-02 的 Codex `SubagentStart` / `SubagentEnd` **boundary checkpoint** 使用 `parent_checkpoint_id` 指向最近 committed；M5/DR-06 的 Claude `<session>/subagents/*.jsonl` **content checkpoint** 保持 `parent_checkpoint_id=NULL`，版本由 source claim/revision 表表达）、`temporary`（ToolUse 等，仍为规划）。boundary/content 不互相去重；只有 provider 稳定 ID 唯一匹配时才经独立 link association 关联，否则 `unresolved`。`temporary` 的虚线箭头表示规划路径，尚未在当前 hook ingest 中落地。
- **旁路数据**：`agent_usage_stats` 记 token/cost 聚合；`.libra/sessions/agent/<session_id>/events.jsonl` 是辅助事件日志；`object_index` 决定上述对象对 cloud sync 的可见性。

## Agent 命令实现功能边界

本节根据当前 `entire agent` 命令面和 `cmd/entire/cli/agent/` 抽象，冻结 `libra agent` 改进方案的功能边界。参考实现中 `entire agent` 负责 repository 内的 Agent integration 管理（`list` / `add` / `remove`），底层 `agent` package 负责 registry、capability、hook、transcript、token、skill 与 external plugin protocol；`review`、`investigate`、`session`、`checkpoint`、`attach`、`resume`、`rewind` 是消费这些能力的相邻工作流。Libra 当前已把 `session`、`checkpoint`、`clean`、`doctor`、`push`、`rpc` 放在 `libra agent` 下，因此它们只在**操作外部 Agent 捕获产物**时属于本命令边界。

`libra agent` 改进方案包含以下功能面：

- **Agent 集成管理**：列出 registered / available / installed agents；安装与移除 hook；保留 `status` / `enable` / `disable` canonical 入口，并新增 `list` / `add` / `remove` 兼容别名。输出必须区分 `registered`、`hook_installable`、`transcript_readable`、`launchable_review`、`launchable_investigate`、`external_binary`，不得把“可注册”误报为“可安装 hook”或“可启动 reviewer”。
- **能力声明与 registry**：以 `DeclaredAgentCaps` / capability-gated helper 表达 hooks、transcript analyzer/preparer、token calculator、text generator、compaction、hook response、subagent-aware extractor 等可选能力。built-in adapter 可通过 trait/impl 直接声明；external binary 必须先通过协议声明能力，未声明的方法 fail-closed。
- **Hook 与 lifecycle 捕获**：已安装 provider hook、隐藏 `agent hooks` 入口和 external RPC parser 只能产出 provider-neutral lifecycle event，经统一校验、owner filtering、path/session validation、redaction 后再写入 checkpoint。事件边界包括 `SessionStart`、`TurnStart`、`TurnEnd`、`Compaction`、`SessionEnd`、`SubagentStart`、`SubagentEnd`、`ModelUpdate`、`ToolUse`。
- **Session / checkpoint 捕获与诊断**：`agent_session`、`agent_checkpoint`、`agent_usage_stats`、`.libra/sessions/agent/`、`refs/libra/traces` 和 `object_index` 共同构成外部捕获事实源。`session list/show` 与 `checkpoint list` 默认走 metadata-first catalog 读取；`checkpoint show` 则只输出固定安全结构摘要，绝不读取或回显 metadata/object OID。读取 redacted transcript、prompt、context、stderr 必须走显式 `--detail`/`--transcript` 路径，受 size cap、streaming/chunk、redaction 约束（无需授权门）；未脱敏 raw payload 仅经显式 `--allow-raw` 授权访问/导出，每次写 append-only audit（见「读取 pipeline」与合规规格）。SessionEnd pending recovery 仅使用已认证的本地 sealed artifact，不重开 provider path；doctor 在重放前复验 alias、原 receipt、marker 与 coverage fences，单次 `doctor --repair` 最多五次 artifact replay、共享 2 秒 cooperative deadline，只有 durable checkpoint 与原 receipt strict completion 均成功才报告修复。永久拒绝的自动 replay 会将 header 停放到 quarantine，未到原始重试/时间上限前不自动重试，也不消耗后续 replay 配额。没有 artifact 的 `pending_source`、superseded 或 session-quarantined receipt 仍为 manual-only；SessionStart detached worker 已接线并使用同一有界 executor（ownership 与 live handoff 契约见 ACF-11／ACF-13）。`clean`、`doctor`、`push`、`rewind` 只处理这些外部捕获对象，不扩大为通用 Git/工作区维护命令。
- **External `libra-agent-<name>` 协议**：保留 Libra 的 JSON-RPC 传输，能力面与 entire external protocol 对齐：`info`、`protocol_version`、8-bool capability schema、repo-root/env 注入、timeout、IO cap、settings gate、provenance、内置 slug 仿冒防护、stderr capture/redaction。它不是 MCP stdio，也不是内部 AgentRuntime turn 控制面。
- **Transcript intelligence 与 skill event**：允许按 capability 做 transcript 准备、文件/模型/token/prompt/skill/subagent 提取和 native transcript chunk/reassemble；extractor 缺失或可选字段缺失可 fail-open 并标 `partial`，但 redaction、path 安全、UTF-8/JSON envelope、写入、rewind apply、hook install/uninstall、external launch/fix 一律 fail-closed。
- **Review / investigate 相邻工作流**：review / investigate 可以消费 `libra agent` 的 registry、capability、checkpoint、transcript 和 findings/provenance 数据；但 mutating fix/action 必须桥接内部 `libra code` AgentRuntime serialized queue、approval、sandbox 和 tool gate。observed external agent 只能提供 transcript、hook event、findings、manual attach/provenance，不能直接成为 Libra 的受控 mutating executor。

### Libra 自有 hook 配置的三层路径（plan-20260919 GCX-04）

上面各节描述的是**上游 agent**（Claude Code / Codex / OpenCode）各自的 hook 安装面。
Libra **自己**的 `hooks.json`（`internal::ai::hooks::config::load_hook_config`）是另一
套配置，分三层读取，全部**只读**——Libra 从不写入、改写或删除用户的 hooks 文件：

1. 仓库层：W4-06 resolver 解析的 `hooks.json`（仓库内），可叠加 linked-worktree overlay；
   仓库外则读 `<working_dir>/.libra/hooks.json`；
2. 用户层：`<XDG_CONFIG_HOME 或 ~/.config>/libra/hooks.json` —— 与 global 配置库、
   全域 vault key 同一个配置目录（ADR-GCX-01 / ADR-GCX-07）；
3. 兼容回退：当用户层文件不存在，且平台原生 `dirs::config_dir()/libra/hooks.json`
   与之**不同路径**（macOS 的 `~/Library/Application Support/libra`、Windows 的
   `%APPDATA%\libra`）并且存在时，**只读**加载它，并输出一次性 advisory 提示，
   要求用户自行搬迁。Linux 上两者解析为同一路径，因此该回退是 no-op，行为零变化。

优先级是"用户层文件一旦存在就作数"：即使它解析失败（此时按既有语义 warn 并忽略
用户层，不阻断 agent），也**不会**回落到旧位置——否则用户会在不知情的情况下跑到
另一套 hook。提示走 advisory 通道，不触发 `--exit-code-on-warning`。

### 第一批支持项目（执行本文档时的强制范围）

执行本文档的 agent 集成计划时，第一批 supported roster **只允许**包含以下 3 个 observed external agent：

| slug | AgentKind / DB value | 第一批状态 | 必须支持的能力 | 安装配置面 |
|---|---|---|---|---|
| `claude-code` | `ClaudeCode` / `claude_code` | first-batch supported；hook-installable | hook install/uninstall/status、lifecycle ingest、transcript read、checkpoint/export、review evidence | `.claude/settings.json` |
| `codex` | `Codex` / `codex` | first-batch supported；hook-installable | hook install/uninstall/status、lifecycle ingest、transcript read、checkpoint/export、review evidence | 以上游实测为准：当前写入用户级 `$CODEX_HOME/hooks.json` 与 `config.toml` `[hooks.state]` trust 记录；不得假定项目级 `.codex/hooks.json` 是 Libra 新写入目标 |
| `opencode` | `OpenCode` / `opencode` | first-batch supported；hook-installable | hook install/uninstall/status、lifecycle ingest、transcript read、checkpoint/export、review evidence | 以上游实测为准：当前写入 `.opencode/plugin/libra-hooks.js`（单数目录，上游 SDK 规范路径，与本文「OpenCode 安装流程契约」§3 一致）并保留用户配置；复数 `.opencode/plugins/` 仅作为携带 Libra-managed 标记的重复受管文件的检测/清理输入，不作为 Libra 新写入目标 |

首批之外的 `gemini`、`cursor`、`copilot`、`factory-ai`、`vogon`、未知 external slug 和历史/预览 adapter **不得作为 supported agent 暴露**：`list/status --json` 不能把它们标成 `supported=true`、`hook_installable=true`、`installed=true`、`launchable_review=true` 或 `launchable_investigate=true`；`add/enable` 必须返回 actionable unsupported / skipped diagnostic；hook ingest 不得为这些 slug 写入 `agent_session.agent_kind`。源码中已有的 `AgentKind`、SQL CHECK 或历史 provider 只能作为 migration/backward-compat 背景，不能扩大本文执行范围。GK-05 之后唯一的首批外追加是 `grok`：`supported=true`、`hook_installable=true`、`support_wave="grok"`（不是 `first_batch`），`launchable_review=false`、`launchable_investigate=false`。已有读取器面向本机 `updates.jsonl` 与 `chat_history.jsonl`；生产thinking接入暂停。后续普通 checkpoint transcript 的目标是保留 Thinking 字符串和未证明 `encrypted_content`，不解密。默认 `checkpoint show` 不打印这些明文；显式 transcript 路径只能返回实际已保存的脱敏内容。`grok` 不是 review 或 investigate 启动器。HM-01 另注册 unsupported 的 `hermes`：迁移 `2026103001` 的 CHECK 在当时完整八值（含 `grok` 与 `opencode`）上增加 `hermes`，不加入 `pi`。PI-01 另注册 unsupported 的 `pi`：迁移 `2026103101` 经 PI-07 专用连接重建，在当时完整九值（含 `grok`、`opencode` 与 `hermes`）上只增加 `pi`。`AgentKind::Pi`（db 与 CLI 均为 `pi`）与 CHECK 同卡配对。PI-01 时 `supported`、`hook_installable`、`transcript_readable`、`launchable_review` 与 `launchable_investigate` 均为 false，`agent list` 不展示，`add`/`enable` 返回 unsupported（PI-06 起该行提升为 supported 与 hook-installable，见本段末），`agent import` 自 PI-10 起只接受显式 `--path` 的 `pi`（见下）；`PiObservedAgent` 的通用读取返回不可用，不是 preview spec。PI-02 在 `builtin/pi.rs` 加内部受限发现 `discover_pi_sessions`：root 须为绝对路径、不含 `..`、位于已配置 provider root（`~/.pi`）内，会话上下文路径与项目 `.pi/settings.json` 的 `sessionDir`（Pi 在 trust 决定前读取）一律零读取拒绝；描述符固定、不跟随链接地遍历默认 `--<encoded-cwd>--/` 布局或平铺目录，root 或其上至 provider root 的符号链接拒绝整个遍历，符号链接条目与描述符相对类型非 regular 的条目（FIFO、设备）不打开即拒绝；只遍历当前用户所有、组与他人不可写且（macOS）无扩展 ACL 的目录，会话文件以 no-follow、非阻塞方式打开并经 `fstat` 确认为 regular 才读取，枚举后消失或被替换的条目记 partial 而不中断遍历；header 按 512 字节分块读，换行后至多 511 字节进入临时缓冲并立即丢弃、不保留、不解析、不记录；条目数（取下一条前检查）、单文件 header 字节与总字节有上限，任一拒绝条目或目录、或达到上限报告 partial；候选只带 header 行。PI-15 加 `attribute_pi_sessions(discovery, repo_root)`：两种布局下都只保留 header `cwd` 等于仓库根或位于其下的会话（`--<encoded-cwd>--` 目录名是有损编码，从不据此归属；显式目录可并存任意 cwd 的会话）；header `cwd` 须为不含 `.`/`..` 的绝对路径字符串，按组件逐级字面比较规范仓库根（Windows 上去掉 `canonicalize` 添加的 `\\?\` verbatim 前缀，因为 Pi 记录普通形式）或调用者给出的根，从不解析或访问 header 中的路径。会话 ID 取 header `id`，不由 `<timestamp>_<id>.jsonl` 文件名猜测，须符合 Pi 的 ID 语法 `^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$`，因此非 UUID 的 `--session-id` 会保留；header 行解析拒绝重复键。`NotASession`（是对象但不是带字符串 `id` 的 `type: "session"` header，Pi 也不列出）与 `OutsideRepo` 只跳过；`UnreadableHeader`（首行空、截断、非对象或重复键，Pi 会继续向后找 header）、`NoCwd`、`InvalidSessionId` 与 `DuplicateSessionId`（仓库内两个文件同一 ID，均不返回）跳过并使结果 partial；遍历的拒绝与 partial 原因原样带出，root 被拒绝时结果也为 partial；`.`/`..` 检查按分隔符切分的原始文本进行（`Path::components` 会丢掉中间的 `.`）。PI-03 加纯 v3 normalizer `normalize_pi_session(bytes, limits)`，不保留内容：分支条目只带 `id`、`parentId`、条目种类与 1 起始的行号。只读 `version` 为整数 3 的 header（`PI_SESSION_VERSION`；Pi 打开 v1/v2 文件时会就地迁移，Libra 从不改写）。逐行按 Pi loader 处理：`JSON.parse` 拒绝的行与 falsy JSON 值跳过（partial），重复键取最后一个值（partial），其余非 session 条目一律索引（含缺 `type` 的条目）。首个可解析行不是 session header、输入超过 `PI_NORMALIZE_MAX_BYTES`/`PI_NORMALIZE_MAX_ENTRIES`、两个条目同一 `id`、`parentId` 指向不存在的条目、任一 parent 环（无论是否在分支上），以及已解析条目在 Pi 树中的位置无法复现（非对象行、`id` 不是非空字符串、`parentId` 既非缺省/null 也非非空字符串）时拒绝整个文件，而不是给出更早的 leaf。第二个 header、PI-20 冻结表外的条目类型与 PI-21 表外（或缺失）的 `message` 角色使结果 partial。disk leaf 为文件顺序最后一个被索引的条目（`_buildIndex`，`session-manager.ts:1103-1121`），活动分支为其到根的路径。只有 `user` 角色消息开启 turn，首个 user 消息之前的条目为 preamble、不开 turn。与 `buildContextEntries` 一致，只有分支上最新的 compaction 决定边界：其保留条目位于分支更早处时为该条目，retain-none 时为 compaction 自身，两者皆非时取 compaction 并记 partial；起点在边界之前的 turn 为 `Incomplete`。PI-11 加纯投影 `project_pi_content(bytes, branch)`，从同一字节读取该分支（行缺失或 `id` 不符即 `BranchMismatch`）；保留的每个值都是文件原文字节（`PiRawJson`，借用 `RawValue` 区间），重复键下也取 `JSON.parse` 所取的末值原文。投影 user 文本；assistant 的 `text` 块为回答；每个 `thinking` 块为 Pi 本地 `Reasoning` 记录、整块保留（含 `thinkingSignature`、`redacted` 等全部字段），仅当 `thinking` 为非空字符串且 `redacted` 缺省或为 `false` 时其文本可读，thinking 不并入回答；每个 `toolCall` 块整体保留，`thoughtSignature` 按原文；tool result 带其文本块、`isError`（缺失、`null` 或类型不符为 `None`）、原样的 `details`（含 `null`），`nestedCalls` 只作为该结果的有界元数据（调用数、`complete`，256 个调用且不超过 Libra 自设的 256 KiB 时保留原值，Pi 写出的记录可能超过该上限；嵌套调用不成为本 turn 的 tool call）。不开 turn 的可读条目为 `Context` 记录并按原文保留其来源：system 的 content 与 sections（按 JavaScript 枚举顺序：数组下标名升序，其余按文件顺序；已删除的跳过）、bash 执行的命令与输出、扩展消息内容、分支与 compaction 摘要，以及 compaction 的 `systemMessage`（与 Pi 一致排在其摘要之前）。角色未知或缺 `message` 对象的 `message` 条目与 PI-20 表外的条目类型整条保留为 `Unprojected` 并记 partial（`UnprojectedEntry`）；类型化字段中出现的 `null` 视为类型不符，而 `null` content 与 Pi 一样按空处理。`context_edit` 从不应用，目标原文不变。partial：`toolCallId` 不对应分支上更早 tool call 的 tool result、`nestedCalls.complete` 为 `false` 或非布尔、`nestedCalls` 超界、image 块（unsupported，原样保留不投影）、未知块、未投影条目，以及已投影记录的字段缺失、为 `null` 或类型不符（`MalformedField`）。消息不允许的 JSON 类型的 `content` 整体保留为 `Unprojected`（partial）；`nestedCalls` 的调用以常量内存计数后再按上限决定是否保留原值。user 记录保持块顺序，tool result 与 context 记录的未投影块跟在其后；turn 归属与 section 名查重均按索引单遍完成，不会平方增长。原始 JSON 与 reasoning 文本在 `Debug` 中只显示长度。把 Pi 注册为 coverage 域的 reasoning provider 属 PI-08。PI-16 加 `project_pi_session_metadata(bytes, limits)`，与 normalizer 拒绝同一批文件：与 Pi 的 `getSessionStats` 一致，token 总量（`input`、`output`、`cacheRead`、`cacheWrite`）与 `cost.total` 之和覆盖文件中全部条目（不论是否在活动分支、是否在 compaction 之前）：任意 `kind` 的 `usage` 条目、带 `usage` 的 `branch_summary`、`compaction` 与 tool result，以及每条 assistant 消息的 `usage`。每条 assistant 消息归属 `responseModel ?? model`（`responseModel` 缺省或为 `null` 时回退），从不取可能为 virtual model 的 `model_change`。必需 usage 缺失或形状不符（计数非整数或为负、无有限 `cost.total`）、模型类型不符或缺 provider、任一计数或四项之和溢出（饱和于 `u64::MAX`）、成本总和不再有限，以及 normalizer 跳过的行（可能含 usage）记 partial。PI-08 把 Pi 注册为 readable reasoning provider：`ReasoningProvider::Pi` 的 serde 与 transport digest tag 为 `pi`，coverage wire tag（`reasoning_provider_tag`）为 `pi`；coverage import runtime 的 encoder 与 decoder 只承载各 import kind 自己的 readable 组合（OpenCode `reasoning`、Pi `thinking`）：encoder 拒绝该 kind 下其它 provider 或 source kind 的 reasoning 记录，decoder 只在 `pi` 下还原 `pi`/`thinking` 记录。旧四 provider 的 tag 与已冻结的 v2 golden digest 不变。Pi 不获得 opaque 或解密路径：每个构造 `OpaqueArchived`/`OpaqueEncryptedBytes` 的生产函数都先检查 provider（`restore_pending` 经要求 Claude Code 的 `validate_shape`；`verify_import_transport` 经穷尽匹配的 `native_opaque_provider`，即使 MAC 有效也在构造任何值之前拒绝；`verify_claude_encrypted_field` 只构造 Claude Code 值），任何 Pi artifact locator 均无效，`reasoning_decryptor` 返回空。PI-34 加 Pi 的 coverage normalizer `normalize_pi_turns(bytes, limits)`：每个 PI-03 turn 产出一个 `NormalizedTurn`，ordinal 取 PI-03 的值，key 为开启该 turn 的 user 消息 entry id（不是合法 provider turn id 时为 `ordinal:<n>`），记录为该 turn 的 PI-11 记录的 coverage-v1 形式。同一消息的文本以 `\n` 合并为一条 user 或 assistant 记录，只要该消息有文本片段（即使为空）即有该记录；assistant 消息先放合并后的文本，再按块序放 readable thinking 与 tool call（与 Claude Code 相同）。readable thinking 成为 provider 为 `pi`、source kind 为 `thinking` 的 `SemanticRecord::Reasoning`，从不进入 assistant 文本；redacted 或空 thinking 以及 context 条目（system 与 bash execution 消息、extension 消息、branch 与 compaction 摘要）没有记录。只有 PI-03 判 complete、没有 PI-03 跳过的行可能属于该 turn、且其 user、assistant 与 tool result 消息均被忠实读取时 turn 才 complete。被跳过的行（畸形或 falsy，含截断尾行）使文件中其上方最近的 branch 条目所在 turn 为 incomplete，该条目不开 turn 时为第一个 turn（`PiTurn::skipped_lines`）；这类消息行的重复键（不论该消息有无记录）、保留未投影的块或条目、类型不符的 `thinking` 或 `redacted`、缺字符串 `id` 与 `name` 或 `arguments` 非对象的 tool call、`arguments` 中的小数或超出 i64 的数（记为 `null`）、缺字符串 `toolCallId` 或 `isError` 非布尔的 tool result 同样使其 incomplete；语义位置之外的小数（usage、`details`）、tool result 元数据（`toolName`、`nestedCalls`）与未匹配的 `toolCallId` 不计。它自行对同一字节归一化并投影，branch、被跳过的行与记录都来自同一文件；normalizer 的拒绝以 `PiCoverageError::Refused` 返回。PI-11 的投影除 id 外另校验每行的条目 kind，其逐 turn 投影另列各条目的记录范围（`entry_records`）。PI-31 为 deadline-bound 提取加 Pi 分支（`extract_pi_bounded`，经 `deadline_provider_extraction_summary` 与提取 helper 到达）：prompts 只取 PI-34 normalizer 的非空 user 文本记录，按 turn 顺序，受与其它 provider 相同的 deadline 集合上限约束（128 项、单串 4 KiB、累计 32 KiB）；归一化时以 helper 对完整脱敏 parent 的 24 MiB 上限替代 16 MiB 原始文件上限（脱敏占位符可能使文件变长），条目上限不变；readable thinking、assistant 文本、tool call 与 tool result、context 条目从不成为 prompt。Pi 没有 model、usage、modified file 或 skill 提取，故结果总是 partial；normalizer 拒绝的字节不产出 prompt，只带内容无关的警告 `Pi session could not be normalized`。helper 请求以 agent code 4 承载 Pi（Claude Code 1、Codex 2、OpenCode 3；Hermes 仍无编码），helper 往返与直接分支得到相同的 metadata。PI-32 为已授权字节加有界 Pi worker frame（`pi_worker_frame_authorized(bytes, deadline)`）：ordinary 部分为 PI-34 的 coverage turn；另按源顺序携带活动分支上每个 `thinking` 块，只带 PI-21 冻结表为 thinking 块列出的字段（`thinking`、`thinkingSignature`、`redacted`，均为原文）及其 readable 文本与所在 turn 的逻辑键（首个 user 消息之前为无）。PI-20/PI-21 表外的字段与条目，以及这三项之外的 metadata、opaque、unsupported 与扩展值，均不进入 frame。frame 使用可读 tag `pi`，总为 partial、source state 为 `unproven`，获取门保持关闭。字节预算为 24 MiB 的脱敏上限（16 MiB 原始上限的 1.5 倍），更大的输入或超过 200000 个条目时以 `Budget` 拒绝。deadline 为 `PiDeadline`（生产为 `Option<Instant>`，`pi_worker_frame_with_deadline` 接受任意实现），在开始前、每个读取、解析或遍历输入的循环的每一项（行、条目、parent 链的每一步、turn、内容块、记录、条目内嵌套数组与对象的每一项，以及被遍历的 tool call 参数树的每个节点）以及每个结果构造之后检查，把从条目行读出的一个 JSON 值解析为值算一步；`normalize_pi_session_until` 与 `project_pi_content_until` 提供同样的检查，到期即 `Cancelled`，且到期先于预算。normalizer 拒绝的字节（版本不符、重复 id、parent 环、非 session）为 `BadFrame`；错误不携带输入字节。PI-33 让 `pi` snapshot 经过该 frame：`CaptureSnapshotService` 在既有阶段读取、授权并脱敏 source 之后，对完整的脱敏正文运行 `pi_worker_frame_with_deadline`（与 Hermes 相同），自身不读文件，也不取 SQL 连接或 lease。frame 通过时保留整个脱敏正文，thinking 文本、`thinkingSignature`、redacted thinking 块以及未知条目与字段均按原文保留，snapshot 标为 partial，原因为 `UnprovenOrdinary`；`CaptureSnapshot::pi_readable_thinking` 按源顺序返回可读 thinking 文本，不含 assistant 回答，ordinary 消费者（`into_redacted_transcript`）取得带该 thinking 的正文。frame 被拒时不保留 transcript 字节、脱敏计数、扫描字节或 coverage turn，`Budget` 为 `SourceOversize`、`Cancelled` 为 `DeadlineExceeded`、`BadFrame` 为 `SourceReadError`。16 MiB 原始上限使脱敏正文不超过 frame 的 24 MiB，因此该处的 `Budget` 来自 200000 条目上限。frame 检查 policy deadline；`capture_authorized_pi_bytes_until(bytes, session_id, deadline)` 改为任意 `PiDeadline`，`capture_authorized_pi_bytes` 用默认 policy。PI-10 加显式 Pi import，是唯一运行该 frame 与 snapshot 的命令：`agent import --agent pi --path <timestamp>_<id>.jsonl --yes`，`pi` 加入 `IMPORTABLE_AGENT_KINDS`。CLI 从文件名第一个 `_` 之后取会话 id（Pi 的 id 语法，限 128 字符），对 `pi` 拒绝 `--session`、`--all`、`--since` 与含 `..` 的 `--path`（文件在每级目录都不跟随符号链接打开）；取得同意后只把该文件作为父目录下 no-follow 打开的 regular 文件、自身不读，描述符交给可被终止的 descriptor helper，在 import deadline 下严格有界地读（不超过批量读取上限与 `PI_NORMALIZE_MAX_BYTES` 中较小者），与读取持有的 Claude 或 Codex transcript 相同；source 身份是该文件的规范路径（只存其仓库键控 HMAC），另一 Pi profile 中同一自定义 id 的文件是不同 source，共享 V2 归属检查以 `LBR-AGENT-015` 拒绝。准备阶段从 header 取会话 id、`cwd` 与时间戳，从其它行取条目时间戳，共享检查要求恰为该 id 与仓库内唯一的规范 `cwd`。import snapshot port 在 import deadline 下运行 PI-33 的 frame，被拒则无 transcript、不写入任何内容。准备阶段在 import deadline 下再次运行该 frame：普通 turn 是去掉 `Reasoning` 记录的 PI-34 coverage turn（显式普通 import 不授权 reasoning），thinking 块作为未证明的保留数据存入 checkpoint 的 redaction report（`pi_source_state: "unproven"`、`pi_retained`：每块的 turn key 及原样的 `thinking`、`thinkingSignature`、`redacted`），与 Hermes 保存自身 thinking 的方式相同，每个 turn 的 checkpoint 只存该 turn 的块（首个提示之前的块归第一个 turn），`metadata.json` 与会话级报告只带块数 `pi_retained_blocks`；`from_derived_turn_projection_with_reasoning` 像 Hermes 一样接受原因为 `UnprovenOrdinary` 的 partial `pi` snapshot。Pi 不写会话结束记录，会话保持 `active`、最后一个 turn 为 incomplete，这本身不使 CLI 结果为 partial。落库、幂等与恢复都用共享协调器（identity lease、按逻辑 turn 的 coverage claim、index barrier、最终 claim/ref/catalog 事务）。PI-06 把该行提升为 `supported=true`、`hook_installable=true`、`support_wave="pi"`；发现、归属、提取分支与 hook 由 observe 路径调用，`transcript_readable` 仍为 false，因为 Pi 的通用 reader 保持关闭（hook capture 与显式 import 走各自的有界读取路径）。外部 `libra-agent-pi` 按内置 slug 冒充拒绝（`LBR-AGENT-006`）。`pi` 行只由该显式 import 写入；有 `pi` 行时拒绝 down 并保留这些行；旧 binary 对带该 receipt 的仓库零写拒绝。`cloud sync` 仍在任何远程写之前拒绝 `pi`。HM-03 的内部 reader 读取官方 JSONL，丢掉 `active` 与 `compacted` 都为假的行，保留非空 `reasoning` 或 `reasoning_content`，三列 JSON 保持原始字符串；导出不可用时才用只读 SQLite，不迁移该库。HM-06 把它提升为 `supported=true`、`hook_installable=true`、`transcript_readable=true`、`support_wave="hermes"`。`launchable_review` 与 `launchable_investigate` 仍为 false。`agent list` 展示它。缺匹配版本时，不带名字的 `enable` 跳过它，显式 `enable hermes` 不写文件。这不是 `first_batch`。`cloud sync` 仍在任何远程写之前拒绝 `hermes`。HM-04 的显式导入是 `libra agent import --path <session-id>.jsonl --agent hermes --yes`：按 id 排序，thinking 作为未证明数据保留且不进入 assistant 回答，缺失 usage 不是 0，不扫描 Hermes home，不关联无证 parent，重复导入不新增 checkpoint，也不把 `hermes` 标成 supported。HM-07 的有界 worker frame 使用可读 tag `hermes`，把 thinking 标成 unproven/partial，保留文本超过 8 MiB 时拒绝该 frame，不写入 assistant 回答，也不把合成 fixture 当成真实获取门已通过。HM-08 的 live 桥在持有 export-job lease 之后才运行固定 argv `hermes sessions export --format jsonl --session-id <id> <output-file>`，期限 2 秒；文件和 SQLite 仍走 HM-03 reader。`rpc trust hermes` 只信任 Hermes 可执行文件，不借用 OpenCode trust。doctor 把它标成 source-qualified，不声称 native origin。旧 provider 的 wire tag 不变，且没有解密器。HM-09 只放行本地 CLI：`source` 必须是 `cli`，cwd 必须等于已经过捕获范围验证的仓库或 worktree 根，不从全局默认或 event 猜测。记录的 profile 必须与该 session 一致。缺 cwd、gateway、远程和跨用户会话被拒绝，并且不写 capture row。producer 与 receiver 使用同一判定。HM-05 的 `libra agent hooks hermes observe` 只接受已证明的 observer。`on_session_end` 记录一轮，不写成 SessionEnd。`on_session_finalize` 才是拆除，并注入既有 `CaptureFinalizePolicy`。control hook 与 subagent 事件不注册。plugin 只转发身份字段，不读热数据库。安装只改写同时带有 `libra capture` 标记且 sha256 与记录一致的文件；无标记或漂移的文件保持原样。本地 CLI 导出里的 `user_id` 只有 `uid:` 加当前进程 euid 可以读取，其它非空用户身份仍然拒绝。CI 只用合成导出。真实获取门使用隔离 profile，不读取操作者的 `~/.hermes`。

| slug | AgentKind / DB value | 追加状态 | 当前采集边界 | 安装配置面 |
|---|---|---|---|---|
| `grok` | `Grok` / `grok` | supported；hook-installable；support_wave=grok | 生命周期可接收；thinking生产接入暂停，不能由supported推断正文已保存 | 用户级 `GROK_HOME/hooks/` |
| `hermes` | `Hermes` / `hermes` | supported；hook-installable；support_wave=hermes | 本地 CLI 的非空 `reasoning` / `reasoning_content` 可读；review 与 investigate 不启动；cloud sync 仍拒绝 | `HERMES_HOME/plugins/libra-hermes-capture`，仅 marker 与 sha256 同时匹配时改写 |
| `pi` | `Pi` / `pi` | supported；hook-installable；support_wave=pi | 观察 checkpoint 经有界会话源读取保留 thinking（partial/unproven）；显式 import 仍只读一个文件；review 与 investigate 不启动；cloud sync 仍拒绝 | 项目 `.pi/extensions/libra-hooks.ts`，仅创建 owned 文件；用户/漂移文件零覆盖 |

### Grok 架构边界与暂停状态（GK-06）

`GrokProvider::parse_hook_event` 只委托纯 `parser::parse_grok_hook_event`；不能读取日志、写入observer状态或授权路径。生产hook回调移除了 `record_grok_boundary`，不会在解析阶段写 `GROK_HOME/libra-capture`。`session_files.rs` 保留独立兼容的离线辅助函数，其 `checkpoint.json` 只是scratch状态，不是正式 `agent_checkpoint` 或trace ref；禁止从生产runtime重新调用它。根路径 `grok::observe_grok_hook` 保留；旧内部路径 `grok::parser::observe_grok_hook` / `GrokObserveOutcome` 迁至 `grok::session_files`，Outcome另从grok根导出。

后续采集必须依次经过已验证的ingress/repository scope、仅推导路径的provider candidate、共享snapshot授权和有界读取、纯字节normalizer/reasoning合并、共享checkpoint writer/catalog/ref。pending和PreCompact也服从同一持久化owner，不以独立JSON冒充正式checkpoint。当前日志reader的合成测试不证明生产hook已保存thinking；真实Grok采集验证继续暂停，接续任务见 `plan-20261018-grok-capture.md` 的GK-07/GK-08。

首批 capability matrix 必须固定这些字段：`slug`、`agent_kind`、`db_value`、`supported`、`support_wave="first_batch"`、`registered`、`transcript_readable`、`hook_installable`、`installed`、`launchable_review`、`launchable_investigate`、`external_binary`、`config_paths`、`capabilities`。新增首批外 agent 必须另开 PR 更新本节、E9、任务卡、用户文档和 compat schema pin test。

### Claude Code 安装流程契约（第一批必须满足）

Claude Code 是第一批必须可安装的 external-agent hook provider。执行 `libra agent enable --agent claude-code`（以及未来 alias `libra agent add claude-code`）时必须满足以下条件：

1. **注册与状态输出**

   `claude-code` 行必须暴露：`supported=true`、`support_wave="first_batch"`、`registered=true`、`agent_kind=claude-code`、`db_value=claude_code`、`provider_name=claude`、`stability=stable`、`protected_dirs=[".claude"]`、`transcript_readable=true`、`hook_installable=true`、`installed=<bool>`、`capabilities.hooks=true`、`capabilities.transcript_preparer=true`。（native transcript 可读性由 `transcript_readable=true` 表达；`capabilities.*` 只覆盖 E1 的 8 个 `DeclaredAgentCaps` bool，无 `native_transcript` 键。M2 preparer 只在 provider-root 预授权后执行有界 flush-wait。）

2. **启用顺序**

   启用命令的实现顺序必须是：解析 CLI slug `claude-code` / alias `claude` → 映射 `AgentKind::ClaudeCode` → 查找 `provider_name=claude` 的 `HookProvider` → 构造 `ProviderInstallOptions`（二进制路径由 `resolve_hook_binary_path` 生成：`--binary-path` 或 `current_exe`，经 `fs::canonicalize` 得绝对路径，解析失败即硬错误；**禁止回退裸 `libra` PATH 查找**，与 plan.md §0.3.3/A4 断言一致）→ 读取 `.claude/settings.json` → upsert Libra-managed hook entries → 原子写回 → 重新读取配置验证 → `list/status` 报告 `installed=true`。任一步失败都必须 fail-closed，不得写半截 JSON，不得创建 `agent_session`，不得把 `installed` 标为 true。

3. **安装后的 `.claude/settings.json` 目标形态**

   Libra 只管理自己写入的 command hook，必须保留用户已有 top-level keys、matcher、非 Libra hook 和额外字段。安装器按 event key 增量 upsert `matcher=null` 的 Libra hook entry；如果用户已有同 event 的其它 matcher 或 command，必须保留。

   ```json
   {
     "hooks": {
       "SessionStart": [
         {
           "matcher": null,
           "hooks": [
             {
               "type": "command",
               "command": "<canonicalized-libra-abs-path> hooks claude session-start --capture-budget-ms 29000",
               "timeout": 30
             }
           ]
         }
       ],
       "UserPromptSubmit": [
         {
           "matcher": null,
           "hooks": [
             {
               "type": "command",
               "command": "<canonicalized-libra-abs-path> hooks claude prompt --capture-budget-ms 29000",
               "timeout": 30
             }
           ]
         }
       ],
       "PreToolUse": [
         {
           "matcher": null,
           "hooks": [
             {
               "type": "command",
               "command": "<canonicalized-libra-abs-path> hooks claude tool-use --capture-budget-ms 29000",
               "timeout": 30
             }
           ]
         }
       ],
       "PostToolUse": [
         {
           "matcher": null,
           "hooks": [
             {
               "type": "command",
               "command": "<canonicalized-libra-abs-path> hooks claude tool-use --capture-budget-ms 29000",
               "timeout": 30
             }
           ]
         }
       ],
       "Stop": [
         {
           "matcher": null,
           "hooks": [
             {
               "type": "command",
               "command": "<canonicalized-libra-abs-path> hooks claude stop --capture-budget-ms 29000",
               "timeout": 30
             }
           ]
         }
       ],
       "SessionEnd": [
         {
           "matcher": null,
           "hooks": [
             {
               "type": "command",
               "command": "<canonicalized-libra-abs-path> hooks claude session-end --capture-budget-ms 9000"
             }
           ]
         }
       ]
     }
   }
   ```

   示例中 `<canonicalized-libra-abs-path>` 为占位符：实际写入值是 `resolve_hook_binary_path` 产出的 canonicalize 绝对路径。绝对路径是**必须形态**——schema/snapshot test 断言 command 以绝对路径开头、由 `hooks claude <verb>` 与 installer-owned `--capture-budget-ms <N>` 组成，不允许裸 `libra` PATH 查找（与 plan.md §0.3.3/A6.5 安装断言互引）。当前 handler 同时写入 provider 支持的 `statusMessage: "libra capture"`；只有该标记、直接绝对 command-path grammar、verb 与 timeout/budget 对均精确匹配才属于 Libra。无标记 command（包括 `libra`/`libra.exe`、标准绝对路径或重命名路径）在 disable 时必须保留；仅 explicit enable 可把 matcher-less、executable 与本次选择 binary path 完全相同的直接绝对 legacy/canonical command 迁移为带标记形态。`N` 从 handler `timeout` 推导，保留最多 1000ms 给 terminal finalization（默认 `30s → 29000`；`SessionEnd` 不写 timeout，固定沿用十秒基准 `9000`；此前默认 `10s → 9000`；历史 `1s → 500`，以保留可用的 capture slice）。`N` 本身不是公开 flag，handler timeout 可通过 `libra agent enable --hook-timeout <seconds>` 选择（仅 Claude Code 与 Codex 的 `HookProvider::supports_host_timeout` 为 true；其余 provider 在任何写入前以 `LBR-CLI-002` 拒绝）；重跑 `libra agent enable --agent claude-code` 会把旧配置（包括任何一致的 timeout/budget 对）原位刷新为当前命令。

   `ModelUpdate`、`Compaction` 等 parser 能力可以存在，但当前 Claude Code 安装器只写入上表 6 个 forward events（DR-00 起 `PreToolUse` 与 `PostToolUse` 一并转发到 `hooks claude tool-use`，二者都映射 `LifecycleEventKind::ToolUse`）；`ToolUse` 事件走 AgentTraces 采集路径，只更新 `agent_session` 活跃状态（`last_event_at` / `sync_revision`），**不**物化 checkpoint（committed checkpoint 仅在 `Stop`/`SessionEnd` 落盘）。若未来增删安装事件，必须同步本节、`docs/development/commands/hooks.md`、schema tests 和 uninstall 规则。

4. **停用与移除**

   `libra agent disable --agent claude-code` / `remove claude-code` 只能删除带 `statusMessage: "libra capture"` 且与直接 command grammar/timeout/budget 精确匹配的 Libra-managed hook entries。无标记 legacy/旧 canonical command（即使 executable 恰好等于当前 binary）必须保留；用户可先显式 enable 使其带标记后再停用。不得删除用户自定义 hook、`.claude/settings.json` 中其它配置或已捕获的 `agent_session` / `agent_checkpoint` / `refs/libra/traces` 数据。停用后 capability matrix 必须显示 `supported=true`、`hook_installable=true`、`installed=false`。

OpenCode 2.0.26 export metadata uses `user.text`, assistant `model.id`,
`tokens` and successful file tools. The assistant token total is
`input + output + reasoning + cache.read + cache.write`; cached tokens are
`cache.read + cache.write`. Session-level totals are not added again. Classic
`info/parts` exports remain compatible: assistant aggregate tokens take
precedence over deduplicated step-finish details. User model fields are ignored.
Modified files combine successful edit/write/patch paths and snapshot files,
with validated patch move sources and destinations. Output paths are project
relative with forward slashes; location-relative tool paths use the session's
proven location, while snapshots already use the project root. Missing history,
external or invalid paths, unsupported shapes, invalid token numbers and
collection limits produce partial metadata with content-free warnings.
Idle, model/agent switches, synthetic/system/skill messages, shell and compaction
are recognized metadata and do not become human prompts. Internal ID, path and
alias limits also mark partial; at the ID cap later messages are omitted.
Extraction does not read files or archive reasoning content, and synthetic
fixtures do not prove real macOS content capture or native reasoning origin.

OpenCode coverage normalization accepts native 2.0.26 messages and classic
`info/parts`. Each human message starts its own stable logical turn. A valid
native `idle` settles all pending human splits, including failed/interrupted
outcomes; Complete describes captured representation, not task success.
Semantic messages after the last valid idle stay Incomplete. Unknown/malformed
content and reasoning stay Incomplete and are never repaired by idle. The nine
classic metadata parts (step-finish, patch, step-start, snapshot, retry,
compaction, agent, subtask, file) are recognized without semantic projection.
Native user attachments, skill text, and tool file results are unsupported:
they mark Incomplete without copying attachment bytes or URIs into records.
Valid agent/skill metadata, model/usage and provider state do not change the
digest. Native tools use name/id/state.input and text state.content; an error
without content projects only its structured error.message, never response.body.
No reasoning bytes or provider state establish trusted native origin here.

OpenCode user prompts pass through the same reminder filter for native/classic
coverage and native/classic/flat-JSONL metadata extraction. Exact literal
`<system-reminder>...</system-reminder>` blocks, including nested blocks, are
removed wherever they occur; text outside them stays byte-for-byte unchanged.
An injection-only message adds no user prompt or user semantic record. The
filter also runs before skill matching; independent token metadata is retained.
An unfinished block suppresses its tail and marks partial/Incomplete; a stray
closing tag is retained and marks partial/Incomplete. Idle cannot clear these
violations. Only user text is filtered, and other providers keep their existing
semantics. This is a literal marker filter, not proof of producer origin.

OpenCode extraction is fail-visible for empty input, invalid JSON, and illegal
export shapes: `extraction.partial=true` and fixed payload-free warnings are
recorded. Valid independent flat model/token fields remain projected even when
the role is missing or unsupported. A valid empty session export is distinct
from missing transcript bytes (`extraction.present=false`). Noncritical
extraction errors do not block an otherwise admissible checkpoint; malformed
exports do not replace an existing checkpoint. Coverage, authorization, and
native-origin gates remain required.


### OpenCode 安装流程契约（第一批必须满足）

**状态（OG-02 当前实现）**：HookProvider 已注册；registry/parser 与新插件使用 OG-00 审计的 2.0.26 API/source。Node/Bun actual runtime 的 synthetic exporter 门证明模板执行与转发，不独自证明真实 OpenCode 内容或 native 来源。

1. **注册与状态输出**

   `opencode` 行暴露：`supported=true`、`support_wave="first_batch"`、`registered=true`、`agent_kind=opencode`、`db_value=opencode`、`provider_name=opencode`、`stability=stable`、`protected_dirs=[".opencode"]`、`transcript_readable=true`、`hook_installable=true`、`installed=<运行时>`、`capabilities.hooks=true`、`config_paths=[".opencode/plugin/libra-hooks.js"]`。（native transcript 可读性由 `transcript_readable=true` 表达，非 `capabilities.*` bool。）

2. **启用顺序（已实现）**

   `libra agent enable --agent opencode` / `add opencode`：解析 CLI slug → 映射 `AgentKind::OpenCode` → **经 registry adapter `as_hooks()` 取得 `HookProvider`（AG-19 已删除 provider-name 字符串桥）** → 构造 `ProviderInstallOptions`（二进制路径同 Claude Code 契约：`resolve_hook_binary_path` canonicalize 绝对路径，禁止裸 `libra` PATH 查找）→ 原子写 Libra-managed plugin 文件（临时文件 + rename）→ 重新读取验证。任一步失败 fail-closed，不得把 `installed` 标为 true。

3. **安装配置目标形态（2.0.26 当前契约）**

   默认导出 `{ id, setup(ctx) }`，通过 `ctx.event.subscribe({signal})` 订阅事件并注册 `ctx.tool.hook("execute.after", callback)`；返回 cleanup。该订阅覆盖服务器上的所有 location（OpenCode 2.0.29 实测：共享 `opencode serve --service` 把每个项目的事件发给每个项目的插件），因此插件按事件信封的 `location.directory` 只处理本目录的 session；`session.moved` 移出本目录即结束该 session；工具回调只带 session ID，未归属的 session 经 `ctx.session.get({ sessionID })` 的 `location` 判定，宿主无法回答时照旧转发并只报告一次 `session_location_unavailable`。插件只观察，不调用修改会话/提示/模型的方法。`--pure` / `OPENCODE_PURE=1` 关闭全部外部 plugin。

   Libra 唯一写入 `.opencode/plugin/libra-hooks.js`，首行 marker 保留 ownership，第二行 revision 和完整渲染内容用于 current status。`.opencode/plugins/` 仅检查/清理 managed 重复副本；不带 marker 的用户文件不删除、不覆盖。新模板不发送弃用的 `session.idle`；parser 仍接受其历史输入。非普通路径快速拒绝、读取/写入使用 no-follow、快照复核和整体原子更新；legacy cleanup 失败回滚 canonical 更新。对检查后 reparent/末次归属检查后叶替换的对抗性证明登记 DEFER-OG-INSTALL-01，不作本卡通过。

   **OpenCode event input contract**

The OpenCode parser targets the audited **2.0.26** vocabulary. Its current
lifecycle inputs are `session.created`, user `session.inbox.delivered`,
`session.execution.succeeded`, `session.execution.failed`,
`session.execution.interrupted`, `session.deleted`, and
`session.compaction.ended`; `tool.execute.after` is a separate observation hook.
Delivery requires `role="user"` and a prompt string, including an empty string.
Only `user`, `superseded`, and `inactivity` interruptions end a turn; `shutdown`
keeps restart continuity. An enqueue is merged by the plugin and is never a
standalone lifecycle input.

Compatibility inputs are `session.status(idle)`, `message.updated`,
`session.compacted`, and `server.instance.disposed` with a tracked session ID.
Busy/retry status frames are rejected. The parser requires a prompt string for
legacy `message.updated`; an empty string and an omitted role are accepted,
and a declared role must be `user`. Neither `message` nor `user_prompt` fills a
missing prompt. The deprecated `session.idle` alias remains accepted, with a
content-free `legacy_event_alias` tracing warning.

The managed plugin uses the OpenCode 2.0.26 `setup(ctx)` API, an event
subscription and an observe-only tool hook. One OpenCode server (for example
`opencode serve --service`) delivers every project's events to every project's
plugin, so the plugin forwards only sessions whose `location.directory` is its
own directory: other projects' sessions never reach this repository, a session
moved out of the directory is closed here, and a tool call for a session not yet
placed is attributed through the host's `session.get` (when the host cannot
answer, it is forwarded as before and `session_location_unavailable` is reported
once). Refresh it with `libra agent enable --agent opencode`: status reports old
or edited templates, and duplicate managed copies, as not installed until
refreshed.
Node and Bun use the same `node:child_process` transport with the pinned
absolute Libra filename and `shell:false`. Session/turn boundaries run
synchronously; tool and compaction observations run asynchronously and never
change host arguments or return context/control output.

User inbox enqueue/delivery pairs open one turn per classified inbox ID within
the bounded live history window. Frames also carry a stable `message_id` for
Libra’s existing bounded receipt ledger; this is not an unlimited historical
replay guarantee. Legacy
user messages pair with their first text part, or send an explicit empty string
before the next unrelated event or cleanup. Assistant step events supply the
model. Buffers are bounded: 64 tracked sessions process-wide, 128 pending prompts, 128 early
text parts, 256 classified inbox/message IDs and 16 observation children;
prompts are limited to 16,384 UTF-16 units without a split surrogate. Capacity
or unavailable text produces a fixed, content-free diagnostic at most once per
reason per plugin instance; truncated
prompts carry `prompt_truncated=true`. ID history is a rolling 256-entry window and is pruned when a session ends;
new prompts keep flowing after the window fills. When the session window fills,
the least recently observed session is flushed with `server.instance.disposed`
and the new session is admitted. A later observation can reopen an evicted
session; this closes Libra tracking only and does not delete or stop the OpenCode
session. Early text also uses a rolling window.

Cleanup and process exit flush all tracked sessions using one shared deadline
per cleanup or process exit, respectively. Forwarding is best effort and fails
open for the OpenCode host. Nonzero child exit or timeout emits only a fixed
`forward_failed` / `forward_timeout` diagnostic, at most once per reason per plugin instance. Each child has the current export deadline plus
15 seconds (currently 18 seconds), with `SIGKILL` at timeout. Install checks both
plugin layouts, rejects symlinks and special files before reading, preserves
user-owned files and rolls back its canonical update if managed duplicate
removal fails. These checks assume stable directory names; concurrent directory
relocation and edits after the final ownership check remain deferred.
`opencode --pure` / `OPENCODE_PURE=1` disables all external plugins and hook
capture. Local Node/Bun tests use synthetic events and a controlled exporter;
real OpenCode content capture and native reasoning proof require their separate
acceptance gates.

4. **停用与移除（已实现）**

   `disable/remove opencode` 只删除携带 Libra-managed 标记的 plugin 文件（两个目录都检查）；不删除用户自定义 OpenCode 配置，也不删除已捕获数据。OpenCode hook parser 只产 `LifecycleEvent`，不直接写 checkpoint；写入走统一 validation/redaction/owner filtering/checkpoint writer。

5. **采集完成态（默认 lifecycle-only，A6.5 实测固定；DR-04b 后可升级为内容捕获）**

OpenCode plugin envelope（§3 事件映射）**不携带 `transcript_path`**——OpenCode 将会话存于全局 storage，插件事件不暴露 per-session transcript 文件。未注册 exporter 信任时，hook 采集产生的 checkpoint 以**空 transcript 快照**为合法（降级）完成态：`extraction.present=false`、`extraction.partial=true`、warnings 含 `no raw transcript available`；Linux原A6.5 smoke保留此lifecycle口径；macOS OG15另有注册exporter信任的内容门，其当前2.0.26实机结果与延期事实见下文。**DR-04b 落地后（Linux）**：当操作者已固定受信 `opencode` exporter（`libra agent rpc trust --dir <path>` + `libra agent rpc trust opencode`）且 Required bwrap sandbox 可用时，turn-end hook 路径（含兼容 `session.idle`）经沙箱化 `opencode export <session>` bridge 取得授权 Bytes（seam → normalize → redact → claim），产生携带内容的 checkpoint；exporter 不可信/不可用时保持上述降级完成态并告警。这里的 `bwrap` 必须是受信实现且通过 descriptor-native `--bind-fd` 运行时安全探测；不支持该能力的旧版/受限安装一律报告 unavailable，操作者应安装或升级系统 `bwrap`，不得降级为未沙箱化 exporter。装配层经 `SandboxManager::transform` 以 `trusted_bwrap_exe` 注入受信 bwrap；执行仍走 `run_bounded_exporter`（文件备份 stdout、`RLIMIT_FSIZE`、进程组、30s 默认墙钟、16 MiB）。exporter 本体在同一 capture deadline 内先复验 trust record 的 sha256/device/inode/mtime，再以 `O_NOFOLLOW` 打开、核对该 descriptor 的 device/inode/mtime 后流式复制进 Libra 私有的只读匿名 descriptor（复制字节再核对 sha256），bwrap 只经 `--ro-bind-fd` 映射该副本；受信 binary 不设固定大小上限（真实 OpenCode Bun 单文件约 171 MiB），hash 与复制均以该 descriptor 自身 stat 长度为界，读出超过报告长度即 fail-closed。macOS 要求 **Required Seatbelt server/export pair**：两端拒绝 `process-fork`，使用私有 HOME/XDG 与固定摘要的二进制副本，只允许一个认证 loopback 端口；同一绝对 deadline 覆盖 trust、copy、readiness、导出和 clean shutdown。取消回收仍持有的进程组，leader 回收后不再发送组信号。信任/隔离/输出/退出失败保持 **metadata-only**，无 unsandboxed 回退。受信路径的 containment 失败在同一绝对 deadline 内有界重试一次（`TRUSTED_EXPORT_ATTEMPTS`；deadline 已过不再重试）：重试复用同一受信 binary、sandbox argv、identity 绑定与 deadline，因此不放大信任面或预算；自有错误文本（不含 exporter stderr）仅在 debug tracing 输出，hook stderr 的固定告警与 `reason=` 不变。OG-07 将默认 export budget 统一为30s，`EXPORT_LEASE_MS` 精确派生为deadline_ms+15000=45000ms；重跑 `libra agent add opencode` 会将已安装插件更新为30000ms export/45000ms forwarding预算。可用性先复验exporter信任，再探测当前平台 Required sandbox（macOS Seatbelt、Linux原bwrap）；list v2 available不是OpenCode启动、真实内容或native来源证明。这与 §1 的 `transcript_readable=true` 不冲突：该 flag 表达的是 native session export 格式可解析（AG-21 extract adapter，fixture `agent_transcripts/opencode.json`）。

### Codex 捕获目标契约（AG-19 已落地）

**状态（2026-07-05）**：Codex HookProvider 已实现（`src/internal/ai/hooks/providers/codex/`），Codex 进入第一批 supported roster，`hook_installable=true`。本节契约以真实 `codex-cli 0.142.4` 实测固定，并与上游源码 `rust-v0.142.4`（commit `57d253ad`）逐字节核对（trusted_hash 算法外部复现全部命中）。Gemini 可安装只是历史实现事实，不属于本文第一批支持目标。

Libra 安装用户级 Codex hook、读取 Codex JSONL transcript、把捕获结果写入 `agent_session` / `agent_checkpoint` / `agent_usage_stats`，并把 checkpoint blob 推送到 `refs/libra/traces`。这里描述的是外部 Codex 捕获路径；内部受控执行、tool approval、sandbox 和 workspace mutation 曾属于现已拆除的 `libra code` AgentRuntime，不属于现行 `libra agent` 捕获命令。

1. **注册与可见性检查**

   Codex 的注册来自内置 adapter / capability registry，而不是用户手动创建一条 DB 记录。`agent_for(AgentKind::Codex)` 返回 stable-promoted adapter；AG-16/AG-17 已落地 capability matrix 与 `list`。当前用户可通过以下命令确认 Codex 已进入 `libra agent` 目录，并且不得把 `registered` / `transcript_readable` 误读为已可安装 hook：

   ```bash
   libra agent list
   libra agent status
   libra agent doctor
   ```

   AG-19 落地后，`codex` 行暴露：`registered=true`、`agent_kind=codex`、`provider_name=codex`、`stability=stable`、`protected_dirs=[".codex"]`、`transcript_readable=true`、**`hook_installable=true`、`capabilities.hooks=true`**、`installed=<运行时>`、`config_paths=[".codex/hooks.json"]`（project 级可见的加载路径；实际写入目标是用户级，见下）。（native transcript 可读性由 `transcript_readable=true` 表达，非 `capabilities.*` bool。）同 PR 已同步 schema pin tests（`compat_agent_capability_matrix_pin`）。`list --json` 与 capability-matrix JSON 是自动化脚本和测试的事实源；人类输出只用于诊断，不得作为稳定解析面。

2. **启用（安装 Codex hook，已落地）**

   canonical 命令是 `enable`，`add` 只是兼容别名，二者同语义、同退出码、同 JSON schema：

   ```bash
   libra agent enable --agent codex
   libra agent add codex
   ```

   启用实现顺序（已落地）：解析 CLI slug `codex` → 映射 `AgentKind::Codex` → **经 registry adapter `as_hooks()` 取得 `HookProvider`（AG-19 删除了 provider-name 字符串桥）** → 构造 `ProviderInstallOptions`（二进制路径同 Claude Code 契约：`resolve_hook_binary_path` canonicalize 绝对路径，禁止回退裸 `libra`）→ upsert 用户级 `$CODEX_HOME/hooks.json` Libra-managed hook entry 与 `config.toml` `[hooks.state]` trust 记录（自算 trusted_hash）→ 原子写回 → 重新读取验证（`hooks_are_installed` 同时要求零 trust gap）。任一步失败 fail-closed：不留半写入 JSON/TOML，不创建 `agent_session`，不把 `installed` 标成 true。安装级真实 `codex exec` 冒烟属 A6.5 采集 smoke 任务口径（hook 触发机制本身已在本节证据中以相同 hash 算法/相同文件形态实测证明）。

   安装成功后的副作用只允许是 Libra 管理的 Codex hook 配置（0.142.4 实测固定）：

   - **写入目标是用户级** `$CODEX_HOME/hooks.json`（`CODEX_HOME` env 缺省 `~/.codex`）：普通事件形如 `{"hooks": {"<EventName>": [{"hooks": [{"type": "command", "command": "<canonical binary> hooks codex <verb> --capture-budget-ms 29000", "timeout": 30, "statusMessage": "libra capture"}]}]}}`（顶层 key 必须是 `hooks`，handler 字段 `deny_unknown_fields`）。`--capture-budget-ms` 是 installer 从实际 handler timeout 减 1000ms 写入的受限隐藏参数（普通事件默认 `30s → 29000`）；**`SessionEnd` 与 `Interrupt` 受 Codex 宿主三秒上限，必须写 `3s → 2000`**。hook runtime 在读 stdin 前将其换算为一次性绝对 deadline，terminal 事件即使预算已耗尽也只落 durable pending 而不伪造 stopped。project 级 `.codex/hooks.json` 是真实加载路径，但只对用户 config 中 `[projects."<abs>"] trust_level = "trusted"` 的项目生效（且 bypass flag 也不解锁未受信项目层），Libra 因此不写 project 级。
   - hooks feature 在 0.142.4 默认启用（Stage::Stable），无需也不得写 `[features] hooks = true`。
   - **trust 双重门控（实测 + 源码核对）**：用户级 `$CODEX_HOME/config.toml` `[hooks.state."<hooks.json 绝对路径>:<event_snake>:<group_idx>:<handler_idx>"]`，字段 `enabled`（缺省 true）+ `trusted_hash = "sha256:" + sha256(紧凑、键递归排序的 JSON {"event_name","matcher"?,"hooks":[{"type","command","timeout"(生效值,缺省600),"async":false,"statusMessage"?}]})`。installer 自算 hash 只增删 Libra 自有 entry（带 `# libra-managed codex hook trust entry (AG-19)` 标记注释行），其余字节原样保留（byte-for-byte pin 测试）。**未受信 hook 在 `codex exec` 下静默不执行**（零 stderr 信号），故 `hooks_are_installed` 要求零 trust gap；state key 是位置型（上游 TODO durable id），重装必须按最终文件重算 index 并清理指向本文件的陈旧 Libra key。
   - 安装全部 12 个 canonical provider events：`SessionStart`、`UserPromptSubmit`、`PreToolUse`、`PostToolUse`、`PermissionRequest`、`PreCompact`、`PostCompact`、`Stop`、`Interrupt`、`SessionEnd`、**`SubagentStart`、`SubagentStop`**。其中 `PreToolUse`/`PostToolUse` 共用 `tool-use` verb，`PreCompact`/`PostCompact` 共用 `compaction` verb，Codex 原生 subagent 生命周期分别映射 Libra `SubagentStart`/`SubagentEnd`。安装映射必须与 `CODEX_HOOK_FORWARD_MAP`、用户 hook 文档和 uninstall 规则保持同步。
   - **trust-gap banner（AG-19）**：Codex `SessionStart` ingest 成功后，结构性比较 hooks.json 中 Libra-managed handler 与 `[hooks.state]` 当前 hash，仅当存在未批准 entry 时向 stderr 输出一条 banner（提示 `libra agent enable --agent codex` 刷新）；`enabled=false` 且 hash 匹配是刻意停用，不算 gap。
   - `--force` / `--local-dev` 当前没有公开 CLI surface；不得出现在用户示例中。若未来实现，必须同时挂在 canonical `enable`/`disable` 与 alias `add`/`remove` 上，且只能重写 Libra-managed Codex hook entries，不得删除用户自定义 hook。

3. **安装后的配置证据（2026-07-05 实测记录）**

   - Codex CLI 版本 `codex-cli 0.142.4`；smoke 入口 `codex exec -C <repo> --skip-git-repo-check --sandbox read-only "<短 prompt>" </dev/null`（**stdin 必须重定向**：非 tty 打开的 stdin 会让 exec 永久等待）。hook 触发时 exec transcript 打印 `hook: <EventName>` / `hook: <EventName> Completed`。
   - hook 收到的 stdin payload 为 Claude Code 兼容单行 JSON：`session_id`、`transcript_path`（`$CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl`）、`cwd`、`hook_event_name`、`model`、`permission_mode`，事件特有字段 `prompt`/`turn_id`（UserPromptSubmit）、`tool_name`/`tool_input`/`tool_response`/`tool_use_id`（Pre/PostToolUse）、`stop_hook_active`/`last_assistant_message`（Stop）、`source`（SessionStart：`startup|resume|clear|compact`）。
   - Libra-managed entry 识别规则：必须是 `type: "command"`、已知 forwarded verb 与精确 `hooks codex`（兼容旧 `agent hooks codex`）grammar、`statusMessage: "libra capture"` 标记及精确 timeout/budget 对。卸载和 `[hooks.state]` trust 清理只删这些有持久证据的 handler/state，group 清空才删除，文件永不删除；无标记 legacy/旧 canonical command（包括 `libra`/`libra.exe`）均保留且绝不获得 Libra trust，只有 explicit enable 选择完全相同 binary path 的 matcher-less direct command 时才可迁移。trusted_hash 算法已用两个已知向量外部复现逐字节命中（探测记录：`session_start` 向量 `sha256:11a16641…f6195`）。
   - 保留用户配置断言均有 pin 测试：用户 hooks.json group/handler 结构保留、config.toml 用户字节做前缀精确保留、卸载后 byte-for-byte 还原。

4. **运行 Codex 并自动捕获（已落地）**

   启用后，用户正常运行外部 Codex。Libra 不接管 Codex 进程，也不替 Codex 执行 tool；Codex 在自己的生命周期事件上调用 hook 命令，把事件 JSON 从 stdin 传给 Libra：

   ```bash
   libra hooks codex session-start
   libra hooks codex prompt
   libra hooks codex tool-use
   libra hooks codex permission-request
   libra hooks codex compaction
   libra hooks codex stop
   libra hooks codex session-end
   libra hooks codex subagent-start
   libra hooks codex subagent-end
   ```

   所有 hook 入口（`libra hooks <provider> <verb>` 与隐藏的 `libra agent hooks …`）在 `cli.rs` 完成 argv 解析与 capture deadline 建立后立即分派：跳过 worktree-scope pin、中央 operation 边界（不写 `libra op log`，也不是 `op undo`/`op restore` 目标）、global config schema 策略、auto-upgrade recovery/check 与通用仓库 preflight（durable object-index repair 重放留给下一次普通仓库命令）；capture 打开仓库数据库时与普通仓库命令一致：自动套用待处理 schema migrations（逐版本 claim-first 事务；带 `--capture-budget-ms` deadline 时锁等待受 ≤200ms busy 切片约束，无 deadline 的旧命令仍为 30s；DDL 本身不可被 hook deadline 抢占），并以无路径 `LBR-IO-001` 拒绝较新 Libra 写入的 schema（gemini 拒绝入口的数据库探测同样如此）；capture 状态记录在 capture catalog 与 `refs/libra/traces`。Operation view 仍快照 `reference` 表（含 `traces`），但 `RestoreEngine::restore_references`（`op undo`/`op redo`/`op revert`/`op restore` 及其失败回滚）按 `is_restore_preserved_branch`（`traces`、旧名 `agent-traces`、`intent`、`libra/intent`）保留这些分支的当前行，不回退、不 prune、不从 view 重建；被保留分支与 view 不一致时，发布的 post-view 改用实际 refs facet。

   hook 文件写出的稳定调用面是 `libra hooks codex <verb>`（路由到 AgentTraces 捕获路径 `refs/libra/traces`）；安装器额外写入其受管 `--capture-budget-ms` 参数，`libra agent hooks codex <verb>` 保留为同一路径的内部入口并兼容该参数。provider event 到 Libra lifecycle event 的映射（已固定）：

   | Codex 事件 | Hook 命令 | Libra lifecycle | 最小捕获字段 | 写入边界 |
   |---|---|---|---|---|
   | `SessionStart` | `session-start` | `SessionStart` | `session_id`、`transcript_path`、`cwd`、`model` | upsert `agent_session`，记录 owner/model/transcript path |
   | `UserPromptSubmit` | `prompt` | `TurnStart` | `session_id`、`turn_id`、`prompt`、`transcript_path` | 追加 session event，允许 prompt 摘要进入 metadata |
   | `PreToolUse` | `tool-use` | `ToolUse` | `tool_name`、`tool_input`、`tool_use_id`、`cwd` | 进入共同 capture coordinator，刷新 tool-use lifecycle |
   | `PostToolUse` | `tool-use` | `ToolUse` | `tool_name`、`tool_use_id`、`tool_input`、`cwd` | 只把 `apply_patch` / `Write` / `Edit` 归入文件变更集 |
   | `PermissionRequest` | `permission-request` | `PermissionRequest` | `session_id`、`cwd`、`permission_mode` | 进入共同 capture coordinator，记录 permission lifecycle |
   | `PreCompact` | `compaction` | `Compaction` | `session_id`、`transcript_path`、`cwd` | 进入共同 capture coordinator，记录 compaction lifecycle |
   | `PostCompact` | `compaction` | `CompactionCompleted` | `session_id`、`transcript_path`、`cwd` | 进入共同 capture coordinator，记录 compaction completion |
   | `Stop` | `stop` | `TurnEnd` | `session_id`、`turn_id`、`transcript_path` | 形成 checkpoint 边界，触发 transcript 增量读取 |
   | `Interrupt` | `stop` | `TurnInterrupted` | `session_id`、`turn_id`、`cwd` | 仅记录中断，不产生正常完成 checkpoint；3s/2000ms |
   | `SessionEnd` | `session-end` | `SessionEnd` | `session_id`、`transcript_path`、`cwd` | 形成 terminal checkpoint/pending-finalizer 边界 |
   | `SubagentStart` | `subagent-start` | `SubagentStart` | `session_id`、`cwd` | 记入 session `subagent_events` metadata（capped） |
   | `SubagentStop` | `subagent-end` | `SubagentEnd` | `session_id`、`cwd` | 记入 session `subagent_events` metadata 并**（A0-02 已实现）**物化独立 `scope='subagent'` checkpoint（`parent_checkpoint_id` 链回最近 committed checkpoint） |

5. **Transcript 读取与解析**

   `transcript_path` 可以来自 hook payload 的绝对路径，也可以由 `session_id` 反查 `CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl`。读取只允许发生在显式 detail/transcript 路径、`--allow-raw` raw 路径、checkpoint 写入或 rewind/export 需要时；默认 list/status 不读完整 transcript。

   解析器的最小职责是：按 JSONL 行 offset 计算增量；从 user `input_text` 提取 prompt；从 `apply_patch` custom tool call 提取新增/修改/删除文件；从 `event_msg.token_count` 计算 token delta；portable export/restore 时剥离 `encrypted_content` 与 compaction-only 历史。解析失败可以把 extractor 标成 `partial`，但路径越界、非 UTF-8/JSON envelope、redaction 失败、size cap 超限、写入 checkpoint 失败必须 fail-closed。

6. **持久化、查看与同步**

   lifecycle event 与 transcript bytes 经过 validation、owner filtering、path safety、redaction、size/chunk limit 和 audit 后，才允许写入 `agent_session`、`agent_checkpoint`、`agent_usage_stats`，并把 transcript/checkpoint blob 挂到 `refs/libra/traces` 与 `object_index`。一次 Codex 会话产生数据后，用户用以下命令查看和同步捕获结果：

   ```bash
   libra agent doctor
   libra agent session list --agent codex
   libra agent session show <session_id>
   libra agent checkpoint list
   libra agent checkpoint show <checkpoint_id>
   libra agent push
   ```

   默认 `session list/show` 与 `checkpoint list` 只展示 metadata 摘要；默认 `checkpoint show` 只展示固定安全结构摘要，不读取 metadata 或 object OID。两者都不自动展示 raw prompt、context、stderr 或完整 transcript；需要 redacted detail 的命令必须显式声明（受 cap/streaming/redaction 约束）；需要未脱敏 raw 的命令必须 `--allow-raw` 并写 audit log。

7. **停用与移除（已落地）**

   canonical 停用命令是 `disable`，`remove` 只是兼容别名：

   ```bash
   libra agent disable --agent codex
   libra agent remove codex
   ```

   停用只移除拥有上述持久证据的 Libra-managed Codex hook entry（以及 Libra 写入的 `[hooks.state]` trust 记录，带标记注释的自有 section）；不以 command substring 认领，也不删除未标记 custom command、其它用户 Codex 配置（byte-for-byte pin 测试），更不删除已经捕获的 `agent_session`、`agent_checkpoint`、`refs/libra/traces` 数据。停用后 `libra agent list --json` 显示 `registered=true`、`hook_installable=true`、`installed=false`。历史数据清理仍走 `libra agent clean` / retention / GC 策略。

8. **消费与执行边界**

   `session`、`checkpoint`、`doctor`、`push`、`rewind` 可以消费捕获到的 Codex 数据；`review` / `investigate` 可以把这些数据作为 evidence/provenance。任何 fix、workspace mutation、tool approval 或 sandbox 执行仍必须进入内部 `libra code` AgentRuntime，不能由 observed Codex 捕获路径直接执行。

明确不属于 `libra agent` 改进方案的范围：

- 不实现或迁移内部 `libra code` 的 turn state、runtime replay truth、WebSocket/Web API control plane、MCP stdio command；这些由 `docs/development/internal/code-agent-runtime.md` 与 [`code.md`](code.md) 的 C6 边界承接。当前 `docs/development/mcp.md` 不在工作区，不能作为本计划事实源。
- 不把 `libra agent` 设计成 Git 兼容命令，也不要求与 entire 的 subcommand+stdio 传输 wire-compatible；只对齐能力语义、schema、checkpoint/export 形状和安全边界。
- 不复活 `claudecode` provider；第一批 observed external-agent slug / hook provider 只允许 `claude-code`、`codex`、`opencode`。
- 不允许 unknown / preview / external agent kind 直接写入 `agent_session.agent_kind` CHECK enum；未知类型进入 quarantine/unsupported。
- 不默认读取、展示、上传或导出完整 raw transcript/prompt/context/stderr；raw 访问必须显式授权并写 audit log。

## 命令实现目标

`libra agent` 的目标是管理 Libra 外部代理捕获能力，包括安装/移除 provider hooks、查看会话与 checkpoint 状态、输出只读诊断信息，以及把 `refs/libra/traces` 推送到远端。该命令服务于 Agent 运行记录和外部工具接入，不对应 Git 原生命令。

## 对比 Git 与兼容性

- 兼容级别：`intentionally-different`。Libra external-agent capture extension, not a Git command

- 该命令或行为属于 Libra 扩展/有意差异；重点是清晰边界、结构化输出和可测试错误，而不是 Git 完全同形。

## 独立分析结论（11 维度）

> 本表是本文档 11 维度独立分析结论的**唯一事实源**。后续章节只能引用本表，不再维护第二张 11 维度评审表；任何对结论、评级或实施门禁的修改都必须直接更新本表。

| 维度 | 评级 | 解释 | 唯一结论 | 必须落到实施的门禁 / 证据 |
|---|---|---|---|---|
| 合理性 | ✅ 合理 | 目标与现有命令分工一致：外部 Agent 捕获、hook、transcript 和 checkpoint 归 `libra agent`；受控执行、approval、sandbox 和 workspace mutation 归 `libra code`。因此方向成立，风险主要是实现时把 observed external agent 边界外扩。 | `libra agent` 继续做外部 Agent 捕获，`libra code` 继续做内部受控 AgentRuntime，边界符合当前源码和 Gate 8 方向；observed external agent 只能提供 transcript、hook event、findings、provenance。 | Gate 8 任何任务不得把 observed external agent 变成 mutating executor；fix、workspace mutation、tool approval、sandbox 执行只能桥接内部 AgentRuntime。 |
| 可行性 | ✅ 合理 | 已有基础设施支撑分阶段交付；关键安全、修复、并发和 workflow 能力虽仍是净新建，但本文已把它们拆成独立 AG 卡、前置依赖和降级形态。执行 `libra agent` 外部捕获计划不要求先完成完整内部 AgentRuntime / Web-only 迁移；真正的硬前置只出现在 AG-22 / AG-23 的 mutating fix/action 路径。 | 已有 `AgentKind`、`ObservedAgent`、hook dispatcher、RPC v1、checkpoint writer；settings gate、stderr 捕获、doctor repair、prune 并发保护、review / investigate 命令层按 AG-18/AG-20/AG-22/AG-23 净新建交付。AG-22 / AG-23 拆成 read-only workflow 与 mutating fix bridge 两层：read-only review/investigate 启动的是**外部 agent 进程**（Claude Code/Codex/OpenCode），其并发 fan-out 依赖 AG-18 external RPC spawn 能力 + workspace 隔离，**不是**内部 `SubAgentDispatcher::dispatch_batch`；`materialize_isolated_workspace`（`sub_agent_dispatcher.rs:738`）可作为 workspace 隔离 helper 复用候选，但须在 AG-22/AG-23 中明确抽取边界。fix/action 必须等待内部 serialized fix 入口经源码确认。 | 分阶段落地：AG-16 / AG-18 先冻结 capability 与安全 contract，AG-19 / AG-20 再接 writer。AG-22 / AG-23 若 fix bridge 未就绪，只能发布 read-only findings/provenance/manual attach；不得暗示 `--fix` 可用。完整 `docs/development/internal/code-agent-runtime.md` 内部迁移计划不是本文整体前置，只在 mutating fix/action 桥接时成为硬前置。 |
| 完整性 | ✅ 合理 | 主流程覆盖面足够支撑方案拆分；本文已把版本、迁移、崩溃恢复、分页、资源预算、超时重试、合规、测试 target、DoD、settings、migration、错误码、release/rollback 固化为强制门禁。门禁是落地输入，不等同于当前代码已满足。 | 主路径覆盖 capability contract、CLI、RPC、lifecycle、checkpoint/export、review/investigate；schema versioning、migration/backfill/rollback、crash recovery、分页、资源预算、超时重试和索引门禁均已在本文冻结为 AG-18/AG-20/AG-24a/AG-24 输入。D1/R2 agent capture mirror 本身**已生效**（`libra cloud sync`/`restore`）；普通 checkpoint retention 的 D1 prune tombstone/catalog 删除和 session erasure tombstone/catalog 删除均已生效（plan-20260714 PD-03，restore 双向 tombstone 优先）。仍 deferred 的只有 R2 payload 物理删除。 | 保留已补的 `AgentKind` 命名映射、资源预算、超时重试、分页复合索引、DoD、settings、migration、错误码和 release/rollback 要求；AG-20 必须有 crash recovery 矩阵、分页契约、migration/backfill/rollback 证据；AG-24a 必须落地合规实现与测试，AG-24 必须逐项证明本文门禁已有测试/文档/延后说明。 |
| 安全性 | ✅ 合理 | 2026-06-17 基线曾存在外部 binary PATH 信任、env/stderr 继承、provenance 缺失和 redaction 绕过风险；AG-18/AG-19/AG-20 已把这些风险收束为 fail-closed 安全门禁。 | 当前 `libra-agent-*` external RPC 默认受 settings gate 保护，spawn 使用 `env_clear` + allowlist，stderr 捕获后 cap/redaction，内置 slug 仿冒 skip/fail-closed，provenance 记录 sha256/device/inode/mtime 并在 spawn 前复验；hook ingest 在写入前 redaction，checkpoint/export 读取 raw 时走 `--allow-raw` + append-only audit。 | env 默认 fail-closed：`env_clear` + allowlist；stderr 捕获、截断、redaction；provenance 使用受信目录或 sha256 登记并缓解 TOCTOU；内置 slug skip-and-log；raw hook input 不得落盘；checkpoint/raw export 必须保留 audit 与 bounded read。exec-bit 已实现，勿重做。 |
| 功能正确性与接口兼容性 | ✅ 合理 | 命名和 wire 形状差异已被明确列为契约问题，而不是隐含假设：返回字段、DB 列、RPC v1/v2 capability 形状、CLI slug 和 SQL enum 的差异都已有映射、版本轴、alias parity 与 schema pin 要求。 | `append_checkpoint_commit` 返回字段是 `commit_hash`，写 DB 列时才对应 `traces_commit`；RPC v1 `capabilities` method 与 v2 `info.capabilities` 同名异构；SQL `agent_kind` 用 snake_case，CLI slug 用 kebab-case，转换由 `AgentKind` 四个 match 函数负责。 | `list` / `add` / `remove` 只是 `status` / `enable` / `disable` alias，必须同语义、同退出码、同 JSON；RPC v1/v2 协商和错误语义见版本兼容矩阵；所有 `--json` 字段加 schema pin test；命名映射必须满足 CLI、DB、JSON、docs、测试 round-trip。 |
| 数据流与控制流正确性 | ✅ 合理 | parser -> normalized event -> validation/redaction -> writer 的分层方向正确；非原子写序带来的 ref/catalog 窗口已被固化为 5 阶段 crash window、幂等重试、doctor repair 和 prune 并发保护要求。 | 真实 checkpoint 写序是 blob/tree -> `object_index` enqueue -> ref CAS -> `agent_checkpoint` INSERT -> 用户输出，其中 ref 已提升但 DB 行未 INSERT 是高风险窗口。本文已把窗口 A（loose object）和窗口 B（catalog-vs-ref）分别纳入 AG-20 并发测试与修复策略。 | 固化 5 阶段 crash window；doctor repair 覆盖 DB 行缺对象、ref 可达无 catalog、`object_index` 缺索引三类；ref CAS 冲突必须可重试；prune 并发保护区分 loose-object 窗口和 catalog-vs-ref 窗口；redaction 失败必须 fail-closed。 |
| 性能与效率 | ✅ 合理 | 性能风险已被转化为固定数值和可验证证据：默认分页、cap、keyset cursor、复合索引、lazy transcript、streaming/chunk reader、bounded RPC/review sink 均已有明确门禁。 | `session list` 当前仍有硬编码 LIMIT 200；大 transcript 默认读取、review sink、RPC stdout/stderr 都可能出现 unbounded 行为；keyset cursor 若无复合索引会退化成全表排序。方案要求替换硬编码 LIMIT，并通过 migration + `EXPLAIN QUERY PLAN` + instrumented reader 证明默认路径有界。 | `session list` / `checkpoint list` 默认 `--limit 50`、cap 500、keyset cursor、page envelope；添加 `agent_session(started_at DESC, id DESC)` 和 `agent_checkpoint(created_at DESC, checkpoint_id DESC)` 复合索引并用 `EXPLAIN QUERY PLAN` 验证；detail 才读 transcript；large transcript / zstd / chunk streaming；review sink 和 RPC reader bounded。 |
| 可靠性与容错性 | ✅ 合理 | extractor partial、写入 fail-closed、terminal state、timeout/cancel cleanup、DB UPSERT/探测和 doctor repair 已被明确分层；因此方案在可靠性上合理，但落地 PR 必须用测试证明每条 fail-open/fail-closed 分类。 | extractor 可 fail-open 并标 partial；写入、rewind、hook install/uninstall、external launch/fix 必须 fail-closed。当前 doctor 只读且仅查一类 orphan；`agent_checkpoint` INSERT 无 `ON CONFLICT`，崩溃重放会主键冲突。 | 冻结 external RPC、hook ingest、checkpoint write、review/investigate terminal-state 枚举；object 写已幂等，DB INSERT 必须探测或 UPSERT；timeout/cancel 必须释放进程、reader、lock、lease、pending turn；redaction 失败列入 fail-closed；doctor repair 是净新建交付。 |
| 兼容性与互操作性 | ✅ 合理 | 本文已明确 Libra 追求 capability/schema/checkpoint 语义 parity，而非 entire wire-compatible；JSON-RPC 传输、legacy reader/writer 非对称和第一批 supported roster 都被标为设计选择并要求 schema/fixture 守卫。 | Libra 保留 JSON-RPC 传输，不照搬 entire subcommand+stdio，是设计差异；兼容目标是 capability/schema/checkpoint 语义 parity，不是 wire-compatible。legacy reader/writer 方向必须逐项写死，避免「有意差异」退化为「过时」。 | 用户输出和文档必须说明 capability parity, transport differs；E4 legacy content_hash/model/session_id/.zst 仅按方向兼容，writer 不输出 legacy 形态；第一批 supported roster 固定为 `claude-code`/`codex`/`opencode`，Gemini/Cursor/Copilot/FactoryAI 不得作为 supported 暴露；E9 parity 复跑须记录日期和基线。 |
| 可扩展性与可维护性 | ✅ 合理 | closed enum + SQL CHECK 的同步成本已通过 `AgentKind` keyed registry、capability matrix、architecture guard 和跨文档同步矩阵收束为单一维护流程；新增 provider 不再依赖分散手工更新。 | closed enum + SQL CHECK 有利于稳定，但新增 agent 需要同步 enum、DB CHECK、docs、schema tests、capability registry；registry 单一入口和守卫断言必须明确。本文规定 registry 是唯一事实源，并禁止 provider parser 直接依赖 checkpoint writer、command handler 或 mutating AgentRuntime 模块。 | 以 `AgentKind` 为 key 定义静态 capability registry；新增 AgentKind 必须同步 SQL CHECK、docs、schema tests、architecture guard；守卫断言 `AgentKind` 变体集合、`agent_session.agent_kind` CHECK 列表、本文 roster 三者一致。 |
| 合规性与标准符合性 | ✅ 合理 | retention、erasure、raw export 授权、append-only audit、redaction report、本地删除一致性与 cloud mirror 条件边界均已固化为可执行规格；方案不再把 redaction 误当作完整合规。 | transcript retention、删除权、raw export 授权、audit log 不可变性和 redaction report 已在本文固化；普通 checkpoint retention 已传播 D1 prune fence 并删除远端 capture catalog 行。session erasure tombstone 已传播 D1（plan-20260714 PD-03）；R2 物理删除仍待建。 | 落地 retention / GC、删除一致性矩阵、redaction report、raw `--allow-raw` 显式授权；audit log 必须 append-only，字段包含 actor、scope、raw/detail 标志、redaction summary、object ids、reason；session erasure tombstone 传播已落地（sync 发布 + restore tombstone 优先）；文档不得把 tombstone/catalog 删除误写成 R2 物理删除（R2 payload 删除仍 deferred）。 |

**总体结论**：文档方向、边界和落地门禁均已达到“合理”评级；AG-18/AG-20/AG-22/AG-23/AG-24a/AG-24 已按本文门禁补齐实现证据（schema 版本、env fail-closed、provenance、crash recovery、分页、合规），后续重点是通过测试与文档守卫防止「有意差异」退化为「过时」。

**评级门禁闭环核对（证据 checklist，不是第二张 11 维度评审表）**：

> 目的：逐项确认上表最后一列是否足以支撑 `✅ 合理` 评级。若下表任一“必须证据”未在对应 AG PR 中落地，该维度仍可作为方案设计保持合理，但该 PR 不得宣称对应维度的实现已经闭环。

| 维度 | 门禁是否足以支撑 `✅ 合理` | 必须随实现提交的证据 |
|---|---|---|
| 合理性 | 满足。边界已经限定为 external-agent capture，mutating executor 只能桥接内部 AgentRuntime。 | architecture guard 证明 observed-agent provider 不 import mutating AgentRuntime / checkpoint writer；DF-03 的 review admission 与 no-runtime fallback 证明外部 findings 不会绕过 approval/sandbox。 |
| 可行性 | 满足。AG-16~AG-24a 已拆分依赖、降级形态和 hard prerequisite，read-only 与 mutating fix 分层清楚。 | PR DoD 标明 read-only、admission-only 或 fix-ready；DF-09 已将固定 review request 交给既有 runtime，并以四类 outcome 测试钉住 approval/sandbox/tool execution 与 patch gate。 |
| 完整性 | 满足。主路径、settings、migration、错误码、release/rollback、测试 target 已被列为 Gate 8 输入。 | AG PR checklist 包含 docs/tests/compat/release notes/rollback；AG-24a 提供合规实现证据，AG-24 逐行核对“落地执行补充规格”和测试矩阵，没有证据的项必须写延后原因与重启条件。 |
| 安全性 | 满足。所有已知外部输入攻击面都有 fail-closed 门禁和禁用默认值。 | fake binary 证明 env secret 不透传；stderr flood 只输出 redacted/truncated 摘要；built-in slug impersonation 被拒绝；provenance mismatch 进入 quarantine；**checkpoint writer 只接受 `RedactedBytes`**（G4：`CheckpointCommitParams` 的 metadata/transcript/lifecycle/redaction_report 四入参均为 `RedactedBytes` newtype，`&[u8]` 在类型层面无法进 checkpoint sink）；uploader 依赖 writer 的 `RedactedBytes` 保证（按 `object_index` OID 上传已 redacted 对象，不独立收字节）；`RedactedSink` trait 仍为将来 uploader 抽象保留的占位（未接入生产路径）。 |
| 功能正确性与接口兼容性 | 满足。命名映射、版本轴、alias parity、RPC v1/v2 同名异构均已被契约化。 | schema snapshot 固定 `--json` 字段；round-trip 覆盖 CLI slug ↔ DB snake_case ↔ JSON；RPC v1 `capabilities.methods[]` 与 v2 `info.capabilities` 双形状协商测试；alias 与 canonical 同语义/退出码/JSON。 |
| 数据流与控制流正确性 | 满足。真实写序、窗口 A/B、doctor repair 和 prune 并发保护已明确。 | deterministic crash/retry 测试覆盖 blob/tree、`object_index`、ref CAS、DB INSERT、用户输出五阶段；doctor repair 覆盖 DB 缺对象、ref 可达无 catalog、`object_index` 缺索引；prune A/B 并发测试。 |
| 性能与效率 | 满足。分页、索引、lazy IO、bounded sink 均有固定数值和验证方式。 | `EXPLAIN QUERY PLAN` 命中复合索引；instrumented reader 证明默认 list/show 不读 transcript；49 MiB transcript 和 `.zst` 只在 explicit detail/transcript 路径 streaming；RPC/review sink cap 测试。 |
| 可靠性与容错性 | 满足。fail-open/fail-closed 分类、terminal state、timeout/cancel cleanup、UPSERT/doctor repair 已明确。 | error/timeout/cancel 测试断言释放进程、reader、lock、lease、pending turn；checkpoint replay 不主键冲突；redaction/path/UTF-8/JSON 失败不写 raw fallback；doctor repair 幂等。 |
| 兼容性与互操作性 | 满足。明确 parity-compatible 而非 wire-compatible，legacy reader/writer 非对称已写死。 | fixture 覆盖 bare `content_hash`、missing `model`、裸 UUID `session_id`、`.zst`；writer snapshot 证明只输出新格式；文档和 JSON 输出说明 transport differs / capability parity。 |
| 可扩展性与可维护性 | 满足。`AgentKind` keyed registry、SQL CHECK、docs、schema tests、architecture guard 形成单一维护闭环。 | guard 比对 `AgentKind::all()`、SQL CHECK、registry、first-batch roster；新增 provider PR 必须同步 docs/migration/tests；provider modules 禁止 import command handlers、checkpoint writer、mutating runtime。 |
| 合规性与标准符合性 | 满足。retention、erasure、raw export、audit、redaction report、本地/cloud 条件边界已成可执行规格。 | GC/erasure 测试证明重写 `refs/libra/traces` + 删除 DB/object_index；raw export 必写 append-only audit；redaction report 不含原文；普通 checkpoint retention 的 D1 prune fence/catalog 删除与 session erasure tombstone 传播（PD-03）均已实现；R2 物理删除仍 deferred，release notes 写明 R2 payload 不物理删除即可。 |

本次核对结论：上表 11 个维度的门禁/证据均已满足 `✅ 合理` 的文档评级要求；剩余风险属于实现交付与验证工作，必须按对应 AG 卡落地，不能用“方案合理”替代测试或迁移证据。

> **维护规则**：本节是唯一 11 维度结论表。下文「实现基线」「独立核对备注」「强制补强项」「Gate 8 阶段」只能提供证据、任务和测试要求，不得再新增或维护第二张 11 维度结论表。

**本轮补强决策（2026-06-21）：**

1. `docs/development/internal/code-agent-runtime.md` 是内部 `libra code` AgentRuntime / Web-only 迁移事实源，**不是**执行本文 AG-16~AG-24a 外部捕获面的整体前置。`libra agent` 的 capability、hook、checkpoint/export、doctor、pagination、redaction、retention、read-only review/investigate 可独立推进；只有 mutating fix/action 需要该文档提供 serialized fix bridge 源码锚点。
2. AG-22 / AG-23 必须拆分发布能力：read-only review/investigate（findings/provenance/manual attach）可以先落地；`--fix`、workspace mutation、tool execution、sandbox/approval 只能在 `docs/development/internal/code-agent-runtime.md` 给出并实现 serialized fix bridge 后启用。
3. `agent_session` / `agent_checkpoint` 的 D1 mirror **已默认生效**（`libra cloud sync` upsert，`libra cloud restore` 读回；M5 同步往返 subagent claim/revision/link companion，`agent_usage_stats` 仍无 mirror）。普通 checkpoint retention 已传播耐久 D1 prune tombstone，并从远端 capture catalog 删除 checkpoint/revision/link；session erasure tombstone 传播与 catalog 删除亦已落地。`libra cloud restore` 是**双向 tombstone 优先**：远端 tombstone 与本机 `agent_import_tombstone` 都在 restore 事务内过滤（本机 erase 之后、下一次 sync 之前从旧镜像 restore 也不会复活），schema 触发器为兜底。**仍 deferred 的只有 R2 物理删除**——已擦除内容的 payload 仍存在于 R2，未见过该 tombstone 的另一台机器仍可从镜像取回，因此 erase 不构成跨机不可逆删除。
4. 外部 binary provenance 的 TOCTOU 缓解必须按平台能力分层实现：支持 `fexecve` / `O_EXEC` 的平台优先使用同一文件句柄派生；不支持的平台必须用受信目录、canonical path、父目录权限校验、hash + device/inode revalidation、absolute-path spawn 和 quarantine 降低竞态，不能声称完全消除 TOCTOU。
5. 2026-07-03 复核确认：`docs/development/agent.md` 已不在工作区，内部计划当前路径为 `docs/development/internal/code-agent-runtime.md`；本文不得再引用 `docs/development/web-only.md`、`docs/development/code-agent-runtime.md` 或 `../agent.md` 作为可点击事实源。

## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/agent/checkpoint.rs`、`src/command/agent/clean.rs`、`src/command/agent/doctor.rs`、`src/command/agent/hooks.rs`、`src/command/agent/list.rs`、`src/command/agent/mod.rs`、`src/command/agent/push.rs`、`src/command/agent/rpc.rs`、`src/command/agent/session.rs`、`src/command/agent/status.rs`，以及顶层 `review` / `investigate` 命令实现 `src/command/agent/review.rs`、`src/command/agent/investigate.rs`。参数/子命令类型包括：`AgentHooksSubcommand`、`AgentArgs`、`AgentSubcommand`、`ListArgs`、`StatusArgs`、`EnableArgs`、`DisableArgs`、`AddRemoveArgs`、`CleanArgs`、`DoctorArgs`、`PushArgs`、`CheckpointSubcommand`、`CheckpointListArgs`、`CheckpointShowArgs`、`CheckpointExportArgs`、`CheckpointRewindArgs`、`SessionSubcommand`、`SessionListArgs`、`SessionShowArgs`、`SessionStopArgs`、`SessionResumeArgs`、`SessionPromoteArgs`、`SessionDeriveToolCallsArgs`、`AgentRpcSubcommand`、`AgentRpcListArgs`、`AgentRpcInvokeArgs`、`AgentRpcTrustArgs`；输出、错误或状态类型包括：`HookCommandKind`；主要执行函数包括：`execute_safe`。
- 捕获实现分层：观测 adapter 在 `src/internal/ai/observed_agents/`（`adapter.rs` 的 `ObservedAgent`、能力访问器、`live_capture.rs` 的 crate-internal `LiveCaptureProvider` live-capture policy port（经 `live_capture_for` 唯一 lookup）、`TranscriptTruncator`/`TranscriptChunker` optional traits、`AgentKind`；`capability.rs` 的 `DeclaredAgentCaps`；`registry.rs` 的 first-batch matrix；`rpc.rs` 的 external `libra-agent-*`；`redaction.rs`；`compliance.rs`；`builtin/`）；hook 生命周期在 `src/internal/ai/hooks/`（`lifecycle.rs` 的 `LifecycleEventKind`、`runtime.rs` 的共享入口与目标分派、`intent.rs` 的 legacy AiIntent writer、`providers/{claude,codex,opencode}` 第一批 provider，`gemini` 仅保留 legacy uninstall/data 兼容）；AgentTraces 管线在 `capture/live_pipeline.rs`，committed／subagent checkpoint writers 在 `capture/live_checkpoint.rs`；受管 hook 的 cwd/replay-key 绑定 helper 在 `capture/scope_binding.rs`，共享 live 边界（执行期限、session id、只读期限、窄化 envelope、hash-kind preflight、ingest span 与 scoped 只读 probe）在 `capture/live.rs`；checkpoint 写入在 `src/internal/ai/history.rs`（`HistoryManager::append_checkpoint_commit`、`prune_checkpoint_commits`、`erase_session_local`）。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据；AI 路径会读写 session、checkpoint、thread graph 或 agent profile 状态。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/agent/*.rs"]
    B --> C["参数模型<br/>AgentHooksSubcommand / AgentArgs / AgentSubcommand"]
    C --> D["执行路径<br/>execute_safe"]
    D --> E["底层对象<br/>.libra/libra.db / Storage / StorageExt / Branch"]
    D --> F["输出与错误<br/>HookCommandKind"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：agent checkpoint（Agent 运行快照、回放和 transcript 截断输入）；Agent profile / runtime 对象（外部代理、hook、权限和运行状态）；session/thread store（AI 会话、线程、事件和恢复状态）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`Storage` / `StorageExt`（对象存储抽象，覆盖本地、remote 和 publish 存储）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Commit`（提交对象、父提交关系和提交消息载荷）；`Tree`（由索引或对象遍历生成的目录树对象）；`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`ClientStorage`（本地/分层对象存储读写入口）；`LocalStorage`（本地对象或发布存储根目录）；`DatabaseConnection`（SeaORM 数据库连接）。**注意**：`agent_session` / `agent_checkpoint` / `agent_usage_stats` 三表只有 raw SQL（migration `2026050303_agent_capture.sql` 等），**没有 Sea-ORM entity**，扩展字段走 metadata blob 或新 migration。
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-02-05 `ab75c7f2`（`Introduce AI Agent Infrastructure (#187)`）：基础实现节点：Introduce AI Agent Infrastructure (#187)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-05 `fa450e91`（`feat(agent): support promoted transcript truncation`）：功能演进：support promoted transcript truncation；该节点扩展了当前命令可用的参数或行为。
- 2026-06-05 `8761159f`（`feat(agent): install hooks for the 5 promoted external agents`）：功能演进：install hooks for the 5 promoted external agents；该节点扩展了当前命令可用的参数或行为。
- 2026-06-01 `4aab5988`（`fix(agent): extract checkpoint transcripts`）：实现修正：extract checkpoint transcripts；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-06-05 `15e51a85`（`docs(agent): sync agent.md with the 7-agent hook matrix and rewind truncation`）：文档与兼容口径：sync agent.md with the 7-agent hook matrix and rewind truncation；当前文档按该节点之后的实现状态校准。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/agent.md`。
- Synopsis：`libra agent <status|list|enable|add|disable|remove|session|checkpoint|clean|doctor|push|rpc>`。
- 公开参数/子命令包括：`status`、`list`、`enable [--agent <NAME>...]`、`add <NAME>...`、`disable [--agent <NAME>...]`、`remove <NAME>...`、`session <list|show|stop|resume|promote|derive-tool-calls>`、`checkpoint <list|show|export|rewind>`、`clean [--all|--gc] [--retention-days <DAYS>]`、`doctor [--repair]`、`push [--remote <NAME>] [--force-rewrite]`、`rpc <list|invoke|trust|untrust>`（隐藏的 `hooks` 子命令供已安装的 provider hook 内部调用）。
- 当前源码已注册 `AgentKind`：`ClaudeCode`、`Cursor`、`Codex`、`Gemini`、`OpenCode`、`Copilot`、`FactoryAi`、`Grok`、`Hermes`、`Pi`（10 类，`observed_agents/adapter.rs`；`Pi` 自 PI-06 起为 supported、hook-installable），这是实现基线和迁移事实，不等于本文第一批 supported roster。当前 public supported roster 由 `observed_agents/registry.rs::supported_slugs()` 派生为 `claude-code` / `codex` / `opencode` / `grok` / `hermes` / `pi`；其中第一批 `claude-code` / `codex` / `opencode` 均为 hook-installable、transcript-readable、launchable review/investigate，`grok`、`hermes` 与 `pi` 为第一批之外的 supported、hook-installable，不是 review/investigate 启动器；其中 `pi` 的通用 transcript reader 保持关闭（`transcript_readable=false`），其会话内容由 PI-35 的有界会话源（hook 采集）与 PI-10 的显式 import 读取。`gemini`、`cursor`、`copilot`、`factory-ai` 在 capability matrix 中保持 unsupported / not hook-installable / not launchable；`gemini` 仅保留 remove/disable 的 uninstall-only 兼容通道。

> **当前安全现状（AG-18/AG-19/AG-20/AG-24a 后）**：external RPC 默认受 `agent.external_agents.enabled` settings gate 保护；`libra-agent-*` spawn 使用 `env_clear()` + allowlist，stderr/stdout 被捕获、cap、redact，内置 slug 仿冒被 skip/fail-closed，受信 binary 以 sha256/device/inode/mtime provenance 复验。hook ingest 先经 `capture::ingress::CaptureIngressCommand` 执行 1 MiB、UTF-8、空输入、JSON、envelope 校验，并将 reported cwd 与 transcript path 分别限制为 4096 bytes，再由 provider parser 降为 normalized lifecycle event；随后才进入 owner filtering/redaction/checkpoint writer。ingress 在任何 catalog/checkpoint side effect 前完成且不持有 DB/ref/store。raw checkpoint export 必须 `--allow-raw --raw` 并写入 append-only `agent_audit_log`。fd-based exec 仍是显式延期的 TOCTOU 强化项；当前实现采用 canonical path + 父目录权限 + hash/device/inode/mtime 复验 + absolute-path spawn 的 best-effort mitigation。

### Session Capture 通用协调层（ACF）

Agent Capture 的唯一持久化路径按下列边界流动；这是 live hook 与 historical
import 共同消费的实现约束，而不是新的 provider framework：

```text
provider adapter
  → validated ingress + pure lifecycle reducer
  → CaptureCoordinator
  → authorized snapshot / catalog port / checkpoint-store port
```

- provider adapter 只做来源探测、原生事件解析、原生 transcript source 能力投影；它不得直接写 SQL、ref、`HistoryManager` 或 doctor 状态。ingress 先完成有界 frame/envelope 校验；replay identity 仅来自 provider-native scalar id 的 keyed HMAC，缺 id 时不作语义 payload fallback。
- reducer 只从 durable state、normalized event 与注入的时间/政策产生 typed action。它不读 clock、文件系统、DB、ref 或 provider identity；Unix-seconds deadline 比较只是 advisory guard，runtime 的 monotonic `CaptureDeadline` 才是 I/O/mutation 边界的权威期限。catalog 的 scope/fence、receipt 和 revision precondition 在任何 store side effect 前验证。
- 旧 `HookTarget::AiIntent` session JSON 仍有 `transition_phase` 作为 UI `SessionPhase` 投影；它不决定 durable `agent_session` state/checkpoint action，不属于第二套 capture reducer。
- snapshot 只从已授权的 `TranscriptSource` 读取。historical import 的 descriptor-pinned helper 以持有的 source FD 作为 stdin capability；其有界、可取消并可 reap 的 control 只含固定 enum、上限和固定长度 commitment，绝不携带 locator、provider/session ID、repository/storage path、现有 metadata 或 raw bytes。它只作一次有界读取，立即把 bytes 交给共享 snapshot，绝不 reopen 或第二次完整读取；它不是第二条 catalog/checkpoint 持久化路径。父端完成 root/storage/scope/workspace-fence 复核后，才把瞬态 source preimage 变成 repository-keyed、domain-separated `source/hmac-v2/<64 lower-hex>` commitment；raw source 与未加钥 SHA 只可在受限本地读取/脱敏边界中存在。V2 可携带的 snapshot digest 是对 redacted snapshot content 使用独立 domain 的 repository-keyed `source/hmac-v2/<64 lower-hex>` commitment；helper 的瞬态 SHA-256 绝不持久化。bare 或带标签的未加钥 SHA 只可作为不可变 legacy proof 读取，绝不进入 V2 或 cloud。V1 仅在 exact scoped proof、committed/quiescent identity/catalog/repair marker 同时成立时原子迁移，否则保持 V1 且不创建并行 V2。catalog、checkpoint、marker、日志和诊断只接收 `RedactedBytes`、安全投影、该 commitment 或固定枚举的阶段信息。
- `CheckpointStore` façade（`capture/checkpoint.rs`）只接受 sealed `CheckpointWriteRequest`（redacted snapshot、scope、marker generation、`TracesTxnExtra`、deadline），返回 typed `CheckpointWriteOutcome`，不暴露 ref topology。`HistoryManager` 的 append 失败以 typed cause 分类（`CheckpointAppendConflict::{RefCasExhausted, MarkerFenced}`、`CheckpointCompanionTransactionFailed`），不靠错误文字匹配；ref CAS 与 catalog/coverage companion 在同一 transaction 中回滚。objects 已写入后的失败（CAS、companion、cleanup）恢复路径固定为 cleanup_pending marker → `libra agent doctor --repair` → replay；只有 objects 尚未写入的失败才走普通 marker retirement。coverage 已全覆盖的 no-op replay（live 与 OpenCode）不经 `write`，而经 `TracesCheckpointStore::settle_committed_replay_without_write` 退役本 action 的 ordinary marker：无 durable row 时不触碰（可能属于在途 writer），`cleanup_pending` marker 保留并返回可重试错误直到 `libra agent doctor --repair`，因此最终状态不再取决于是否存在 provider transcript。runtime 不直接调用 append 或 marker 注册／清理／prune。
- `CaptureCoordinator` 固定 catalog reservation → checkpoint store → terminal receipt 的顺序；snapshot 由 live/import 入口经 `CaptureSnapshotService` 取得并以 sealed payload 交给 checkpoint store，coordinator 本身不读取 provider source。`CaptureFinalizePolicy` 只携带绝对 deadline、sync/deferrable mode 与 stable replay key；provider 可注入该 policy，但不得私建 ledger/finalizer。
- live 与 historical import 的 descriptor-pinned helper 都以持有的 source FD 作为 stdin capability；helper 子进程先 `env_clear()`、切到 `/`，之后只接收闭合且经过验证的固定控制字段，不继承 HOME、调用 cwd 或 provider/session 环境。live read helper 的控制项是固定 mode/cap；historical raw-read helper 只接收固定 read cap；import-preparation 控制另含有界的 agent/source enum、opaque provider commitment 与剩余预算（见上方 import wire 契约），不含 locator、provider/session ID、仓库路径、现有 metadata 或 raw bytes。live deadline-bound preparation、bounded read 与 redaction 在 helper 中协作式执行；操作期限不是主机级硬实时保证。snapshot source 的 `Debug` 省略 identity 与 digest；snapshot-content 的 repository-keyed HMAC-v2 domain 由 `capture/key.rs` 的 typed helper 唯一选择。序列化提取字段失败必须将投影标记为 partial 并省略该字段，不能用 `null` 伪装为成功结果。
- repository-private capture key 的唯一 owner 是 `capture/key.rs`，runtime 只委派；保留 `private/agent-capture-dedup-v1.key` 原位置、32-byte key 和既有 source HMAC domains，不旋转身份。`CaptureScope` 在 key I/O 前验证 root/storage/scope/workspace fence/deadline。pending envelope MAC 使用独立 `pending-envelope/hmac-v1/` domain，绑定 canonical envelope 的 transient SHA-256 preimage；只有 MAC 可持久化，未加钥 preimage 不进 codec/cloud/diagnostics。签发和验证 pending MAC 都只读已建立 key：不 mkdir、chmod、创建 lock 或清理 staging，missing/insecure key 为可诊断失败，绝不 mint replacement。Unix pinned/no-follow、owner-only 和 staging crash recovery 保留；non-Unix 仍明确 fail-closed。
- terminal checkpoint 未耐久时 session 不得成为 `stopped`。无 repository path、崩溃或可重试 store fault 都留下 content-free pending receipt；doctor 可重放有证据的操作。最多 5 次且 30 分钟的重放预算耗尽后转为 repair-required/quarantined，绝不以 exit success 或虚假 stopped 掩盖失败。

### 私有恢复会话关联（ACF-15）

`capture/pending_identity.rs` 提供版本化 closed alias registry codec。Repository `metadata_kv` 的 `agent_capture_session_alias` scope 以 canonical `libra.repoid` 为 target、UUIDv4 为 key；单条 ≤8 KiB，反向选择最多读取17条、正常容量16条。它持有敏感的既有 catalog PK、stable repo/worktree/workspace 及 capture incarnation，用于 indexed DB association，**不是 source locator 或读取授权，也未加密或匿名化**。禁止把这些关联复制到 artifact 控制字段、诊断、log、argv、Cloud/export；operator 整份 Repository DB-copy backup 仍含敏感关联，不能视为匿名化备份。

关联 MAC 使用现有 key owner 的独立 `pending-alias/hmac-v1/` domain；原 source/envelope HMAC bytes/domain 不变。key 丢失时 replay/resolve fail-closed，不创建 replacement。catalog 返回不可 Debug/Serialize、字段私有的 `PendingSessionContext`，校验 current PK/scope/incarnation/tombstone/lease；MAC 不替代这些 current fences。选择和发布在 writer lock 下复核，签署在 writer transaction 外；新 alias 只与首份 artifact 在同一 transaction 发布，INSERT-only，竞争 mint 返回 conflict/retry，不能留下 alias-only orphan。

GC 在 SQL hydration 前排除 registry/chunk scopes，仅检查 private targets 属于唯一 persisted repo ID，不能读 alias value、加载 key 或把 PK 当 OID。既有 selective Cloud snapshot 保持 byte-identical：新增 private registry/header/chunk 数据不进入 snapshot，但既有 `agent_session` wire 的 session/provider ID/working_dir 不变，不承诺它们从 Cloud 消失。checkpoint export 仍只读 committed checkpoint tree，不能消费 private pending/alias scopes。

explicit erase 是已授权的 deletion，不是 replay；关联归属按同一 canonical repo 的 PK+incarnation，缺 key 或 evicted ledger 不阻归属清理，不因旧 worktree/workspace 关联阻止擦除。它直接移除有界读取内全部已确认归属 aliases，不使用 completion 的保守 unreferenced 检查；否则另一份损坏 header 会使敏感 PK 在 session 删除后残留。无法归属的损坏/foreign rows 保留并给 content-free note，不阻其他可归属 session erase；正常16条容量外的损坏仍只读最多17条，超出部分无法证明清理，ACF-10 必须消费 `has_unassigned()` 产生 content-free note，不声称全部私有数据已擦除。永久损坏且无一致性原 DB 备份时，其容量明确 lost，不承诺 doctor/retry 释放，不提供本计划内 force/discard 出口。live reverse lookup 为避免不明关联破坏 uniqueness，对任一 invalid registry row fail-closed：这不仅占一个槽，也会阻止新 alias mint/reuse，需恢复一致性 DB 关联后才能继续。所有 Complete/erase writers 的 artifact/alias 同 transaction 集成属于 ACF-10。live SessionEnd producer 经 `persist_pending_artifact` 准备并发布 alias，doctor／SessionStart worker 的 replay 经 lookup/resolve 消费；失去 mint 竞争时返回可重试的 typed conflict，不覆写既有 alias。卡片验收以计划收口为准。

### 私有恢复 payload 投影（ACF-16）

`capture::pending_payload` 的 closed projection 仅从 sealed checkpoint payload 建立。它移除 metadata 顶层 session/provider identity、working_dir 和 E3 顶层 session/provider identity；未知顶层控制字段、locator、重复键、超限深度或字节拒绝，已知 redacted data slots 内的 nested tool/user 字段不是 source opener，保持原内容。transcript/snapshot/source HMAC 与 closed redaction report exact bytes 保留；错误固定为 content-free doctor remedy；sidecar MAC 签署与验证中 typed transient（数据库、lease、deadline、可重试 I/O）原样保留以便延后重试，其余失败一律映射为该固定 remedy。live SessionEnd producer 在 seal 时调用此投影，doctor／worker replay 经 `load_verified_payload` 调用 rehydrate；不改变正常 checkpoint wire。

恢复必须同时持有 ACF-15 verified alias/context 与 `checkpoint::AuthenticatedPendingEnvelope` 的 immutable MAC witness，且 witness body 的 payload 必须精确对应该 projection。seal 时按原格式重建并整文件 redaction，逐字节核对原 sealed sidecars；私有 purpose-framed sidecar MAC 复用 ACF-14 readonly local key owner，恢复时核对重建字节，避免当前 catalog provider/working_dir 或 redactor 变化悄悄改写 checkpoint。它不是 unkeyed native-id digest，不创建另一 key/source authority，不改变 provenance；ACF-10 仍须先检查 closed outer artifact/binding/receipt，ACF-12 仍须重验 source/coverage fences。

sidecar MAC body 固定为 binary purpose framing，首 byte 与 canonical JSON-object envelope 的 `{` 不同；`AuthenticatedPendingEnvelope::verify` 在签发 witness 前强制该格式边界。sidecar body/tag 即使 MAC 正确也不能换成 envelope witness。signed `/payload` membership 比较双方 canonical JSON bytes，保留 u64 整数精度，不借用 CanonValue 的有损 numeric equality。两行 E3/cross-line policy fixture 与覆盖声明负例验证了上述边界。

`PortablePendingCoverage` 只持久化 owner、时间与 semantic claims，不保存原 catalog PK；原 PK 由 verified context 在内存中重建，logical turn key、fence、revision、digest 保持不变。cross-line changed-policy 测试只是 MAC proxy；端到端 source-free SessionEnd replay 由 ACF-10/12/13 的真实 producer 与 doctor 测试覆盖。

### 私有 durable artifact（ACF-10）

`pending.rs` 的 closed envelope 现消费 ACF-15 verified alias 和 ACF-16 portable
payload/coverage；私有 `binding.session_id` 字段的值是 canonical UUIDv4 alias，
不是原 catalog PK。writer transaction 内 coverage 按内存 real PK 校验 owner/fence/
revision，header/chunks 和 alias 同事务发布，catalog context/terminal binding 再验；
key/MAC IO 在 writer transaction 外。HMAC witness、closed exact outer encoding 和
payload membership 校验后才重建 sidecars，禁止 source reopen。

Complete cleanup 删除 artifact 后保守检查 alias 是否仍有 header 引用。explicit
erase 在已有 tombstone/prune 后的最后 catalog transaction 内，以 PK+incarnation
归属清理。15 erasure descriptor 的 other-incarnation flag 不扩删除权限：若已知
same-PK association 但当前 row/incarnation 缺失、不可读或不匹配，拒绝最终删除并
保留 row/alias/chunks；第一阶段 tombstone 仍生效，需恢复一致性 catalog metadata。
foreign/unassigned 损坏证据保留，提交后记录 content-free note。一份不可解码 header
会阻断全仓新建/重投 artifact 与 destructive GC/root-walking maintenance，并使
completion 保守保留 alias；不只是占一个槽。超容量仍只读17 headers/17 associations，
未检查部分可能含 own session 内容，不声称所有私有副本已删除。

explicit erase 遇到无法解码、或 alias 无 registry 行的非本 session header 时，设置 unassigned（容量丢失）诊断并保留证据，不静默忽略。live SessionEnd producer 在 marker／ref CAS 前持久化 artifact；doctor `--repair` 与 SessionStart one-shot worker 经同一 bounded executor 重放。各卡执行证据与测试数据只记录在计划文件 `plan-20260924.md`，本节只描述设计边界。

#### 一次性恢复 worker 边界（ACF-11）

SessionStart 只做 indexed `LIMIT 1` hint 与非阻塞 repo 锁探测，命中时 detached 启动固定隐藏 argv token `__capture-recovery-worker`；该入口在 `cli.rs` raw argv 最前置分派，拒绝任何额外 argv（固定文字 `capture recovery worker does not accept arguments`），跳过 startup recovery、global config/schema 与 auto-upgrade 副作用。子进程 `env_clear`、stdin/stdout/stderr 全为 null、cwd 为已验证 worktree root、Unix 下 `setsid` 新会话，source FD 均 CLOEXEC 不被继承；父进程不 wait。仅 debug 构建会把 `LIBRA_TEST` 与测试 hold 路径 `LIBRA_TEST_CAPTURE_WORKER_HOLD_PATH` 转发给子进程，release 子进程环境为空。已知限制：hook 进程从其上游继承的非 CLOEXEC 描述符仍可能传给 detached child（不是 source descriptor；在 `pre_exec` 中逐一关闭风险过高，未做）。子进程自持 `storage/private` 下 owner-only（目录 0700、文件 0600）、no-follow 的 OS advisory 锁，覆盖整批，handoff 时最多重试 500 ms；锁由进程退出自动释放，不用 PID 文件或 TTL。Windows 以 `DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` 启动，锁文件以不跟随 reparse point 的方式打开；capture key 与 replay 在 non-Unix 仍 fail-closed，仅留 content-free advisory，durable receipt 不消失。

#### doctor 重放期限（ACF-12）

自动重放（SessionStart worker 与 doctor 对未过期 artifact）共享单次调用的一个 2 秒 cooperative deadline；每个 audited 人工 attempt（过期／超限 artifact 的一次性重放）各自取得独立的 2 秒 deadline。单次 `doctor --repair` 最多计入 5 次 attempt；`RetryLater` 与批次上限导致的延后不计数。期限只约束可取消工作，不是任意 syscall 的硬上界。

Provider 后续工作必须遵守此贡献清单：只新增 adapter/parser/projector 或 policy 注入；复用 ingress、snapshot、catalog、checkpoint 与 coordinator ports；为 native-id、scope、redaction、失败/重放补契约测试；若需要共同 contract 新能力，先修订 foundation 卡，而不是在 provider 路径私建持久化状态。

### live runtime 分解（ACF-17/ACF-19/ACF-18/ACF-20）

ADR-ACF-10 把 `hooks/runtime.rs` 拆为按层落位的模块，行为与公开契约不变（exit code、stdout/stderr、错误码、durable bytes、structured `reason=` 均保持）。AgentTraces 分层为 hook entry（`hooks/runtime.rs`）→ live pipeline（`capture/live_pipeline.rs`）→ checkpoint writers（`capture/live_checkpoint.rs`）→ capture coordinator 与 catalog/checkpoint store ports；`capture/**` 生产代码不得反向 import `hooks::{runtime,intent,providers}`（由 `compat_agent_architecture_guard::capture_modules_do_not_import_hook_entry_layers` 守护）：

**2026-11-17 ADR-ACF-10 修订（plan-20261116 CQ-05）：** 实时 hook 改为只把脱敏事件写入 `.libra/private/capture-spool/ready/`，由单消费者（`libra __capture-spool-drain`）入库。四项冻结 oracle 本身与其期望字节不变；变化只在共享测试夹具 `HookRepo`：`HookRepo::run` 在 hook 之后用同一环境执行一次 `__capture-spool-drain`，再返回。冻结摘要随之更新为：`hook_public_contract_byte_compat_matrix` `d1ccda7ab2c0674770423443123ad5d2540d00eb9825bc9c64a4a1316890bdff`、`hook_public_contract_claude_codex_ci` `289b4bf1963bd564804e79361fafcd77bb7ff5cb9e7a04869a97f30bb3402a0d`、`capture_coordinator_native_replay_matrix` `53122bb32bc2436c841586e36680b0a03953c47c9a7e5f97ad29497b5d6661fb`、`claude_codex_native_replay_stays_in_ci` `572f573006ef9c9d7b9833ed8143c80d1f56b8feb25b808efb74efa7e4052aae`。同一修订：holder 链里 `ingest_agent_traces_payload_with_scope` 的直接 `.await` 调用点从 `ingest_agent_traces` 移到消费者侧的 `persist_agent_traces_command`；`LiveCaptureBinding::resolve` 的调用点增加入口层的 `src/command/hooks.rs::spool_replay_provider`（消费者按信封里的 hook 名取同一 provider 单例，再把 binding 注入 provider 中立的 capture runtime，capture 模块不 import hook 入口层）。

**2026-10-22 ADR-ACF-10 现行修订：** 下段2026-10-19叠加14行的做法是历史提案，已被本次 rebase 整合取代。当前 `HOOK_PUBLIC_CONTRACT_MATRIX` 自身含这些行，两项公开 oracle 直接使用同一基表（CI仍过滤OpenCode），不再有 overlay/helper；当前冻结摘要为 `78656cf7640f911ac2c1e37a7edfedd049c3ea7a1e331044d89b9c0cdc8faeea` 与 `732953abeb31caa0b839376e37cdb405fd35287ee5e44259a95d5e16331de665`。旧指纹、修改缘由和专项门见 [plan-20260924 ADR-ACF-10](../plan/plan-20260924.md)。

**2026-10-19 当前源码兼容修订提案（唯一 Claude 审查通过及 signed main 后采纳）：** 上游 eed3de4 的 Claude 事件转发已改变 PermissionRequest 的 receipt 以及 SubagentStart/Stop 的 boundary checkpoint；本次实际 r23/r26 已证实旧 golden 的 14 行不再匹配。保留原 `HOOK_PUBLIC_CONTRACT_MATRIX` 常量原文与原始 FAIL 作为历史；当前两条公开 hook oracle 仅在现有 case header 上叠加精确 14 行 Claude 转发预期，零新增/删除 case、Codex/Gemini/OpenCode 行不改。两条 oracle 的依赖与 SHA 必须同时覆盖旧常量、新 14 行常量和映射 helper；旧冻结 SHA（manual `92b101aa8079a041517adb95626f13cec2a366ef326bf24ea48846c0427bf206`，CI `d3826fda088310fb89c67b5df57ae0638477578c88b72da2d2de74399f621638`）保留为历史，不冒充新行为已通过。

本提案同时要求保持结构边界：普通 JSON decoded credential preparation 经 `ObservedAgent` 的无权限函数指针执行，仅在 snapshot 已获授权后调用；共享 snapshot 的 `AgentKind::` 冻结基线仍为 1，不能升限。Codex 当前无 live source，CX-15 不扩张 `LiveCaptureProvider`，live sidecar 接线交 CX-02。Claude MessageDisplay 的既有 admission 在原阶段经 `HookProvider` bool port 执行（允许更新进程计数，不执行仓库 I/O），capture/ingress 不反向 import hook provider entry module；admission 与数据/ledger 行为不变。本次提案不是 Source A/native 认证、版本迁移或真实模型通过。


- `hooks/runtime.rs`：hook entry——stdin ingress 校验、每个 callback 唯一一次 provider lookup（`LiveCaptureBinding::resolve`）、AgentTraces 期限建立、目标分派与终止错误分类；不含 SQL 字面量。ACF-20 冻结其 thin runtime inventory（`compat_agent_architecture_guard::coordinator_is_provider_neutral_and_runtime_is_thin` 精确相等）：non-test 函数只有 `process_hook_event_from_stdin`、`process_hook_event_with_target`、`await_hook_capture_with_deadline`、`classify_capture_ingress_for_target`、`effective_hook_capture_deadline`、`validate_capture_ingress_from_stdin`、`advisory_no_evidence_error`、`terminal_persistence_failure_error`，型别只有 `HookTarget`、`HookAdvisoryNoEvidence`、`HookTerminalPersistenceFailure`（`impl` 只针对这三者），无其他 const／static／trait／`macro_rules!`／non-test mod；`pub use`／`pub(crate) use` 兼容 re-export 集合冻结（checkpoint row helpers、`HookEnvelopeInvalid`、`build_ai_session_id`、scope-binding helper 入口、`AI_SESSION_SCHEMA`／`AI_SESSION_TYPE`、capture key commitment helpers，外加 cfg(test) `append_normalized_event`）。非 test top-level item 按「首个外层 attribute／doc 或首 token 之行至 syn span 末行」计行，总和 ≤480；依赖禁令以 syn path segment／identifier 精确比对 `sea_orm`、`DatabaseConnection`、`ConnectionTrait`、`Statement`、`internal::db`、`history`、`traces`、`coverage_gate`、`export_job`、`subagent_content`、`SessionStore`、`ClientStorage`、`write_git_object`、`CaptureCoordinator*`、`CaptureCatalog*`、`TracesCheckpointStore`、`CheckpointWriteRequest`、`CaptureSnapshotService`、`reduce_lifecycle`、`authorized_read`、`tokio::process`、`hooks::providers`、`AgentKind`、`agent_for`、`live_capture_for` 与 SQL 形字面量（doc／attribute 不扫描）；`process_hook_event_with_target` 依序 ingest span → 唯一一次 resolve → 有效期限 → ingress 校验 → 分类 → `await_hook_capture_with_deadline`。

- `hooks/intent.rs`：legacy AiIntent writer（`process_ai_intent_ingress`，session store、`ai_session` blob 与 AI history 追加）。runtime 仍在 ingress 校验后才分派到它，并保留 `AI_SESSION_TYPE` / `AI_SESSION_SCHEMA` 的兼容 re-export。
- `capture/scope_binding.rs`：受管 hook 的可杀 scope-binding helper（`bind_capture_scope_cwd_bounded`、私有 helper 协议、U/N/T scope proof（`N` = 在任何 Libra 仓库之外调用，属 unverified/advisory，绝不视为可信终态；non-Unix 不启动 helper，但先以同一分类函数做只读仓库探测：仓库之外得到同一 unverified no-repository 结果，仓库之内或探测失败才返回固定 unsupported-platform 结果）、cwd resolver），以及唯一的 scope-binding readiness 测试 seam。`main.rs` 的私有 helper 入口经 runtime 的兼容 re-export 调用，外部协议不变。
- `capture/live.rs`：在原有 live catalog 适配之外，承接共享 live 边界子集——`HookExecutionDeadline`、`build_ai_session_id` / `redact_session_id`、AgentTraces 只读期限、窄化 runtime envelope 与仓库 hash-kind preflight（ACF-17）；以及 sanitized ingest span（`new_ingest_span`）与 scoped 只读 probe（ACF-19）：`agent_session_table_exists`（`sqlite_master` 检查）、`scoped_owner_agent_kind`（两个 owner-claim SELECT，各自保留原 `.context` 文字）、`load_capture_state`、`session_concurrent_active`、`terminal_session_identity_changed` 与 `latest_committed_checkpoint_id`。它是 live 路径中唯一含 SQL 字面量的模块，且只含 SELECT。
- `capture/live_pipeline.rs`（ACF-19）：AgentTraces 管线 `ingest_agent_traces` → `ingest_agent_traces_payload_with_scope`（有界 hook DB、scope 解析、过期终止的 content-free pending 结算、redaction、catalog reservation 与 coordinator 交接），进程内测试入口与 live 测试 seam；其单元测试位于 `capture/live_pipeline_tests.rs`，仅期限与 scope-proof 分类的四个入口测试留在 runtime。
- `capture/live_checkpoint.rs`（ACF-19）：committed／subagent checkpoint writers、coverage claim 清理、无 checkpoint 结算、终止 recovery artifact 判定与 extraction／redaction metadata 辅助；ACF-20 起 committed writer 分为 live source／coverage、export（`run_export_stage`）与 checkpoint（`run_checkpoint_stage`）三段，export-job lease 不再由 `CheckpointReservationCleanup` 携带（该结构只剩 coverage claim 字段，`claim_owner` 仍是放弃 claims 的唯一依据）。
- typed provider identity（ACF-18）：`hooks/provider.rs` 的 `pub trait HookProviderIdentity { fn agent_kind(&self) -> AgentKind; }` 是 `HookProvider` 的 supertrait（`HookProvider: HookProviderIdentity + Sync`）；4 个 builtin 实作集中在 `hooks/providers/mod.rs`（Claude→`ClaudeCode`、Codex→`Codex`、Gemini→`Gemini`、OpenCode→`OpenCode`），测试 provider 亦各自声明（`agent_lifecycle_event_test::MatrixHookProvider` 维持 `codex` catalog kind）。原 `capture_agent_kind` provider-name→`agent_kind` 字符串桥已删除：durable `agent_session.agent_kind` 取自 `AgentKind::as_db_str()`，session id 仍为 `{hook_name}__{provider_session_id}`，两者字节不变。
- `LiveCaptureProvider` capability（ACF-18）：`observed_agents/live_capture.rs`（crate-internal，沿 `truncator_for` 先例，不是第二个 registry）定义 `LiveCaptureContext { libra_session_id, provider_session_id, verified_cwd }`（scope 已验证事实）、`LiveCandidateUnavailable`、`trait LiveCaptureProvider`（`missing_host_capture_budget`／`live_transcript_candidate`／`live_coverage_normalizer`／`subagent_discovery`，默认皆为中性 source-absent 行为）、`#[async_trait] trait LiveSubagentDiscovery`、`LiveCaptureBinding { hook_name, kind, observed, live }` 与 `NeutralLiveCapture`；Claude（candidate、normalizer、子 transcript discovery）、Codex（rollout normalizer）、OpenCode（ACF-18 时仅 missing-host budget = export subprocess deadline；ACF-20 起另实作 `transcript_exporter`，见下文 `LiveTranscriptExporter`）实作只在 `observed_agents/`。`observed_agents::live_capture_for(AgentKind)` 是唯一回传 `LiveCaptureProvider` 的 lookup（穷举 `match`、无 `_` arm），恰对 registry `hook_installable` 的 kinds 回 `Some`；其余 kinds 经 binding 使用 `NeutralLiveCapture`。`LiveCaptureBinding::resolve(&dyn HookProvider)` 无错误、无配置，只在 `hooks/runtime.rs::process_hook_event_with_target` 与进程内 harness `capture::test_support::ingest_agent_traces_ingress_outcome_for_test` 各调用一次，并原样向下传递。provider port 不接触 SQL／ref／`CaptureScope`／`CaptureCommitDeadline`／store，`subagent_content` 只用 `SubagentDiscovery`、`discover_claude_subagent_contents_bounded`、`MAX_SUBAGENT_SOURCES_PER_CAPTURE`。
- 行为等价替换（ACF-18）：missing-host budget 由 `capture::live::effective_capture_deadline(binding.missing_host_capture_budget(), deadline)` 在 hook entry 与 live pipeline 两处建立（host 已给 pair 时为恒等）；transcript candidate 经 `capture::live_checkpoint::acquire_live_snapshot`；live coverage normalizer 经 `capture::live_checkpoint::reserve_live_coverage`（deadline 检查仍在 normalize 之前，normalize／`redact_turns` 后的复检与 abandon→settle 顺序不变）；子 transcript discovery 经 `capture::live_pipeline::discover_subagents`（非 Claude 仍为空 discovery，`reason=` 值与 durable `SubagentDiscovery.warning` 字符串不变）。OpenCode export 分支（`if agent_kind == "opencode"` 及其 `"opencode"` 字面量）、`release_failed_opencode_export_runner`／`release_checkpoint_export_lease` 与 post-outcome `export_release` advance 区块在 ACF-18 时原样保留，ACF-20 以 export lease port 取代（见下）；`compat_agent_architecture_guard::live_capture_port_and_store_boundaries` 的 syn 定位豁免区域随之移除，`capture/{live,live_pipeline,live_checkpoint}.rs` 不再有任何豁免。
- `LiveTranscriptExporter` capability（ACF-20，Port ownership）：`observed_agents/live_capture.rs` 新增 `#[async_trait] trait LiveTranscriptExporter { async fn export(&self, &LiveCaptureContext, deadline: Instant) -> Result<TranscriptSource>; fn export_coverage_normalizer(&self) -> fn(&RedactedBytes) -> Vec<NormalizedTurn>; }` 与 `LiveCaptureProvider::transcript_exporter()`（默认 `None`）。只有 OpenCode 回 `Some`：其实作经可信 sandboxed bridge（`authorized_trusted_sandboxed_export_until`）回传授权 `TranscriptSource::Bytes`，bridge 失败时在 provider 层自行发出 `reason="opencode_export_bridge_unavailable"`（文字不变），coverage normalizer 为 `normalize_opencode_export`。exporter 不取得 DB、`CaptureScope`、commit deadline 或 lease，只在 capture 持有 runner lease 时被呼叫；共享 live 模块不再直接呼叫 `opencode_export::*`。
- export-job lease port 与 runner token（ACF-20）：`capture/live.rs` 定义 `LiveExportTarget`、`LiveExportAdmission`、`trait LiveExportLeasePort`（`observe_idle`／`release_failed`／`release_dirty`／`advance_and_release`，无任何 claim 方法，以泛型参数静态分派）与唯一生产实作 `ExportJobLeaseStore`——capture 层唯一引用 `export_job` 的代码，lease SQL、owner `export:{pid}:{uuid}`、state 与 `LBR-AGENT-005` 均不变。runner admission 产生非 `Clone`／非 `Copy` 的 `LiveExportRunner` token，唯一 terminal method `settle(self, LeaseDisposition, reason, LeaseLogContext) -> Result<()>`：`Failed`（`failed` + `LBR-AGENT-005`）、`Dirty`（lease-only）、`AdvanceAndRelease`（primary deadline；advance 失败时于方法内以 recovery grace 转 lease-only `dirty` 后回 Err）、`LeaveToExpiry`（不写 DB）；release 一律 recovery grace、永不发布 `idle`，失败只以呼叫点传入的 `reason=` 与 `LeaseLogContext`（checkpoint stage 的 `Dirty` 记 `checkpoint_id`，其余记 redacted `session_id`）发出 warning。port 的 release／advance 只在 `settle` 内呼叫；debug build 中未 settle 的 token 在 `Drop`（非 unwinding）时 panic，release build 无此检查。
- 两个 settlement site（ACF-20）：`run_export_stage` 的出口为封闭 `ExportStageExit`（`BridgeUnavailable`／`SourceRejected` → `Failed`；`CoverageFailed`／`InflightOnly`／`CoveredReplayFailed` → `Dirty`；`CoveredNoop` → `AdvanceAndRelease`），`run_checkpoint_stage` 的出口为封闭 `CheckpointStageExit`（(a) `UncommittedSettle`／`Uncommitted` 与 (b) `PostCheckpoint` → `Dirty`；(c) `Authorized` → `AdvanceAndRelease`；(d) `Expire` → `LeaveToExpiry`），分别经穷举映射 `export_stage_lease_disposition`／`checkpoint_stage_lease_disposition` 得到 `(LeaseDisposition, reason, LeaseLogContext)`；`CheckpointStageExit` 只由类别 helper（`uncommitted`、`uncommitted_settle`、`post_checkpoint`、`authorized`、`expire`）建构，helper 同时执行依 `claim_owner` 的 claim cleanup（直接 store 失败另记 retryable diagnostic）。coordinator Err 只经 `capture/coordinator.rs` 的唯一穷举分类器 `CaptureCoordinatorError::reservation_class() -> CoordinatorReservationClass { Uncommitted { diagnostic }, PostCheckpoint, Unclassified }` 判定（取代已删除的 `is_checkpoint_write_failure`／`must_release_uncommitted_reservations`／`must_release_post_checkpoint_export_lease`）。每个 site 顺序固定：产生出口的 inner future（`execute_preapplied`、durable-replay completion 与 covered no-op 的 `settle_committed_replay_without_write` 都在其内）→ `settle` → continuation（`settle_preapplied_*` catalog 结算或回传保存的结果）；`settle` 回 Err 时跳过 continuation，以 `settle no-op export job within its capture deadline`／`settle completed export job within its capture deadline` 回传。token 只经 `ExportStage::Proceed` 由 export stage 交给 writer 再移入 checkpoint stage；bridge 失败先 settle `Failed` 再以无 token 的 metadata-only checkpoint 续行。持有 token 的 future 链（hook 命令 → `process_hook_event_with_target` → `ingest_agent_traces` → `ingest_agent_traces_payload_with_scope` → `write_committed_checkpoint` → 两个 stage）每一层都是直接 `.await` 运算元，只有 AiIntent 目标使用 timeout；`compat_agent_architecture_guard::capture_export_runner_token_settles_at_two_sites` 守护上述规则。
- 可观测性细节（ACF-20，DB 效果顺序不变）：`LeaveToExpiry` 不写 DB 也不记录事件，映射中的 `export_job_left_to_expiry` reason 因此从不发出；(a) 类中 DurableReplay `FinalizerQuarantined` 与 retained-artifact 两处警告现于 claim 释放后、lease 释放前发出；terminal attempt `Quarantined`（已 repair-required）的警告仍在 claim 释放前发出，与 ACF-20 前相同；`agent.checkpoint.write` span 只用于 `record`，现随 checkpoint stage inner future 在 `settle` 前关闭。
- provider-neutral 共享 runtime（ACF-20）：`compat_agent_architecture_guard::live_capture_shared_runtime_is_provider_neutral` 对 `hooks/{runtime,intent}.rs` 与 `capture/{coordinator,live,scope_binding,live_pipeline,live_checkpoint}.rs` 的非 test 代码执行 ADR-ACF-10 规则（provider token 字面量、provider 名 identifier、`AgentKind`／`agent_for`／`live_capture_for`／`from_db_str`／`from_cli_slug`、以字串字面量比较或匹配 kind／provider／agent 运算元），attribute 与 doc 不扫描、macro token 递归、违规以行计；`capture/snapshot.rs`（1）与 `capture/extraction.rs`（当前 15，原冻结上限 19 已收紧）的 non-test `AgentKind::` 路径为只可下降的冻结基线（DEFER-ACF-06）。
- 中性化的内部 free-text（不到达 hook stderr：`map_capture_ingest_error` 只输出固定文字，tracing 为 opt-in；`reason=` 值不变）：anyhow context `OpenCode export capture deadline exceeds the hook budget range` → `provider-owned capture budget exceeds the hook budget range`、`establish OpenCode export capture deadline` → `establish provider-owned capture deadline`；tracing 消息 `Claude child discovery failed closed; …` → `child discovery failed closed; …`（`reason="bounded_subagent_discovery_failed"`）、`Claude child capture reached its reserved slice; …` → `child capture reached its reserved slice; …`（`reason="bounded_subagent_capture_deadline"`）。移入 `discover_subagents`／`acquire_live_snapshot`／`reserve_live_coverage` 的 callsite 仍在原模块，默认 tracing target 不变。ACF-20 另去除 export 路径的 provider 名称（structured `reason=` 值不变）：anyhow 文字 `OpenCode export capture deadline was not established at runtime ingress` → `export capture deadline was not established at runtime ingress`、`opencode export job gate unavailable; …` → `export job gate unavailable; …`、`LBR-AGENT-005: opencode export bridge returned a File source …`／`… opencode export snapshot is incomplete …`／`… opencode export source commitment unavailable …`／`complete opencode export snapshot lost its redacted transcript` → 去掉 `opencode`、`settle no-op opencode export job …`／`settle completed opencode export job …` → `settle no-op export job …`／`settle completed export job …`、`OpenCode export runner completed without its ingress capture deadline` → `export runner completed without its ingress capture deadline`；tracing 消息 `opencode idle recorded; …` → `export idle recorded; …`、`opencode export: …` → `transcript export: …`，以及各 lease 释放失败警告（`failed to release unsuccessful export job`、`failed to release export job after coverage error`／`after in-flight skip`／`after covered replay settlement`、`failed to retire timed-out no-op export job`／`completed export job`）去掉 `opencode`，字段与 `reason=` 不变。

tracing target 随模块路径改变：被移动的函数中只有 legacy intent writer 的 session-subdir adoption 警告（`reason="legacy_session_subdir_adoption_failed"`）未显式指定 `target:`，其默认 target 由 `libra::internal::ai::hooks::runtime` 变为 `libra::internal::ai::hooks::intent`，按模块过滤的 `LIBRA_LOG` 需同步调整；scope-binding 与共享 live 边界子集不发出 tracing，显式 target（如 `agent.hook.ingest`、`agent.capture.*`）不变。ACF-19 移动的未显式指定 `target:` 的 callsite 同理：`agent.redaction.apply` span 与 subagent discovery/capture 警告的默认 target 变为 `libra::internal::ai::capture::live_pipeline`，`agent.checkpoint.write` span 与 claim/export-lease 释放、source commitment、OpenCode export 等 checkpoint 警告以及 coverage-gate／OpenCode no-op 的 `info` 事件变为 `libra::internal::ai::capture::live_checkpoint`，`agent.hook.ingest` span 变为 `libra::internal::ai::capture::live`；span 名称、字段、`reason=` 值与显式 target 均不变。ACF-20 起 export-job lease 释放失败警告由 `LiveExportRunner::settle` 发出，默认 target 由 `libra::internal::ai::capture::live_checkpoint` 变为 `libra::internal::ai::capture::live`；`reason="opencode_export_bridge_unavailable"` 警告由 OpenCode exporter 发出，默认 target 变为 `libra::internal::ai::observed_agents::live_capture`。三个行为 oracle（`agent_lifecycle_event_test::hook_public_contract_byte_compat_matrix`、`agent_hook_crash_test::capture_coordinator_native_replay_matrix`、`capture/live_oracle_tests.rs::live_checkpoint_metadata_shape_is_stable`）在任何移动前落地，并由 `compat_agent_architecture_guard::capture_runtime_extraction_oracles_are_frozen` 以 token 指纹冻结。其中 live checkpoint oracle 只在 Unix 上编译（非 Unix 上仓库 capture key 及其 source-commitment HMAC fail-closed，OpenCode 分支借用的 checkpoint object-I/O helper 也是 Unix-only），非 Unix 上同名 stub 只输出 `skipped`；它借用与单元测试可执行文件同目录的 `libra` 二进制，而 `cargo test --lib` 不构建 bin target，因此须先 `cargo build --bin libra`，然后在 macOS 本机显式运行 `cargo test --lib internal::ai::capture::live_oracle_tests::live_checkpoint_metadata_shape_is_stable -- --ignored --exact`；默认 `cargo test --all` / `cargo nextest run` 仅运行 Claude/Codex 副本，不执行三 provider 原矩阵。二进制缺失时会显式失败，但过期的二进制不会被检测。


2026-10-13 OpenCode CI 范围修订将三个混合 oracle 的 OpenCode Session/Checkpoint 执行属性改为 `#[ignore]` 本机手工运行；原三个测试体、helper 集、期望矩阵和生产路径未变。CI 新增独立 Claude/Codex byte-contract、重放和 checkpoint metadata 回归；OpenCode CLI/hook/import 的拒绝写入负例也改为本机显式 ignored，CI 保留解析、密码学、沙箱单测、frame-log-only 插件测试及静态契约守卫。架构 guard 的原三枚指纹仅随 `#[ignore]` attribute 更新，另冻结三个 Claude/Codex 默认 CI 副本及其同文件 helper；harness 签名不变；如需声称完整混合 byte/replay/metadata 矩阵通过，必须在本机显式运行三个 ignored 测试。Linux bridge 内容验收由用户后验，任何 bwrap 缺席导致的跳过均为 UNRUN。

2026-10-19 CC-02 基线修复：未修改的 `85dcc50`（0.30.56）上，`cargo test --test agent_ai_suite agent_lifecycle_event_test::hook_public_contract_claude_codex_ci -- --exact` 已失败；实际输出中 Claude `PermissionRequest` 新增一条 receipt，`SubagentStart` 与 `SubagentStop` 各新增一条 `subagent_boundary/active/complete` checkpoint 及 receipt。根因是已提交的 `6554e13` 把这三个 Claude registry 事件接入 `Observe` ingress（`src/internal/ai/hooks/providers/claude/events.rs` 的对应 `EVENTS` 行）；旧冻结 golden 未随之更新，并非 worktree 布局迁移或其 SQL receipt 改变了 capture。两套 oracle 仅更新对应 Claude 行，Codex 行、helper 集、guard 算法和其余指纹不变。`hook_public_contract_byte_compat_matrix` 的指纹从 `92b101aa8079a041517adb95626f13cec2a366ef326bf24ea48846c0427bf206` 更新为 `29b407cb3de0a0472ae4af7117f8ed89a295e1fafd78ecb68848ce4c4d04f577`；`hook_public_contract_claude_codex_ci` 从 `d3826fda088310fb89c67b5df57ae0638477578c88b72da2d2de74399f621638` 更新为 `7e75ac2a8b3eb912d105ec9c11b1a6078f601b5a4890ac7cbf32efd4b73617c0`。该基线修复保留逐字节 oracle 的 fail-loud 约束；worktree CLI 夹具用显式 `--path` 保持原有仓库外 sibling 路径。另将原先位于 `hooks/providers/claude/events.rs` 的 MessageDisplay 进程内计数门原样移入 `capture/ingress.rs`，保持 128 条上限与重置行为，同时恢复本节规定的 `capture/**` 不反向依赖 provider entry；`capture/extraction.rs` 的非首批 provider 兜底由列举改为 `_`，仍只返回 partial empty summary，降低而不放宽 `AgentKind::` 路径 ratchet。

## 历史实现基线（2026-06-17 ground-truth 核对）

> 本节是 Gate 8 起跑时的事实起点，保留用于解释为什么 AG-18~AG-24a 要求这些门禁。它不是当前实现状态；当前状态以上文「当前状态」、`tests/INDEX.md` 和 §10 进度记录为准。凡下表标「净新建」的项，是当时的拆卡依据；落地后不得再把这些历史差距当作当前未完成项上报。

| 能力 | 当前实现基线（核对锚点） | Gate 8 性质 |
|---|---|---|
| 外部 binary 安全 | `discover_rpc_agents`（`rpc.rs:552`）对 PATH 上任意 `libra-agent-*` **零 gate 自动注册**；spawn（`rpc.rs:162`，`Stdio::inherit()` at `:166`）继承 child stderr，且**无 `env_clear`**，子进程继承父进程全部 env（含 `*_API_KEY`、`LIBRA_STORAGE_*`、`LIBRA_D1_*`）；内置 slug 冲突未 skip、无 provenance、无 settings gate；**exec-bit 校验已实现**（`rpc.rs:586`，`mode() & 0o111 == 0` 则 skip） | settings gate / stderr 捕获 / env allowlist / provenance / 内置 slug 仿冒防护＝**净新建**；exec-bit＝**已实现，勿重做** |
| Redaction | 仅 `hooks/runtime.rs` 手工调 `Redactor::redact`；类型级 `RedactedSink`（`redaction.rs:219`）明确标注为 **Phase-1 placeholder**，尚未对 checkpoint writer / cloud uploader 生效——任何新增持久化路径都能绕过 redaction | 「raw-input-never-persisted」类型级不变量＝**净新建** |
| doctor | 只读（`DoctorReport` 仅 emit，`doctor.rs`）；唯一不一致检测是 orphan checkpoint（`session_id` 不能 JOIN `agent_session` 的 FK-cascade 失败，`doctor.rs:66`）；**无任何 repair** | DB↔object / ref / object_index 三类一致性检测 + repair＝**净新建** |
| 分页 | `session list` 硬编码 `ORDER BY started_at DESC LIMIT 200`（`session.rs:297`），无 cursor、无 `--limit` | keyset cursor + `--limit` + page envelope＝**净新建**（须替换硬编码 LIMIT 200） |
| schema 版本 | `agent_session`/`agent_checkpoint` 已有 `schema_version INTEGER NOT NULL DEFAULT 1`（`2026050303:34`），`agent_usage_stats` 同（`2026050302:26`） | DB 行版本＝**已有**；external-JSON 与 RPC `protocol_version` 两个版本轴＝净新建 |
| prune / rewind | `libra agent clean [--all]` → `prune_checkpoint_commits`（`history.rs:1066`）按 catalog 重建 `refs/libra/traces`＝**cleanup/prune 已实现**；`checkpoint rewind --dry-run/--apply`（`checkpoint.rs:142`）是 worktree restore（委派 `restore --source <parent_commit>`），**与 prune 无关** | preview/condensation/shadow-branch＝净新建；prune 并发保护＝净新建 |
| lifecycle 解耦 | hook provider parser（当前代码 `providers/{claude,gemini}`）只产 `LifecycleEvent`，**不直接写 checkpoint**；写入集中在 `runtime.rs` | 「parser↔writer 解耦」对现有内置 provider＝**已成立**；AG-19 真实 delta＝owner filtering + `SubagentStart/End` + Codex/OpenCode HookProvider + 约束未来 external-binary parser 维持同边界；Gemini 不进入第一批 supported roster |
| review / investigate | 命令层**不存在**（无 `libra review` / `libra investigate`）；reviewer 并发启动外部 agent 进程的机制**不存在**（须基于 AG-18 external RPC spawn 新建，不依赖内部 `SubAgentDispatcher`）；fix 依赖的内部 AgentRuntime serialized fix 入口当前**无源码锚点** | 整个 workflow + external reviewer launch + fix bridge＝**净新建 / 0→1**；AG-22/AG-23 read-only 前置须先确认 AG-18 external RPC spawn 就绪；fix 前置须先确认 fix 入口存在 |
| AG-13 workflow seam | `SubAgentDispatcher` 仅 `dispatch`（`src/internal/ai/agent/runtime/sub_agent.rs:1481`）；`dispatch_batch` / `dispatch_parallel` **不存在**。`materialize_isolated_workspace` 已存在于 `src/internal/ai/agent/runtime/sub_agent_dispatcher.rs:738`，并有 `materialize_isolated_workspace_reroots_registry_and_rebases_sandbox` 测试，但它当前服务单次内部 sub-agent dispatch 路径。**澄清**：AG-22/AG-23 的 reviewer 是外部 agent 进程，fan-out 机制是 external RPC 并发 spawn，**不依赖** `dispatch_batch`；`materialize_isolated_workspace` 可作为 reviewer worktree 隔离 helper 复用候选，须显式抽取为 public seam。 | `dispatch_batch`（内部 sub-agent 用）＝**净新建，但 AG-22/AG-23 review/investigate 不依赖它**；reviewer workspace 隔离＝已有 helper 可复用，须抽取边界 |

## 独立核对备注（2026-06-17，代码锚点复核）

> 本节只保留源码核对事实、锚点和修正记录，不再维护第二张 11 维度结论表；11 维度结论的唯一表单是上文「独立分析结论（11 维度）」。

本文档的 11 维度评审表经独立源码核对（`append_checkpoint_commit` 5 阶段写序 + `runtime.rs:898` 之后 INSERT、`discover_rpc_agents` 全 PATH 扫描 + 仅 exec-bit、`session list` 硬编码 LIMIT 200、`doctor` 仅单类 orphan 只读、`RedactedSink` 占位 trait 未 wiring、`CheckpointCommit.commit_hash` 映射 `traces_commit` 列、`prune` catalog-driven 重建而非 ancestor 移动、`agent_checkpoint` 纯 INSERT 无 ON CONFLICT、`push` 委托 refspec 等）后结论基本一致。补强重点仍为 AG-18 安全边界、AG-20 crash/prune 窗口 + doctor repair、AG-24a retention/GC/audit 实现、AG-24 schema 版本三轴 + 守卫断言。已落地的部分（exec-bit、transcript 路径 root 校验、object_index enqueue、已注册 compat 守卫）在表中已正确标注&#8220;已实现，勿重做&#8221;。

**本 PR 独立复核新增发现**（20 项声明，18/20 正确）：
1. `sub_agent.rs` 路径应补全为 `src/internal/ai/agent/runtime/sub_agent.rs:1481`（原文档少 `agent/runtime/`）
2. `rpc.rs:166` 实际是 `Stdio::inherit()` 调用行，`RpcAgent::spawn` 函数定义在 `:162`（行为锚点正确，函数锚点微偏）
3. SQL `agent_kind` CHECK 约束使用 snake_case（`claude_code`），CLI slug 使用 kebab（`claude-code`），转换由 4 个 match 函数（`AgentKind::as_db_str`/`as_cli_slug`/`from_db_str`/`from_cli_slug`，`adapter.rs:40/66/81/96`）实现，`from_cli_slug` 额外接受 short-form aliases（`"claude"`/`"factory"` 等），`from_db_str` 严格只接受 snake_case——文档之前未明确该命名映射规则
4. env allowlist 缺 `HOME`/`USER`/`SHELL`/`TZ`/`LANG`/`LC_ALL`/`TERM` 等外部 CLI 常见依赖变量
5. provenance 缺少 TOCTOU 竞争条件缓解；理想路径是校验后通过同一文件句柄派生，平台不支持时必须记录 best-effort 降级策略（受信目录、权限、hash、device/inode revalidation、quarantine），不得声称完全消除竞态
6. 分页 keyset cursor 依赖复合索引（`agent_session(started_at DESC, id DESC)`），文档未要求创建

**二轮复核发现**（首轮新增的 `AgentKind` 命名映射表中存在事实错误）：
- 不存在 `agent_slug_to_kind()` 函数（首轮错引）；实际是 4 个独立 match 函数。
- 不存在 `AgentKind::as_str()` 或 `::Display` impl（首轮错引）；实际有 `as_db_str()` 与 `as_cli_slug()`，`Debug` derive 但无 `Display`。
- `from_cli_slug` 接受 **short-form aliases**（`"claude"`/`"open-code"`/`"github-copilot"`/`"factory"`），不仅是 kebab/snake 双向。
- `from_db_str` 是 **strict mode**（拒绝 `"claude-code"` 这类 kebab 输入），与 `from_cli_slug` 行为不对称。
- 函数行号：`as_db_str` 在 `adapter.rs:40`（首轮错写 42），`as_cli_slug` 在 `:81`（首轮错写 90）。

## 强制补强项

1. **Public schema versioning（区分三条版本轴）**：版本不是单一概念，必须分清并各自加测试——(a) **DB 行版本** `agent_session`/`agent_checkpoint`/`agent_usage_stats` 的 `schema_version` 列**已存在**（`2026050303:34`、`2026050302:26`，DEFAULT 1），AG-19/AG-20 扩列时 bump 该值并写 backfill SQL；(b) **external-JSON 版本** 所有新增 `--json` 输出、checkpoint export metadata、review/investigate state 须带顶层 `schema_version`；(c) **RPC protocol 版本** `libra-agent-* info.protocol_version`（见 E2）。稳定字段只能 additive，删除/重命名需 migration notes、backfill 与 compat snapshot test；文档须给出「DB 列 ↔ external-JSON 字段」映射表，避免两套版本号互相误用。
2. **外部二进制安全边界**：现状（必须先承认再修复，见「实现基线」表）——`discover_rpc_agents` 零 gate 自动注册、spawn 无 `env_clear`、`Stdio::inherit()` 继承 stderr、无 provenance、内置 slug 冲突未防；其中**仅 exec-bit 校验已实现**（`rpc.rs:586`，AG-18 勿重做）。AG-18 必须从无到有补齐：
   - **settings gate**：默认受 `external_agents` 等价开关控制；未启用时 discovery 不注册外部 binary。
   - **env fail-closed（完整 allowlist 规格）**：spawn 前 `env_clear()`，仅注入下列显式 allowlist，**严禁透传 `*_API_KEY`、`LIBRA_STORAGE_*`、`LIBRA_D1_*`、`*_BASE_URL`、`*_TOKEN`、`*_SECRET`、`*_PASSWORD`** 等凭证/端点变量。回归测试：会回显 env 的 fake binary 拿不到任何 secret。

     允许列表（大小写敏感，精确匹配变量名）：
     - `LIBRA_AGENT_PROTOCOL_VERSION` — 协议版本协商
     - `LIBRA_CLI_VERSION` — CLI 版本信息
     - `LIBRA_REPO_ROOT` — 仓库根路径（只读用途）
     - `PATH` — 子进程自身查找依赖
     - `HOME` — 许多 CLI 需要（配置查找、dotfile 等）
     - `USER` / `LOGNAME` — 进程身份标识（部分 agent 依赖）
     - `SHELL` — 子进程 shell 调用需要
     - `TZ` — 时区一致性
     - `LANG` / `LC_ALL` / `LC_CTYPE` — 区域/编码（locale group）
     - `TERM` — 终端类型（部分 agent 检测颜色支持）
     - `LIBRA_AGENT_PROTOCOL_DEBUG` — 仅当显式启用时注入，默认清除
     - 以上未列出的任何变量一律清除，不做通配保留
   - **provenance（exec-bit ≠ provenance）**：定义为至少其一——(a) 二进制路径必须落在受信目录 allowlist（如 `~/.libra/agents/` 或 settings 登记目录），拒绝任意用户可写 PATH 项；(b) settings 按 slug 登记已批准二进制的绝对路径 + sha256，运行前校验未变更。**TOCTOU 缓解**：按平台能力分层。Unix/Linux 支持同一文件句柄执行时，sha256 校验后必须通过同一 `File`/fd 派生（如 `fexecve`/`execveat` 或等价封装），避免校验后重新按路径 open；macOS/Windows 若当前 Rust `Command` 无法从 fd spawn，则必须退化为受信目录 + canonical path + 父目录非 world-writable 校验 + sha256 + device/inode/mtime revalidation + absolute-path spawn，并在代码注释和测试中标为“best-effort TOCTOU mitigation”，不得声称完全消除竞态。首次发现的新二进制默认 quarantine，须 `libra agent enable --agent <slug>` 显式批准后方可 invoke。
   - **内置 slug 仿冒防护**：discovery 对 slug ∈ `STABLE_AGENT_SLUGS`（含任何 built-in `AgentKind`）的外部 `libra-agent-*` 二进制 skip-and-log，绝不允许外部冒用内置身份；JSON/CLI 对 external agent 必须带 `external_binary:true` 与解析出的绝对路径。
   - **stderr**：不得长期继承到用户终端，必须捕获、cap、redact 后按 error/debug 输出。
3. **Checkpoint 原子性与恢复**：按真实写序固化 crash window 表（5 阶段，注意 DB INSERT 在 ref CAS **之后**且在 `append_checkpoint_commit` **之外**）——(a) blob/tree 已写；(b) `object_index` 已 enqueue（`history.rs:914`）；(c) ref CAS 已提升（`history.rs:307/749`）；(d) `agent_checkpoint` INSERT（`runtime.rs:900`，`commit_hash`→`traces_commit` 列）；(e) 用户输出。重点标注 (c)→(d) 之间崩溃会留下「ref 指向合法 commit 但 catalog 无行」的状态，且对依赖 catalog 的 prune/clean/doctor 不可见。baseline：`doctor` 当前只读、仅检一类 FK-orphan（`doctor.rs:66`），**无 repair**。AG-20 必须把 doctor 从单一只读检测扩展为覆盖 (i) DB 行指向缺失 commit/tree/blob 对象、(ii) ref 可达 checkpoint commit 但无 catalog 行（insert-pending 残留）、(iii) `object_index` 缺该对象索引 三类检测，并给出 repair 或可操作的人工处理建议（区分幂等重建与需人工）。
4. **Prune 并发保护（两个窗口）**：prune（`libra agent clean` → `prune_checkpoint_commits`，`history.rs:1066`）是 **catalog-driven 重建**——`load_checkpoint_history_rows`（`history.rs:1136`）读 `agent_checkpoint`，再由 `rebuild_checkpoint_history`（`history.rs:1157`）完全从 catalog 行重写整条 `refs/libra/traces`，**不是**「把 ref 移到祖先」。因此有两个并发窗口：**窗口 A（loose-object）** writer 写完 blob/tree、`object_index` 后、ref CAS 前，loose object 不可达，并发 prune 误删 loose object；**窗口 B（catalog-vs-ref，此前漏写）** ref CAS 已提升但 `agent_checkpoint` INSERT 未完成，prune 的 catalog 扫描看不到该 checkpoint，rebuild 重写 ref 时把这个**已可达、合法**的 checkpoint 直接从历史抹掉。AG-20 的保护（临时保护 ref / writer lease / in-progress marker）必须覆盖到 **DB INSERT 完成为止**，仅保护 loose object 不够；或要求 prune 在重建前对比「ref 可达 commit 集」与「catalog」，ref 多于 catalog 时 fail-closed 拒绝重建。并发 prune 测试须拆为窗口 A、窗口 B 两个用例。
5. **列表与大对象性能（固定数值，不留口子）**：baseline——`session list` 当前硬编码 `ORDER BY started_at DESC LIMIT 200`（`session.rs:297`），无 cursor，须替换。统一分页契约：默认 `--limit 50`、上限 cap 500；keyset cursor（cursor 不透明）；`--json` 输出 page envelope，并加回归测试。`session list`、`checkpoint list`、`review list`、`investigate list`（run 枚举入口，命令面见「落地执行补充规格 §5」）一律走该契约。**实现现状（2026-07-08 核对）**：排序键 tiebreaker 为 `session_id`/`checkpoint_id` 升序（非 `id DESC`）；`session list`/`checkpoint list` envelope 为 `{schema_version, <rows>, next_cursor}`（**不含** `has_more`），`review list`/`investigate list` envelope 含 `has_more`——字段名/tiebreaker 方向在各族间尚未完全统一，属已知低优先偏差。**数据库索引**：keyset cursor 的排序键必须对应复合索引（实测 `idx_agent_session_started_paging(started_at DESC, session_id)`、`idx_agent_checkpoint_created_paging(created_at DESC, checkpoint_id)`），否则分页在大表上退化为全表排序，违反 cap 500 的性能预期。migration 中补索引并加 `EXPLAIN QUERY PLAN` 回归测试验证索引命中。默认 `session show` 只读 metadata/content hash/token usage/summary；默认 `checkpoint show` 只读固定安全 catalog 摘要。读取 `full.jsonl`、chunks、`.zst` 或 raw context/prompt 只能走显式 detail/flag，并有 size cap、streaming reader 和 redaction（instrumented 测试证明默认路径不触碰 transcript body）。
6. **Fail-open / fail-closed 分类**：可 fail-open（warning + partial metadata）——extractor、model/token/skill 解析、optional context/prompt 缺失。必须 fail-closed——hook install/uninstall、RPC protocol mismatch、unknown mutating method、rewind apply、fix/mutation、DB/ref/object 写失败，**外加**：(a) **redaction 执行失败 / size-cap 命中后无法安全截断 / transcript 路径校验（symlink canonicalize 后须落在 adapter home-relative roots）失败 / UTF-8·JSON envelope 解码失败**——一律 fail-closed，绝不退化为写入未脱敏 raw bytes（redaction 失败＝写失败）；(b) **untrusted seed**（issue-link / seed prompt 间接 prompt-injection）进入任何 mutating / 高权限 workflow（fix、tool 调用、AgentRuntime turn）默认拒绝，非交互须显式 flag/approval，且 seed 文本进入 prompt 前须 redaction 并标 `provenance=untrusted`。关键区分：metadata 字段缺失→fail-open 标 partial；内容脱敏/路径安全失败→fail-closed。
7. **合规与保留策略（可执行门禁，非口号）**：外部 transcript、prompt、context、stderr、review findings 都按潜在 PII 处理。AG-24a 必须落地实现面，AG-24 负责同步文档、compat 守卫与 release notes：
   - **保留期**：给出 transcript/prompt/context 的默认 retention（如 stopped-session checkpoint 默认保留 N 天，可由 settings 覆盖），到期由 GC 清理。
   - **删除一致性矩阵**：`refs/libra/traces` 是 GC root（`history.rs`），单删对象不可达；删除/被遗忘权（erasure）必须**重写 traces ref**（catalog 重建剔除目标 checkpoint）+ 删 `agent_checkpoint`/`agent_session` 行 + 删 `object_index`。普通 checkpoint retention 已传播 D1 prune fence 并删除 capture catalog 行。session erasure tombstone/catalog 删除已随 plan-20260714 PD-03 落地：`libra cloud sync` 发布 tombstone 并级联删除 D1 mirror 行，`libra cloud restore` 双向 tombstone 优先，已擦除 session 不会复活；仍 deferred 的只有 R2 payload 物理删除。文档不得把 tombstone/catalog 删除误写成 R2 删除已覆盖。
   - **redaction report**：schema 化、带版本、可审计（命中规则计数、是否触发 size-cap、是否 fail-closed），不含原文。
   - **raw 显式授权**：读取/导出未脱敏原文仅经显式 `--allow-raw`（或等价 approval），且每次写一条 audit 记录（who/when/which checkpoint/scope）。**审计日志不可变性**：audit 记录必须是 append-only（写入后不可修改或删除），存储在单独 SQLite 表或 append-only 日志文件；1 年保留期（见合规保留期表），到期前不得 truncate 或 single-row delete ——删除整表或整文件须走合规审批流程，非常规 GC。
   - **前置**：`RedactedSink` 类型级 wiring（强制补强项见 #2/持久化第 5 条）未完成前，不得宣称 raw-input-never-persisted。
8. **稳定错误码目录（E10）**：E2/E8 反复出现 fail-closed 但全文无统一 `StableErrorCode` 目录。AG-18 起每个 fail-closed 失败模式（protocol mismatch、undeclared method、timeout、oversize、PATH/slug 冲突、provenance 拒绝、path traversal、unknown agent kind、redaction 失败、ref/DB/object 写失败）须分配稳定错误码，错误消息含 binary path/slug/method 与可操作下一步，并按 CLAUDE.md 要求同步 `docs/error-codes.md`（`compat_error_codes_doc_sync` 守卫）。
9. **可观测性**：长生命周期路径（hook ingest、checkpoint write、RPC invoke、prune、review/investigate run）须有 tracing span 与计数器（捕获事件数、redaction 命中数、checkpoint 写入/失败数、prune 删除数、RPC timeout/oversize 数），便于诊断与压测断言「无 unbounded growth」。
10. **隐藏 `hooks` 子命令契约**：`AgentSubcommand::Hooks`（`mod.rs`，`hide=true`）供已安装 provider hook 内部调用，是不可信外部输入入口，须明确：stdin size cap + UTF-8/JSON + `SessionHookEnvelope` + expected `LifecycleEventKind` 校验顺序、未知 verb/事件的退出码、校验失败 fail-closed 且不 panic、不回显 raw stdin。**hook 命令崩溃行为**：`libra hooks <provider> <verb>` 由外部 agent（Claude Code 等）同步调用；若 Libra hook handler 进程崩溃（OOM、panic、signal），必须保证：(a) 不写半截 checkpoint/DB 行（写入操作须在进程退出前 commit 或完全 abort）；(b) 退出码非零，使外部 agent 能检测到 hook 失败；(c) 不在 stderr 泄露 raw stdin 内容；(d) 外部 agent 对 hook 失败的预期行为由 provider install 文档固定（Claude Code：继续运行但标记 hook 失败；Codex/OpenCode：按 provider 自身 retry/skip 策略）。hook 命令崩溃回归测试须覆盖 panic 路径和 OOM kill 路径，断言无部分写入。PI-04 的 `agent hooks pi observe` 是 observe 入口：Pi extension 的 camelCase 帧经 `HookProvider::lower_native_frame` 在通用 envelope 校验之前降为 `SessionHookEnvelope`，字段集合不等于 ADR-PI-06、缺可空键或类型/schema 不符的帧按 observe 规则静默零写入；`sessionFile` 被丢弃，不作 transcript 来源。记录 `session_start`（`SessionStart`）、`messageType` 为 `user` 的 `before_agent_start`（`TurnStart`）、`tool_call`/`tool_result`（`ToolUse`）与 `agent_settled`（PI-19：未中止为 `TurnEnd`，中止为 `TurnInterrupted`）；`turn_end` 与 `session_shutdown` 仍只在线上接受、不记录。PI-19 由 extension 在 `before_agent_start` 重置本次 run 的 outcome、每次 `turn_end` 更新（`completed`/`error`）、`agent_settled` 通过可空字段 `outcome` 报告一次并清除，故不会沿用上一 run；`aborted:true` 不提交 checkpoint，未中止的 error 或未知 outcome 仍以 `TurnEnd` 提交 checkpoint 以保留数据，但 receiver 输出固定、无内容的 stderr 警告，事件 `source` 带 `outcome` 与 `partial:true`，不呈现为干净完成；ADR-PI-06 随之升为 schema 3，1/2 帧拒收。 PI-14 交付直接调用的资产安装/卸载与 Pi binary 检测：卸载只经同一对无跟随目录句柄移除 marker+digest 匹配的 owned 文件，用户文件、漂移文件、链接与非普通条目保持原样，缺失与重复卸载幂等；`pi_binary_on_path` 只认 PATH 上的可执行普通文件。PI-17 交付 `diagnose_pi_project`：缺失/漂移/非 owned、trust 为 Denied 或 Unknown（非交互默认 `ask`）的覆盖缺口、固定子目录启动缺口，以及 2 秒有界 `<pi> --version` 与已审 `1.4.0` 不一致的版本漂移；诊断只读，不写 trust state；`agent enable`/`disable`/`doctor` 接入仍属 PI-06。 PI-06 把 Pi 提升为 `supported=true`、`hook_installable=true`、`support_wave="pi"`（非 first_batch、非启动器）：`PiProvider` 经 PI-14 在 cwd 项目写入/移除 owned extension，`hooks_are_installed` 只认 Owned；PATH 无 `pi` 时 bare enable 跳过、显式 enable 报错；`agent doctor` 的 Pi 行携带 PI-17 的 asset/trust/子目录/版本缺口事件；registry 的 `transcript_readable` 仍为 false（import 显式），`live_capture_matches_hook_installable` 回到 `Some` 集合等于 hook_installable。 PI-35 在共享 killable helper 内读取一份 Pi 会话源：默认目录 `<agent-dir>/sessions/--<encoded-cwd>--` 经 PI-02 的 provider-root 规则授权，只取 `<timestamp>_<session-id>.jsonl`，每个候选 no-follow 打开一次、在同一描述符上校验 header id/cwd，并在条目/header/source 上限内读回正文；列举、header 或正文停滞都由父进程在 capture deadline 杀死 helper。显式会话目录不授予 root，缺失/歧义/被拒时无源。PI-36 在 PI-06 前注册 `PiLiveCapture`：exporter 把该字节包成 agent `pi` 的授权 `TranscriptSource::Bytes`，snapshot 走 PI-33 worker frame 并标 Partial/UnprovenOrdinary，`missing_host_capture_budget` 固定 1500 ms；无源时沿用 metadata-only checkpoint，坏 frame 或 deadline 到期不写 checkpoint。`live_capture_matches_hook_installable` 的 `Some` 集合改为 `hook_installable` 行加预支持观察集合 {Pi}，PI-06 清空该集合。`live_capture_for(Pi)` 在 PI-36 前为 `None`，不读会话文件。PI-12 为每个被记录的事件给出原生重放身份、不保留关联状态：`PiProvider::dedup_identity_keys_for_event` 逐事件指定一个 envelope 字段，`native_dedup_preimage` 将其与 provider、事件名、session ID 一起哈希，同一帧重放（新的 receiver 进程或 Pi 重启后）是同一动作、不改变持久会话。session 键为 Pi `sessionId`；tool 事件以 `toolCallId` 为 record 键、事件名为 phase，`tool_call` 与 `tool_result` 各自至多记录一次，先到的 result、重复的 result 或等不到 call 的 result 都不留待配对状态；`session_start` 与 user `before_agent_start` 没有 Pi ID，以 `frameId` 为键：PI-12 把该公共字段加入 ADR-PI-06 并把 envelope `schema` 升为 2，extension 每构造一帧取一次 `crypto.randomUUID()`，receiver 只接受小写带连字符的 UUID、拒收 schema 1 帧；resume、reload 或另一 Pi 进程的启动都是新帧、新动作（ADR-PI-04），即使 `emittedAt` 相同也不合并，重试送出同一帧即同一动作；`emittedAt` 只是墙钟时刻，不参与任何键。其它 messageType（如 `custom`）的 `before_agent_start` 通过完整 ADR-PI-06 校验后降为 `parser::PI_NON_USER_RUN_START`，按未知事件跳过、零写入。带 `parentToolCallId` 的嵌套 tool 事件以自身 `toolCallId` 记录，该 id 须为 `<parentToolCallId>/<段>`（段非空且不含 `/`，即所报父调用的直接子调用），否则拒收零写入；嵌套调用没有自己的 transcript 条目（只有父 result 的 `nestedCalls`），不等待也不产生缺失或孤立诊断。重放身份以会话保留的 receipt 为界：共享 ledger 每会话至多保留 128 条 receipt（`MAX_CAPTURE_RECEIPTS`），满时在已完成的 receipt 中淘汰 `(recorded_at, receipt_key)` 最小的一条；`recorded_at` 是动作被观察到的整秒、完成时不更新，同一秒内按 key 排序，故窗口不是“最近 N 个动作”的保证；receipt 已被淘汰的帧再次重放会在同一会话上作为新动作记录。这些键是重放身份而非持久链接：live 采集对任何 provider 都不保存 tool ID（live pipeline 持久化前清空 `source` 与 `tool_name`，receipt 只存不透明的动作身份）；Pi 的 call、result 与嵌套调用的持久配对来自 transcript：PI-33 的 parser 按 `toolCallId` 配对并把 `nestedCalls` 留在父 result 下，PI-35/PI-36 把该来源接入观察 checkpoint；live 记录之间的持久关联属 PI-37。PI-37 持久保存该关联：`HookProvider::tool_link_keys`（默认 `None`）指出 tool 事件里保存本调用 ID 与父调用 ID 的字段，Pi 为 `toolCallId` 与 `parentToolCallId`；ingress 对 provider、session ID、tool 字段名与值（不含事件名）求摘要，再以仓库私有密钥 HMAC 为 `capture-tool-link-v1:<64 位十六进制>`，故 call 与 result 同身份、同一 ID 在另一会话得到另一身份；父调用身份用 tool 字段名加父调用 ID，等于父调用自身记录的身份，不论谁先到、父调用是否送达。ID 原文不出 ingress，受限 scope-binding helper 只收摘要、只回 HMAC，父进程校验其形状。catalog 在动作 receipt 的同一事务内向会话 `metadata_json` 的 `capture_tool_links_v1` 追加 `{action, tool, parent?}`，每会话至多 128 条（`MAX_CAPTURE_TOOL_LINKS`），先淘汰最早写入的一条，形状异常的列表被替换而不被信任；重放的帧止于其 receipt，关联逐字节不变；receipt ledger 不变，旧二进制把该字段当作未知成员保留；被 import 收养的会话保持封闭 V2 元数据、不记录关联，其它 provider 也不记录。PI-13 为 extension 的每次 delivery 设界：只重试从未启动的子进程（已运行过的子进程即使非 0 退出或被杀也可能已记录事件，不再运行；PI-12 的重放身份使已记录事件的重放无害，但 delivery 不依赖它），同一事件最多 3 次尝试，共享自首次 spawn 起、按单调时钟计的 2 秒窗口（spawn 返回后重算剩余时间）；到期仍在运行的子进程被 SIGKILL，Node 在子进程退出时回收；同一 Pi 进程内（含 reload 后的新副本，共享 `globalThis` 上的状态）同时在途不超过 8 个，超出的 delivery 或重试直接丢弃、不排队；Pi 正常退出时杀掉全部在途子进程；Pi 未运行任何 hook 即死亡时，子进程按固定 argv 中的 `--capture-budget-ms 1500` 停止采集，且 `agent hooks pi observe` 在有托管预算时另起硬生命周期线程，于捕获 deadline 后 500 ms 以状态 124 结束进程，不论主线程在做什么（等同 host kill，采集已能承受）。
11. **超时/重试策略（逐操作固化，不留歧义）**：
    | 操作 | 超时 | 重试策略 | 失败模式 |
    |---|---|---|---|
    | RPC invoke（`libra agent rpc invoke`） | 30s（`RPC_DEFAULT_TIMEOUT`，`rpc.rs:54`） | 幂等方法最多 2 次退避（100ms + jitter）；非幂等方法不重试 | fail-closed + 稳定错误码 |
    | hook ingest（stdin 读取） | 10s 首字节 + 30s 完整帧 | 不重试（不可重入） | fail-closed，不再处理该事件 |
    | checkpoint write（`append_checkpoint_commit`） | 60s | CAS 冲突重试 3 次（50ms + jitter）；INSERT 非幂等领域探测后 UPSERT | fail-closed，写失败=不返回成功 |
    | prune（`libra agent clean`） | 120s | 不自动重试；显示清理进度后可手动重试 | fail-open（部分清理可接受） |
    | doctor 检测 | 30s | 不重试 | fail-open（报告超时项可跳过） |
    | doctor repair | 60s 每类 repair | 幂等 repair 重试 2 次 | fail-closed（不留下半修复状态） |
    | review/investigate run | 按 max_turns * 120s 估算，绝对上限 3600s | run-level 超时写 terminal-state `timeout` | fail-closed（释放所有进程/锁/lease） |
    | cloud sync（push） | 300s | 网络错误 3 次退避（1s/5s/15s + jitter） | fail-open（部分推送，提示网络异常） |
12. **资源预算与并发上限**：所有"bounded"承诺必须有结构化数字上限，不得留"合理上限"或"适当限制"等模糊措辞。
    | 资源 | 上限 | 可配置 | 超限行为 |
    |---|---|---|---|
    | 单次 RPC 帧 | 16 MiB（`RPC_MAX_FRAME_BYTES`，`rpc.rs:60`） | 否 | fail-closed（拒绝该帧） |
    | 并发 RPC invoke | 4 路 | 否 | 排队等待，不静默丢弃 |
    | 单次 stdin 大小（hook ingest） | 16 MiB | 否 | fail-closed（拒绝该 hook 事件） |
    | 单次 transcript 读取（detail 路径） | 256 MiB | settings `max_transcript_read_bytes` | 截断 + redaction + 标记 `truncated:true` |
    | 并发 checkpoint write | 1 路（writer lease） | 否 | 排队等待，CAS 冲突重试 |
    | 并发 prune | 1 路 | 否 | 返回"清理进行中"提示 |
    | 并发 doctor | 1 路 | 否 | 返回"诊断进行中"提示 |
    | 并发 review/investigate run | settings `max_concurrent_runs`（默认 2） | 是 | **A0-04 已实现**：`internal::ai::run_admission` 的跨进程文件信号量（`agent-runs/.admission/{slots,queue}` + flock）在 `review`/`investigate` run 启动前占用 slot；超过 `agent.max_concurrent_runs` 时进入队列阻塞等待，队列超过 10（`RUN_QUEUE_CAP`）返回 `LBR-AGENT-014` fail-closed；slot 由 RAII + PID stale-reclaim 在完成/取消/失败/进程死亡时释放。**强制仅限 Unix**（`flock` 依赖，同 `RunLock`）；非 Unix 上 admission 为 no-op（无限制，同 A0-04 前行为）。FIFO 公平：有等待者时新到达 run 排到队尾，freed slot 优先促进最老等待者。与 `max_reviewers_per_run`（run 内 reviewer 并发）正交。 |
    | 单次 review run 内并发 reviewer | settings `max_reviewers_per_run`（默认 4） | 是 | 超限 reviewer 排队，不影响已启动 reviewer |
    | 单次 investigate run 内并发 agent turn | 1（strict round-robin） | 否 | 排队等待当前 agent turn 完成 |
    | reviewer 进程树深度 | 1（reviewer 本身可 spawn 子进程，但不允许子进程再 spawn reviewer） | 否 | fail-closed，终止 reviewer 并标 terminal error |
    | review sink 内存缓冲区 | 64 KiB | 否 | 阻塞 reviewer 直到 sink 消费（反压） |
    | stderr 捕获缓冲区（per RPC） | 64 KiB | 否 | 截断 + redaction，标 `stderr_truncated:true` |
    | hook event 处理队列 | 128 个事件 | 否 | 拒绝新事件，返回退避建议 |

## 威胁建模与 fail-closed 矩阵

> 本节把「当前安全现状」与「强制补强项 #2/#6/#7」中的风险结构化，便于 AG-18/AG-19/AG-24a/AG-24 按威胁逐项设计回归测试。

| 威胁 ID | 威胁描述 | 攻击面 | 当前状态 | 缓解（必须落地） | 失败模式 |
|---|---|---|---|---|---|
| T1 | 任意 PATH 上的 `libra-agent-*` 被自动注册并执行 | `discover_rpc_agents` | 仅 exec-bit 检查，零 gate | settings gate + provenance allowlist/SHA256 + 新二进制 quarantine | 拒绝注册/调用，记录 slug 与绝对路径 |
| T2 | 外部 binary 继承父进程 env，泄露 API key / storage / D1 凭证 | `RpcAgent::spawn` | 无 `env_clear`，`Stdio::inherit()` | `env_clear()` + allowlist（见 #2）；stderr 捕获 | 拒绝 spawn；fake binary 回显测试失败 |
| T3 | 外部 binary 冒用内置 agent slug | `libra-agent-claude-code` 等 | 未 skip | 对 slug ∈ `STABLE_AGENT_SLUGS`/built-in `AgentKind` 的 external binary skip-and-log；JSON 带 `external_binary:true` | 拒绝注册，记录仿冒尝试 |
| T4 | Hook stdin / RPC frame 含未脱敏 PII 被直接落盘 | hook ingest、RPC invoke | `RedactedSink` placeholder，仅 runtime 散点 redact | `RedactedSink` 类型级 wiring；redaction 失败 fail-closed | 写失败，不返回成功 |
| T5 | 外部 stderr 泄露 token/path/prompt 到终端/JSON | `Stdio::inherit()` | 直接继承 | 捕获、cap、redact 后进入诊断摘要 | stderr 不直接暴露；JSON 错误只含 redacted 摘要 |
| T6 | Untrusted seed（issue-link / prompt）进入 mutating workflow | review `--fix` / investigate fix | 两命令仅提交编译期固定请求；`ReviewFixInput::UntrustedSeed` 在 runtime discovery 前拒绝 | 默认拒绝；固定 admission 与显式 runtime approval；seed 不跨越 bridge | fail-closed，`LBR-AGENT-011` 提示只读替代 |
| T7 | Path traversal 或 symlink 逃逸导致读取/写入仓库外文件 | transcript path、context.md、prompt.txt | 依赖 adapter home-relative roots 校验 | canonicalize 后校验前缀；失败 fail-closed | 拒绝事件，不写入 checkpoint |
| T8 | 未知 agent kind 直接写入 `agent_session.agent_kind` CHECK enum | discovery / hook | 当前 `AgentKind` 10 类（`pi` 自 PI-01 起登记、PI-06 起 supported）；外部未知需 quarantine | unknown/quarantine policy；不强插 DB enum | 拒绝写入，标 unsupported/quarantine |
| T9 | provenance 校验后 binary 被替换（TOCTOU） | external `libra-agent-*` spawn | 当前无 provenance | 平台分层：fd-based exec 优先；不支持时受信目录 + canonical path + 权限 + hash + device/inode revalidation + quarantine | 拒绝 spawn 或标 best-effort mitigation，不声称完全消除竞态 |
| T10 | 已擦除 session 被 cloud restore 复活 | local GC / cloud sync / restore | **已缓解（PD-03）**：session erasure tombstone 经 `libra cloud sync` 发布到 D1（fence 门控 UPSERT + 级联删除 session/checkpoint/companion 镜像行），`libra cloud restore` tombstone 优先（擦除的 session 绝不回灌）并把 fence 落回本机；R2 物理删除仍 deferred | 本地 erasure 重写 ref + DB/object_index 删除 + `agent_import_tombstone`；sync `sync_agent_import_tombstones_batch`；restore 过滤 + `persist_local_import_tombstones` | 文档不得把 tombstone/catalog 删除表述成 R2 物理删除；R2 payload 删除仍待建 |

**关键原则**：对外部不可信输入（binary、stdin、stderr、seed、path）默认 fail-closed；对内部 extractor 可选字段缺失可 fail-open 但须标 `partial`。

## 文档边界与 Gate 8

- `libra agent` 是外部 Agent 捕获命令；本文执行目标的第一批 supported roster 仅为 Claude Code/Codex/OpenCode。当前源码和历史迁移中仍可能出现 Gemini/Cursor/Copilot/FactoryAI 等枚举或 adapter，但它们不得作为第一批 supported/installable/launchable agent 暴露。
- `libra code` 是内部 AgentRuntime/Web Code UI 迁移主线：turn submit/respond/cancel/observe 只走 WebSocket/Web API；`libra code --stdio` 是 MCP stdio server，`libra code --control stdio` 是 live Web automation client（W4-09 的 `code-control` 转发 shim 已于 W5-01 物理删除），二者分工以 [`code.md`](code.md) 的 C6 契约和 `docs/commands/code.md` 为准；当前 `docs/development/mcp.md` 不在工作区，不能作为事实源。
- `libra agent` 可以复用 `SessionStore` 原语、Web 展示和内部 AgentRuntime 的 review/fix bridge，但不得与内部 `libra code` 的 turn state、checkpoint 类型、DB 表语义或 MCP 控制面混同。
- `claudecode` provider 已硬删除；本文第一批只允许 `claude-code`、`codex`、`opencode` 作为 observed external-agent slug/hook provider。`src/internal/ai/claudecode/` 不存在，`src/cli.rs` 对 `--provider claudecode` 返回移除错误，`diagnostics_redaction_test` 仍是 diagnostics 字段脱敏回归测试。
- Gate 8 的执行顺序：AG-16 先冻结 capability contract；AG-17/AG-18 扩 CLI alias 与 `libra-agent-*` RPC；AG-19/AG-20 扩 lifecycle dispatcher 与 checkpoint/export；AG-21 补 transcript intelligence/skill events；AG-22/AG-23 补 review/investigate workflow；AG-24a 落地 retention/erasure/audit 合规实现；AG-24 收敛 docs/tests/compat。

### 前置依赖决策矩阵（Web-only / AgentRuntime / cloud）

| 工作项 | 是否需要先完成完整内部 AgentRuntime / Web-only 迁移 | 是否需要 `docs/development/internal/code-agent-runtime.md` fix bridge 前置 | 可先交付的降级形态 |
|---|---|---|---|
| AG-16 capability matrix / roster / quarantine | 否 | 否 | 无降级；直接按本文执行 |
| AG-17 `list/add/remove` alias | 否 | 否 | 无降级；只管理外部捕获能力 |
| AG-18 external RPC v2 security | 否 | 否 | 无降级；不得通过 MCP 或 Code UI 替代 |
| AG-19 lifecycle dispatcher / hook ingest | 否 | 否 | 无降级；只写 observed-agent capture artifacts |
| AG-20 checkpoint/export/doctor/pagination | 否 | 否 | 本地对象/SQLite/ref 一致性、普通 checkpoint D1 prune fence/catalog 删除与 session erasure tombstone/catalog 删除已落地；仅 R2 payload 物理删除为后续扩展 |
| AG-21 transcript intelligence / skill events | 否 | 否 | extractor 缺失按 `partial` fail-open |
| AG-22 review workflow read-only | 否 | 否（依赖 AG-18 external RPC spawn，不依赖 AG-13 `dispatch_batch`） | findings manifest + provenance + manual attach |
| AG-23 investigate workflow read-only | 否 | 否（同 AG-22，依赖 AG-18 external RPC spawn） | state.json + findings_doc + manual attach |
| AG-22/AG-23 `--fix` / mutating action | 不要求完整内部迁移 | **是**：需要 serialized fix bridge、approval/sandbox/tool gate 源码锚点并已实现 | 未就绪时隐藏/拒绝 `--fix`，错误提示 read-only 可用与重启条件 |
| AG-24a retention/erasure/audit 实现 | 否 | 否 | 本地对象/SQLite/ref/audit 一致性、普通 checkpoint D1 prune fence/catalog 删除与 session erasure tombstone/catalog 删除均已落地；仅 R2 payload 物理删除仍是待建强制面 |
| AG-24 docs/tests/compat closeout | 否 | 仅在发布 fix/action 时需要同步 code-agent-runtime 状态 | release notes 明确哪些能力 read-only、哪些延后 |

结论：本文的外部捕获面不等待完整内部 AgentRuntime / Web-only 迁移；只有会修改工作区或调用内部工具的路径才依赖内部 AgentRuntime fix bridge。任何实现 PR 若无法证明 fix bridge 已存在，必须把 review/investigate 标为 read-only 并阻止 `--fix` 成功执行。

## 持久化与对象边界

| 平面 | 输入来源 | 事实源 | SQLite 角色 | Libra 对象角色 |
|---|---|---|---|---|
| 内部 `libra code` AgentRuntime | WebSocket/Web API、provider stream、tool/sub-agent/goal 事件 | append-only `SessionEvent` JSONL，目标隔离到 `.libra/sessions/code/<session_id>/events.jsonl` | `ai_*` 表保存 thread/scheduler/index/artifact/usage projection，不是 transcript 真源 | Task/Run/Artifact metadata 可经 `StorageExt` 写 blob/history |
| 外部 `libra agent` 捕获 | provider hook / RPC 解析出的 `LifecycleEvent` | `agent_session` / `agent_checkpoint` catalog + `refs/libra/traces` checkpoint commit；辅助 log 在 `.libra/sessions/agent/<session_id>/events.jsonl` | `agent_session`、`agent_checkpoint`、`agent_usage_stats` 三表 raw SQL，无 SeaORM entity；SQLite 只存摘要与 OID 指针 | redacted transcript、metadata、events JSONL、root/session export payload 写成 Git-compatible blob/tree/commit |
| 共享 repo 元数据 | refs、对象同步、cloud restore | `.libra/objects` + SQLite ref/index | `reference` 存 HEAD/branch/tag/ref；`object_index` 是 cloud sync 可见性边界 | 所有大 payload 必须可由对象 OID 恢复，绕过 `ClientStorage::put`/`append_checkpoint_commit` 时必须证明写入 `object_index` |

外部捕获写入规则：

1. hook/RPC 输入先做 stdin size、UTF-8、JSON、`SessionHookEnvelope`、expected `LifecycleEventKind` 校验；provider parser 只产 `LifecycleEvent`，不得直接写 checkpoint。
2. `HookTarget::AgentTraces` 使用 `SessionStore::from_storage_path_with_subdir(storage_path, "agent")`，外部捕获日志与内部 `libra code` session lock 隔离。
3. `agent_session` / `agent_checkpoint` / `agent_usage_stats` 无 SeaORM entity（走 raw SQL）。**D1 mirror 现状**：`agent_session`、`agent_checkpoint` 以及 M5 `agent_subagent_content_claim` / `agent_subagent_content_revision` / `agent_subagent_link` companion **已有** D1 mirror 表与同步（`libra cloud sync`/`restore`，见 `src/command/cloud.rs` 与 `src/utils/d1_client.rs`）；`agent_usage_stats` 仍无 mirror。扩字段时同步写 raw SQL migration、D1 mirror schema、测试和本文表格。普通 checkpoint retention 已传播 D1 prune tombstone 并删除远端 capture catalog 行。session erasure tombstone 传播已落地（PD-03：sync 发布 `agent_import_tombstone` 到 D1 并级联删除镜像行，restore tombstone 优先且把 fence 落回本机）；**剩余缺口**：R2 payload 不物理删除，`agent_usage_stats` 仍无 mirror。
   PI-07：`agent_session.agent_kind` CHECK 的扩展只经 ADR-CAP-CHECK 专用连接重建（已审版本 `2026101901` grok、`2026103001` hermes、`2026103101` pi）：文件库用与调用方池分离、至多一个连接的私有 SeaORM 池并在结束后关闭；整个过程独占持有一个连接（从关闭 `foreign_keys` 到恢复，内存库亦然，且作为独立任务运行），只有迁移成功（已提交且 `foreign_keys` 已恢复）才归还，任何失败（设置、BEGIN、步骤、COMMIT、ROLLBACK、复验或恢复失败）以及取消、panic 都关闭而不归还（内存库仅用于测试，其唯一连接随之丢弃）；恢复说明给出解析后的数据库文件路径；`foreign_keys` 在 BEGIN 前关闭；COMMIT/ROLLBACK 本身失败报告为结果未知；事务内先认领 receipt，核对 DDL 前像（CHECK 须恰为 `agent_kind IN (<已审的前一集合>)`），create-new/copy（逐行相等）/drop-old/rename-new，按依赖顺序删除并恢复所有直接或传递依赖它的 index/trigger/view（含建立在视图上的视图与写入它的其它表触发器）并要求不变，FK 与 integrity 检查通过才提交；提交后以 `foreign_keys=ON` 复验，失败如实报告“已提交、未回滚”。契约见 [`database-migration-scope.md`](../internal/database-migration-scope.md)。
4. `HistoryManager::append_checkpoint_commit`（`history.rs:880`）是 checkpoint 对象写入唯一封装：依次写 redacted transcript / metadata / events blob、build tree、`enqueue_agent_blob_object_index_update` 写 `object_index`（**关键**：无此步则 cloud restore 看不到 transcript blob）、再做 `refs/libra/traces` 的 CAS 提升（`update_ref_if_matches`），返回 `CheckpointCommit { commit_hash, tree_oid, metadata_blob_oid }`（`history.rs:1560`）。**注意**：返回结构体字段名是 `commit_hash`，**不是** `traces_commit`；`agent_checkpoint` 行的 INSERT **不在本函数内**，由调用方 `hooks/runtime.rs`（`runtime.rs:900`）在函数成功返回、ref 已提升之后执行，并把 `commit_hash` 写入 `agent_checkpoint.traces_commit` **列**。全文 `traces_commit` 一律指该 DB 列名，与返回字段 `commit_hash` 不得混用。**现状 INSERT 为普通 INSERT（无 ON CONFLICT/UPSERT）**，同一 checkpoint_id 重放或崩溃重试会触发主键冲突（见可靠性与 AG-20）。
5. 2026-06-17 历史现状（已被 ACF-03/05/19 取代：redaction 现由 `capture/snapshot.rs`、`capture/live_pipeline.rs`、`capture/live_checkpoint.rs` 经 typed `RedactedBytes` 执行，checkpoint store 只接受 sealed redacted payload）：redaction 仅在 `hooks/runtime.rs` 手工调用 `Redactor::redact`，类型级 `RedactedSink`（`redaction.rs:219`）仍是 Phase-1 placeholder，**未对 checkpoint writer / cloud uploader 生效**——任何新增持久化路径都可能绕过 redaction。目标（AG-19/AG-20 必做）：把 `append_checkpoint_commit` 与 cloud-sync uploader 改为只接受 `RedactedBytes`（impl `RedactedSink`），使 `&[u8]` 在类型层面无法进入持久化 sink；redaction 失败＝写失败（fail-closed），不得 fall back 到写 raw transcript。校验和 redaction 必须在任何持久化之前完成；不得走“先 insert DB 再补对象”的新路径，否则会产生 DB 指向不存在对象、cloud restore 缺 blob 或 prune 删除未挂 ref 对象的窗口。

### 外部 Agent 持久化详细设计

本节固定 external-agent capture 的目标模型：外部 Agent 的 hook/transcript 数据继续使用 Libra/Git-compatible object/ref 基础设施持久化，但**不**转写为内部 `libra code` AgentRuntime 的 typed AI objects（`Run`、`Task`、`ToolInvocation`、`Evidence`、`Decision`、`ContextFrame`、`Intent`、`Plan`、`PatchSet` 等）。两者共享的只有底层对象库、ref CAS、`object_index` 和 redaction 不变量；领域对象、DB 表、查询入口和生命周期语义保持分离。

**事实源分层**：

| 层 | 数据 | 允许内容 | 禁止内容 | 读取入口 |
|---|---|---|---|---|
| SQLite catalog | `agent_session`、`agent_checkpoint`、`agent_usage_stats` | 小字段、状态、时间戳、provider/session id、OID 指针、schema_version、redaction summary | full transcript、raw prompt、raw hook payload、stderr body、大 JSON | `session list/show`、`checkpoint list/show` 默认路径 |
| Agent session log | `.libra/sessions/agent/<session_id>/events.jsonl` | redacted canonical lifecycle event、dedup key、partial/error marker、debug-safe provenance | provider raw stdin、未脱敏 prompt/tool_input、完整 transcript | explicit detail/debug；默认 list/show 不读 |
| Agent traces ref | `refs/libra/traces` | redacted transcript blob、metadata blob、canonical lifecycle events blob、export manifest、content hash | 未脱敏 raw bytes、provider-native opaque payload（除非 explicit raw export + audit） | checkpoint detail/export/push/restore |
| `object_index` | object reachability for cloud sync | traces 相关 blob/tree/commit OID、type、size | 业务字段副本 | cloud sync/restore/doctor |

**目标 checkpoint tree 布局**（AG-20 固定；字段 additive 变更必须 bump external JSON schema）：

```text
checkpoint/<checkpoint_id[0..2]>/<checkpoint_id[2..]>/
  metadata.json
  manifest.json
  events/
    lifecycle.jsonl
  transcript/
    <agent_kind>.jsonl
  redaction_report.json
  content_hash.txt
  reasoning/encrypted/<sha256>  (only when artifacts present)
```

- `metadata.json`：checkpoint-level 摘要，包含 `schema_version`、`checkpoint_id`、`session_id`、`agent_kind`、`provider_session_id`、`scope`、`working_dir`、`parent_commit`、`created_at`、`model`、`token_usage`、`files_touched`、`partial`、`redaction_report_oid`、`events_oid`、`transcript_oid`、`content_hash`。
- `manifest.json`：对象清单，列出每个文件的 logical role、OID、byte length、media type、compression、redaction state、schema_version。当前 `doctor` 和 export 只把它用作对象/tree 的 best-effort 枚举与定位；它们不会解析或密码学验证 `events/lifecycle.jsonl` 的 event identity。
- `events/lifecycle.jsonl`：只存 provider-neutral lifecycle event，不存 provider 原始 envelope。当前 writer 输出 schema v2；每行必须带 `schema_version`、`event_id`、`identity_scheme`、`kind`、`agent_kind`、`session_id`、`provider_session_id`、`timestamp`、`source`、`partial`、`provenance`。schema v1 行没有 `identity_scheme`，必须按 legacy opaque identity 处理，绝不能从 UUID 形状或附加字段推断 HMAC/replay 信任。
- `transcript/<agent_kind>.jsonl`：redacted transcript bytes。若源格式不是 JSONL，仍可保留原始扩展名或写 `transcript/<agent_kind>.bin`，但 manifest 必须声明 `media_type` 和 `format`；默认 `show/list` 不读取该 blob。
- `redaction_report.json`：redaction 统计和规则命中，不含原文；例外是 Hermes 与 Pi 显式 import 保存的未证明 thinking：Hermes 为 `hermes_retained`，Pi 为本 checkpoint 所属 turn 的 `pi_retained`（每块的 turn key 与原样的 `thinking`、`thinkingSignature`、`redacted`，均取自脱敏后的会话），并附 `pi_source_state` 与整个会话的块数 `pi_retained_blocks`。这些 thinking 文本与 checkpoint 的其它内容同样受仓库访问控制，`checkpoint show` 默认不打印；`metadata.json` 只带块数，不含 thinking 文本。
- `content_hash.txt`：`sha256:<64-hex>`，用于导出/恢复校验；兼容 legacy bare hex 读取，但 writer 只输出 prefixed form。

**canonical lifecycle event JSONL 最小 schema**：

```json
{
  "schema_version": 2,
  "event_id": "opaque-or-uuid-v5-id",
  "identity_scheme": "native_replay_hmac_v2",
  "kind": "tool_use",
  "agent_kind": "codex",
  "session_id": "codex__provider-session-id",
  "provider_session_id": "provider-session-id",
  "timestamp": "2026-06-22T00:00:00Z",
  "source": null,
  "partial": false,
  "provenance": {
    "channel": "hook",
    "hook_event_name": "tool_use"
  }
}
```

live hook writer 的字段口径（以 `capture/live_pipeline.rs` 的 redaction pass、`hooks/lifecycle.rs::lifecycle_event_canonical_json_with_identity` 与 `capture/live_checkpoint.rs` 为准）：

- `provenance.hook_event_name` 是 canonical `LifecycleEventKind` 的 snake_case wire 名（与 `kind` 同一词表，如 `tool_use`、`turn_end`、`session_end`），由已验证的 ingress command 重建；provider 原始事件名（如 `PreToolUse`、`Stop`）**不**落盘。
- provider 提供的 `model`、`source`、`tool_name`、`session_ref` 无法被 pattern redactor 安全分类，live pipeline 在持久化前直接丢弃：live hook 写出的 lifecycle 行**不含** `model` / `tool_name` 键（`session_ref` 从不序列化），`source` 恒为 `null`；subagent 边界 `metadata.json` 的 `subagent.tool` / `subagent.source` 同样为 `null`。
- 可选字段只剩已脱敏的 `prompt`、`tool_input`、`tool_response`、`assistant_message`（按 kind 出现；subagent 边界行不写 `prompt`）。

实现约束：

1. `identity_scheme` 是 v2 的固定 enum：`native_replay_hmac_v2`（provider-native replay key 经 repository HMAC）、`fallback_action_hmac_v1`（无 native replay key 的 action HMAC）、`generic_lifecycle_uuid_v5` 与 `import_uuid_v5`。它说明 writer 的 derivation，不是离线可验证的凭据；schema-v1 缺该字段时一律是 legacy opaque，绝不能推断为任一 HMAC 形式。
2. optional prompt、tool input/response、assistant message 只能在已脱敏后出现；provider 提供的 model / tool_name / source / session_ref 由 live hook writer 丢弃而非保留（见上方字段口径）；完整 prompt 只能进入 redacted transcript 或 explicit raw export 路径。
3. provider-native envelope 可在测试 fixture 中保留，但生产持久化默认禁止。需要 redacted detail 时走显式 detail/transcript 路径（无需授权门）；需要未脱敏 raw 时必须走 `--allow-raw` + audit log，且 raw export 不写回 `traces`。
4. `events/lifecycle.jsonl` 是 checkpoint 的记录 sidecar；`agent_session.metadata_json` 只能缓存小摘要和 OID，不得成为唯一事实源。当前 checkpoint/export/doctor 没有 canonical lifecycle JSONL parser，因此不得把这些命令的对象存在性检查表述为 identity 或 replay 验证。

**写入 pipeline**：

```text
provider hook/RPC stdin
  -> bounded read + UTF-8/JSON decode
  -> provider-specific parser
  -> canonical LifecycleEvent
  -> central validation + owner filtering + dedup
  -> redaction + path safety + size/chunk checks
  -> update agent_session summary
  -> append canonical event to session log
  -> on checkpoint boundary: build metadata/manifest/events/transcript RedactedBytes
  -> append_checkpoint_commit(ref=refs/libra/traces)
  -> UPSERT/probe agent_checkpoint catalog
  -> enqueue object_index for every blob/tree/commit that restore needs
```

所有箭头左侧失败时不得执行右侧写入。`agent_session` summary 写入失败、redaction 失败、path safety 失败、checkpoint object/ref/DB 写入失败都视为 fail-closed；optional extractor 失败可写 `partial=true`，但不能写 raw fallback。

**读取 pipeline**：

- `session list` / `checkpoint list`：只读 SQLite catalog，分页使用 keyset cursor；不得 touch transcript blob。
- `session show` 默认：读 SQLite + `metadata.json` 小 blob，显示 summary、status、content hash、token usage、files touched、partial/redaction 状态。
- `checkpoint show` 默认：只读 SQLite catalog，并且只输出固定白名单结构摘要：`checkpoint_id`、受限 `scope` 词表、Unix `created_at`、以及是否记录 parent snapshot。它不读取 `metadata.json` / manifest / transcript，也不渲染 session 标识、source locator 或 commitment、redaction detail、content hash 或任何 catalog object OID。
- `--detail`：可读 `events/lifecycle.jsonl` 和 `manifest.json`，仍不读 transcript body，除非显式 `--transcript`。这不是 lifecycle line 的语义/identity 验证路径。
- `--transcript` / export：按 manifest 读取 transcript blob，streaming + cap + redaction verification；若 blob 缺失，显示 `missing_object` 并建议 `doctor repair` 或重新同步。export 不解析或验证 lifecycle JSONL 的 `identity_scheme`。
- `--allow-raw`：只导出到用户指定路径，不写入 traces；必须写 append-only audit log。

**DB ↔ object 映射**：

| SQLite 字段 | Object/ref 对应 | 说明 |
|---|---|---|
| `agent_session.session_id` | event/checkpoint JSON `session_id` | Libra canonical id，通常为 `<provider>::<provider_session_id>` |
| `agent_session.agent_kind` | tree path `<agent_kind>`、event `agent_kind` | 必须来自 `AgentKind::as_db_str()`，不可写 CLI slug |
| `agent_session.provider_session_id` | event `provider_session_id` | provider 原生 session id，校验后保存 |
| `agent_session.metadata_json.transcript_path` | manifest source hint | 只能作为 hint；实际 checkpoint 读取以 manifest/OID 为准 |
| `agent_checkpoint.checkpoint_id` | `checkpoint/<shard>/<rest>/` | checkpoint stable id |
| `agent_checkpoint.tree_oid` | checkpoint root tree OID | doctor 必须验证存在且可解析 |
| `agent_checkpoint.metadata_blob_oid` | `metadata.json` blob OID | 私有 checkpoint artifact；只供显式授权的 reader/export 使用，绝不进入默认 `checkpoint show` |
| `agent_checkpoint.traces_commit` | `refs/libra/traces` commit hash | 来自 `CheckpointCommit.commit_hash` |

**schema versioning**：

- DB row `schema_version` 只描述 SQLite row shape。
- `metadata.json` / `manifest.json` / `events/lifecycle.jsonl` 各自带 external JSON `schema_version`；manifest 的 `lifecycle_events` role 记录 JSONL line schema（当前为 v2）。writer 与 fixture 维护这些版本契约；当前 checkpoint/export/doctor 不会交叉解析 sidecar 来强制验证同一 checkpoint 的 schema 或 identity 一致性。
- RPC `protocol_version` 只描述 external binary wire protocol，不得与 DB/external JSON 混用。
- AG-20 若新增 object layout 字段，只能 additive；删除/重命名必须提供 reader fallback、migration notes、schema pin test。

**与内部 AI object model 的边界**：

- external lifecycle event 可以被 review/investigate 消费为 evidence/provenance，但不能自动转成内部 `ToolInvocation` 或 `Task` 并触发 workspace mutation。
- 内部 `libra code` AgentRuntime 若要引用外部 checkpoint，只能保存 `agent_checkpoint.checkpoint_id` / `traces_commit` / OID 指针，不能复制 raw transcript 到 `AI_REF`。
- future bridge 只能从 redacted canonical event / manifest 读取证据；任何 fix/action 必须重新进入内部 AgentRuntime approval/sandbox/tool gate。

## Checkpoint 写序、崩溃恢复与并发窗口详细矩阵

> 本节把「强制补强项 #3/#4」和「持久化第 4 条」中的写序、崩溃窗口、并发风险与治疗措施表格化，作为 AG-20 实现与测试的直接输入。

| 阶段 | 操作 | 源码锚点 | 阶段成功后状态 | 阶段失败后状态 | 是否幂等 | 恢复/重试规则 |
|---|---|---|---|---|---|---|
| (a) | 写 redacted transcript / metadata / events blob | `append_checkpoint_commit` 内部 | loose blob 存在，尚未挂 tree/ref | 无垃圾，可重试 | 是（按 OID 去重） | 重试写即可 |
| (b) | 写 tree + enqueue `object_index` | `history.rs:914` | tree/blob 可被对象库遍历，cloud sync 可见 | loose object 存在但 cloud restore 可能缺失索引 | 是（按 OID 去重） | 重试 enqueue |
| (c) | ref CAS 提升 `refs/libra/traces` | `history.rs:307/749` | ref 指向合法 commit；`git show` 可见 checkpoint | loose object 仍可达（若 a/b 成功）但 ref 未更新 | 是（CAS 重试） | 重试 CAS；若旧 ref 已前进则冲突处理 |
| (d) | `agent_checkpoint` INSERT (`traces_commit` 列) | `runtime.rs:900` | catalog 行存在；`session list`/`doctor` 可见 | **ref 已提升但 catalog 缺失**（窗口 B 残留） | **否**（现状纯 INSERT） | AG-20 改为 UPSERT/探测；doctor repair 识别并补行 |
| (e) | 用户输出 / tracing span 结束 | caller | 用户感知成功 | 即使输出失败，(a)-(d) 已持久化 | — | 不rollback |

**并发窗口**：

- **窗口 A（loose-object）**：(a)→(b)→(c) 之间，ref 尚未指向新 commit，loose object 不可达。并发 `prune` 若按对象可达性扫描，可能误删未挂 ref 的 blob/tree。
  - 治疗：writer lease / in-progress marker 覆盖到 (c) 完成；或 prune 扫描时保留 in-progress marker 指向的 OIDs。
- **窗口 B（catalog-vs-ref）**：(c)→(d) 之间，ref 已指向合法 commit，但 `agent_checkpoint` 行未写入。`prune_checkpoint_commits` 是 catalog-driven rebuild，会重写 ref 并**丢弃**该合法 checkpoint。
  - 治疗：保护 ref / in-progress marker 必须覆盖到 (d) 完成；或 prune 重建前对比「ref 可达 commit 集」与「catalog 行集」，ref 多于 catalog 时 fail-closed 拒绝重建。

**`agent_session` 与 `agent_checkpoint` 创建顺序与 orphan 判定**：

- `agent_session` 行由 `SessionStart` lifecycle event 创建（`runtime.rs`），在首个 checkpoint 之前。`agent_checkpoint` 行由 `Stop`/`TurnEnd` event 触发写入（`runtime.rs:900`）。
- **session-without-checkpoint 是合法中间态**：active session 在产生第一个 `TurnEnd` 之前只有 `agent_session` 行、无 `agent_checkpoint` 行。`doctor` **不得**将无 checkpoint 的 session 标为 orphan。
- **checkpoint-without-session 是非法态**：`agent_checkpoint.session_id` 应 FK-cascade 到 `agent_session.id`；若 session 行缺失，doctor 当前已检测此 orphan（`doctor.rs:66`）。repair 策略：若 session 可从 ref/transcript 重建则补行；否则标 `missing_session` 需人工。
- **GC 不得清理 active session**：`agent_session` 行的 `ended_at` 为 NULL 时表示 session 仍在进行，GC/retention 不得删除其 checkpoints 或 transcript 对象。

**doctor repair 矩阵（AG-20 净新建）**：

| 不一致类型 | 检测方法 | 修复动作 | 是否自动 |
|---|---|---|---|
| DB 行指向缺失 commit/tree/blob | 遍历 `agent_checkpoint` 行，解析 `traces_commit`/tree/metadata_blob OID，检查对象存在性 | 若对象缺失但 ref 可达，可从 ref 重建 catalog 行；若对象真正缺失，标 `missing_objects` 需人工 | 部分自动 |
| ref 可达 commit 但无 catalog 行（窗口 B 残留） | 遍历 `refs/libra/traces` commit 祖先，与 `agent_checkpoint` 行 JOIN | INSERT 缺失行（幂等探测）；若 commit 元数据不可解析，标需人工 | 自动 |
| `object_index` 缺失 | 比对对象 OID 与 `object_index` 表 | 幂等 re-enqueue；若对象缺失，转上一条 | 自动 |

## 已验证 wire 契约（E1-E10）

> 本块是 AG-16~AG-24a 的冻结引用。**entire 侧**来自 2026-06-16 对 `/Volumes/Data/entireio/cli` 源码和 `/Volumes/Data/entireio/cli-checkpoints` 归档的逐项核对（根 `metadata.json` 4,377 个、per-session `metadata.json` 5,949 个、最大单 checkpoint 61 session、最大 `full.jsonl` 48,774,003 bytes（46.51 MiB）、唯一 `.zst` 路径 `e6/5d9bec561a/0/full.jsonl.zst`）。**Libra 侧 writer 布局**以本文「外部 Agent 持久化详细设计」为准（2026-06-23 冻结）。E4/E3/E8 刻意拆成 entire（import/reader/语义参考）与 Libra（writer/run wire）两层，避免把 entire 落盘形态误当作 Libra writer 目标。未来复跑若 entire 数字变化，先更新 E4-entire/E8-entire，再同步 `docs/development/internal/code-agent-runtime.md` 的 Gate 8 总览。

> **Parity 治理（防止「有意差异」退化为「过时」）**：entire 是活跃演进的外部项目，其 roster/能力/wire key 会变化。规则：(1) E1 `DeclaredCaps`/`DeclaredAgentCaps` 8 key、E2 `info` 字段、E3-JSONL/E4-libra/E6/E7/E8-libra wire key 的任何变更由 compat schema pin test 锁定 **Libra 侧**契约，entire 上游变化不自动跟进；(2) 每次复跑核对须在本节记录核对日期与 entire commit/版本（entire 基线 2026-06-16；Libra writer 基线 2026-06-23）；(3) 有意差异（保留 JSON-RPC 传输、Libra writer 使用 `checkpoint/<shard>/` + `manifest.json` + `events/lifecycle.jsonl` 而非 entire per-session 目录、首批 supported roster 只取 `claude-code`/`codex`/`opencode`（`grok`、`hermes`、`pi` 后续作为第一批之外的 supported 追加，`vogon` 仍不导入）、不把 Gemini/Cursor/Copilot/FactoryAI 暴露为 supported）一律标注为 **Libra 设计选择**而非待补差距，AG-24 closeout 复核时逐条确认其仍是「有意」而非「漏跟」。

### E1：Optional capability 集合 + `DeclaredCaps` / `DeclaredAgentCaps`

- entire `Agent` 核心方法包括 identity、transcript storage、legacy session/resume 能力；`ResolveSessionFile` 对未受信 `agentSessionID` 必须先做 session-id validation。
- optional capability interfaces 包括 `HookSupport`、`FileWatcher`、`ProtectedFilesProvider`、`TranscriptAnalyzer`、`PromptExtractor`、`TranscriptPreparer`、`TokenCalculator`、`ModelExtractor`、`TextGenerator`、`TranscriptCompactor`、`HookResponseWriter`、`RestoredSessionPathResolver`、`Launcher`、`SkillDiscoverer`、`SessionBaseDirProvider`、`SubagentAwareExtractor`、`SkillEventExtractor`、`CapabilityDeclarer`、`TestOnly`。
- `DeclaredCaps`（entire）与 `DeclaredAgentCaps`（Libra Rust 类型名）是同一 8-bool wire 契约的别名；序列化 key 冻结为：`hooks`、`transcript_analyzer`、`transcript_preparer`、`token_calculator`、`compact_transcript`、`text_generator`、`hook_response_writer`、`subagent_aware_extractor`。
- 故意不进 `DeclaredCaps`：`SessionBaseDirProvider`、`ModelExtractor`、`SkillEventExtractor`；`PromptExtractor` 无独立 key，gate 复用 `transcript_analyzer`。
- **external binary 的 gate 规则（必须移植，否则 AG-18 会自行发明语义）**：不进 `DeclaredCaps` 的三能力对 external `libra-agent-*` 的解锁依据 v1 `capabilities.methods[]` 是否声明对应 method（如 `model_extract` / `skill_events` / `session_base_dir`），未声明则该 method **fail-closed**（语义键 `ERR_AGENT_CAPABILITY_UNDECLARED`，真实 `LBR-*` 编号由 A3 分配）；built-in adapter 走 trait impl 直接判定，不经 8-bool。`PromptExtractor` 对 external 由 `transcript_analyzer=true` 解锁，不单独声明。schema pin test 须同时断言：(a) 序列化后恰好 8 个 snake_case key 不多不少；(b) 三非声明能力按 `methods[]` 解锁、`PromptExtractor` 复用 `transcript_analyzer` 的 gate 行为。

### E2：External plugin 协议

- Libra 使用 `libra-agent-<name>`，保留现有 JSON-RPC frame 传输；不照搬 entire 的 subcommand+stdio，但要对齐 `info`、protocol version、capability schema、PATH conflict、exec-bit、settings gate、repo-root/env、timeout 与 IO hard cap。
- `info` 响应字段：`protocol_version`、`name`、`type`、`description`、`is_preview`、`protected_dirs`、`protected_files`、`hook_names`、`capabilities`（E1 8-bool object）。⚠️ **同名异构告警**：此处的 `info.capabilities`（8-bool object）≠ 现网 v1 RPC 的 `capabilities` **method**（`{methods:[string]}`，`rpc.rs:375`，由 `negotiate_capabilities()` 缓存）；两者 wire 形状不同、不可混淆，并存与协商规则见 Phase 14「RPC 版本兼容矩阵」与下文「接口兼容性承诺矩阵」。
- method 集覆盖必备 read/write/resolve/chunk/reassemble/format-resume 与按 cap 解锁的 hooks、transcript analyzer/preparer、token/text、hook response、subagent-aware、compaction。
- 环境变量**注入**使用 `LIBRA_AGENT_PROTOCOL_VERSION`、`LIBRA_CLI_VERSION`、`LIBRA_REPO_ROOT`；不得复用 `ENTIRE_*`。⚠️ 同样关键的是**清除**：spawn 前必须 `env_clear()` 再注入 allowlist（见强制补强项 #2 与「落地执行补充规格 §2」），不得让子进程继承父进程的 `*_API_KEY`/`LIBRA_STORAGE_*`/`LIBRA_D1_*` 等凭证——「注入什么」与「清除什么」是两条独立契约。
- **trust / quarantine / provenance（AG-18 必落地）**：`agent.external_agents.enabled` 默认 `false`——关闭时 `rpc list`/`trust`/`invoke` 一律拒绝且不执行 PATH 扫描（`ERR_AGENT_EXTERNAL_AGENTS_DISABLED`，`untrust` 豁免）；开启后未知 `libra-agent-*` 只 quarantine（`quarantined:true` + reason），不注册、不 invoke；`libra agent rpc trust` 记录 path/sha256/device/inode/mtime（world-writable 父目录拒绝信任）；hash 或 inode 变化重新 quarantine（`ERR_AGENT_PROVENANCE_REJECTED`）；built-in slug 冲突 skip-and-log（`ERR_AGENT_BUILTIN_SLUG_IMPERSONATION`）。
- protocol version mismatch fail closed（`ERR_AGENT_PROTOCOL_VERSION_MISMATCH`）；**开启后的** discovery 对单个不合规 binary fail-open=skip-and-log（整体不中断；门禁关闭时根本不发生 discovery）；`rpc invoke` 不得调用未声明 method（`ERR_AGENT_CAPABILITY_UNDECLARED`）；env/stderr/redaction 安全失败（`ERR_AGENT_IO_REDACTION_SECURITY_FAILURE`）；invoke timeout/broken-pipe/malformed-frame 传输失败（`ERR_AGENT_RPC_TRANSPORT_FAILED`）。

### E3：Lifecycle event 模型

#### E3-enum（Rust dispatcher）

- entire 标准事件是 `SessionStart`、`TurnStart`、`TurnEnd`、`Compaction`、`SessionEnd`、`SubagentStart`、`SubagentEnd`、`ModelUpdate`、`ToolUse`。
- Libra 已有 `LifecycleEventKind` 11 变体和 dispatcher 原语；AG-19 的真实 delta 是补 `SubagentStart`/`SubagentEnd`、first-writer-wins owner filtering、Codex trust-gap，以及 provider parser 与 checkpoint writer 解耦。
- owner filtering：`SessionStart`/`TurnStart` 豁免，其余事件若 recorded owner agent kind 不匹配则 skip，防多 provider 转发重复 checkpoint；第一批测试只要求覆盖 Claude Code/Codex/OpenCode。
- Codex trust-gap：结构性比较 repo hook 声明与本地已批准状态，只在 Codex `SessionStart` banner 提示待批准 hook 数。
- **未知 event type 处理**：当外部 agent 新版本发出 Libra 尚不识别的 lifecycle event type 时，dispatcher 必须 skip-and-log（标 `unknown_event_type` warning），不得 panic、不得写入 checkpoint、不得阻断后续已知事件处理。`LifecycleEventKind` 须用 `#[non_exhaustive]` 标注（或在 match 中保留 `_ =>` 兜底分支），防止新增变体时遗漏处理。

#### E3-JSONL（checkpoint/session 持久化 wire）

- Libra writer 的 canonical lifecycle 证据源是 `events/lifecycle.jsonl`（见「外部 Agent 持久化详细设计」）。当前 writer 输出 schema v2；每行 JSON 带 `schema_version`、`event_id`、必填的类型化 `identity_scheme`、`kind`（snake_case，对齐 `LifecycleEventKind` wire 名）、`agent_kind`、`session_id`、`provider_session_id`、`timestamp`、`source`、`partial`、`provenance` 及按 kind 的可选字段。schema v1 缺少 `identity_scheme` 时永远是 opaque legacy data，不能从 UUID 或附加字段推断 HMAC/replay；checkpoint/export/doctor 目前只做 best-effort 对象/manifest 检查，不把该 sidecar 当作 identity verifier。
- provider-native hook envelope **不得**直接落盘；parser 只产 `LifecycleEvent`，writer 只写 redacted canonical JSONL。
- session 级 append-only log（`.libra/sessions/agent/<session_id>/events.jsonl`）与 checkpoint 内 `events/lifecycle.jsonl` 使用同一 canonical schema。
- invalid envelope / path / UTF-8 校验失败 fail-closed（`ERR_AGENT_HOOK_ENVELOPE_INVALID`），不回显 raw stdin。

### E4-entire：Checkpoint/export import & legacy reader

- 分片布局：`<id[:2]>/<id[2:]>/N/`，checkpoint id 12 lowercase hex。
- root `metadata.json`（CheckpointSummary）key：`cli_version`、`checkpoint_id`、`strategy`、`branch`、`checkpoints_count`、`files_touched`、`sessions`、`token_usage`、`combined_attribution`、`has_review`、`has_investigation`。
- per-session `metadata.json`（CommittedMetadata）key：`cli_version`、`checkpoint_id`、`session_id`、`strategy`、`created_at`、`branch`、`checkpoints_count`、`save_step_count`、`files_touched`、`agent`、`model`、`turn_id`、`is_task`、`tool_use_id`、`transcript_identifier_at_start`、`checkpoint_transcript_start`、`token_usage`、`skill_events_version`、`skill_events`、`session_metrics`、`summary`、`initial_attribution`、`prompt_attributions`、`kind`、`review_skills`、`review_prompt`、`investigate_run_id`、`investigate_topic`。
- per-session 产物：`full.jsonl`（或 `.zst`）、`prompt.txt`、`content_hash.txt`、可选 `context.md`。
- `content_hash.txt` = `sha256:<64-lowercase-hex>` 且无换行；reader 兼容 legacy bare hex。
- 真实 fixture 必须覆盖 multi-session、缺失 optional 文件、`full.jsonl.zst`、旧记录无 `model`、裸 UUID `session_id`、接近 50 MiB transcript。
- **legacy 兼容方向表（E4-entire reader；Libra writer 见 E4-libra）**：

  | legacy 形态 | reader 方向 | Libra writer 方向 |
  |---|---|---|
  | `content_hash` 裸 hex（无 `sha256:`） | 容忍并接受 | 必带 `sha256:` 前缀 |
  | 旧记录无 `model` 字段 | 容忍并标 `model: unknown`（partial metadata） | 始终写 `model` |
  | 裸 UUID `session_id` | 容忍 | 保留原值不规范化（便于与 entire 归档比对） |
  | `.zst` 取代 `full.jsonl` | 必须能解 `.zst` 与未压缩两种 | 见 E4-libra manifest 声明 compression |

- **用途边界**：E4-entire 只用于 import fixture、legacy reader、与 cli-checkpoints 归档比对；**不是** Libra AG-20 writer 目标。

### E4-libra：Checkpoint/export writer layout

- Writer 目标 tree（AG-20 固定，见「外部 Agent 持久化详细设计」）：

  ```text
  checkpoint/<checkpoint_id[0..2]>/<checkpoint_id[2..]>/
    metadata.json
    manifest.json
    events/lifecycle.jsonl
    transcript/<agent_kind>.jsonl
    redaction_report.json
    content_hash.txt
    reasoning/encrypted/<sha256>  (only when artifacts present)
  ```

- `metadata.json`：checkpoint-level 摘要；**不**复制 entire per-session `CommittedMetadata` 全字段。
- `manifest.json`：logical role → OID、byte length、media type、compression、redaction state、schema_version；大 transcript 分片路径相对 manifest 声明（见 E5）。
- `events/lifecycle.jsonl`：E3-JSONL canonical event；**不**写 `prompt.txt`/`context.md` 为独立 sidecar。
- `transcript/<agent_kind>.jsonl`：redacted transcript bytes；非 JSONL 源格式可写 `.bin`，manifest 声明 `media_type`/`format`。
- `redaction_report.json`：规则命中统计，不含原文；Hermes 与 Pi 显式 import 的例外见上文（`hermes_retained`、本 turn 的 `pi_retained`）。
- `content_hash.txt`（AG-20 冻结定义，writer 实现 `history::checkpoint_content_hash`）：`sha256:<64-lowercase-hex>`、无换行；对 manifest `content_hash.coverage` 声明顺序（`metadata`、`lifecycle_events`、`transcript`、`redaction_report`）下各 entry 字节的**串联**做 sha256。transcript 取逻辑（分片重组后）字节流，因此 hash 对 E5 分片不变；`manifest.json`（在 hash 之后写入、声明包括 content_hash 在内的全部 entry）与 `content_hash.txt` 自身不在覆盖内（自引用不可能）。reader 兼容 legacy 裸 hex（与 E4-entire 表同口径，helper `history::parse_content_hash`）。
- `metadata.json` external schema v2（AG-20，additive）：v1 全字段保留，新增 `model`。字段始终存在，但 live hook writer 在持久化前已丢弃 provider 提供的 model（不可信、无法安全 redaction），因此 live hook checkpoint 的 `model` 恒为字面量 `"unknown"`（`tests/agent_checkpoint_export_test.rs::metadata_model_field_drops_untrusted_event_model`）；writer 仍容忍事件携带的 string/object model 形态（`checkpoint_model_field`），以镜像 E4-entire 容忍口径。
- 仍保留 `refs/libra/traces`、SQLite `agent_*` catalog 与 Libra object 存储。
- import/reader：须能读 E4-entire fixture 并映射到 Libra canonical layout；export 默认输出 E4-libra。

### E4-libra-v1：升级前 Libra 存量布局（legacy reader 兼容）

改造前（当前 `history.rs` writer）的存量 checkpoint 布局为：

```text
checkpoint/<checkpoint_id[0..2]>/<checkpoint_id[2..]>/
  metadata.json
  events/<provider>.jsonl
  transcript/<provider>
```

无 `manifest.json`、`redaction_report.json`、`content_hash.txt`。兼容承诺（与 plan.md Task A5 同口径）：

- reader（metadata-first list、safe-summary show、detail/transcript）与 doctor 必须把该布局识别为 **legacy-v1**，而不是 AG-20 的三类不一致；不得误报缺 manifest，不得触发 repair 改写。
- v1 checkpoint 的 show/transcript 走无 manifest 的 fallback 解析；writer 只输出 E4-libra，新写入不得再产生 v1 布局。
- `tests/fixtures/agent_checkpoints/` 必须包含一个由改造前 writer 生成的 v1 布局 fixture 供回归。
- `agent_kind=gemini` 的存量 session/checkpoint 行继续可读（read-only）；doctor 对残留 gemini hooks 配置给出指向卸载通道（AG-17 gemini uninstall-only 契约）的 actionable 提示。
- v1→E4-libra 提供 migration notes 与 schema pin test；reader fallback 为主路径，`refs/libra/traces` 一次性 backfill/重写为可选项，不做则 release notes 说明 v1 checkpoint 长期以 legacy 形态可读。

`agent doctor` 对重复分片按序核对各路径与树中 OID，索引按 OID 修复一次。旧版 doctor 可能对这类快照误报缺失，请升级后复核。

### E5：Transcript chunking

- 对已脱敏的完整正文按整行贪心分片，软目标 256 KiB。长行独占一片，单行与单片硬上限均为 50 MiB。单片沿用 oid，多片在 parts 中按 .001 至 .999 声明有序路径。超过 999 片或序列化清单超过 1 MiB 时，将软目标倍增至多 50 MiB 后重算。仍超限则拒绝发布。保留 CRLF、末尾无换行和重复位置。逻辑内容哈希独立于物理布局，历史快照不重写。
- JSONL 按行边界切，单行超硬上限报错；OpenCode/Codex 若使用 whole-JSON 或非 JSONL transcript，必须通过 trim 后 JSON object + agent-specific root key 判断并写 fixture 固定。
- Libra 已有 `TranscriptChunker` trait（无 impl）；AG-20/AG-21 必须补 line-safe chunk/reassemble、manifest 相对路径声明、可选压缩和 lazy detail。
- **manifest-relative chunk paths**：分片 OID/路径必须在 `manifest.json` 中列出 logical role（如 `transcript/claude_code.jsonl.001`），`doctor`/export/`--transcript` 只通过 manifest 解析，不得硬编码 entire 式 `N/full.jsonl.%03d` 路径。chunk 文件名的 `<agent_kind>` 段与 E4-libra 相同，必须取 `AgentKind::as_db_str()` 的 snake_case 形态（`claude_code`），不得写 CLI slug（`claude-code`）。

### E6：Token usage

JSON key 冻结为 `input_tokens`、`cache_creation_tokens`、`cache_read_tokens`、`output_tokens`、`api_call_count`、`subagent_tokens`。AG-21 必须写 entire 到 Libra `CompletionUsageSummary` 的显式映射函数与测试。

### E7：Skill event

`SkillEvent` 结构包含 `ID`、`EventType`、`Skill{Name}`、`Source{Agent,Signal,Confidence}`、`TurnID`、`Timestamp`、`TranscriptAnchor`、`Native`、`Collapse`。EventType 为 `prompt_invocation` / `tool_invocation`；signal 为 `input_slash_command` / `prompt_slash_command` / `skill_tool_use`。首批 curated registry：`claude-code` -> `/review`,`/security-review`,`/simplify`；`codex` -> `/review`；`opencode` -> `/review`（若 OpenCode 上游无等价 slash command，必须在实现 PR 改为 empty 并解释原因）。

### E8-entire：Review / Investigate / Launch 语义

- review：多 reviewer 并发、fan-in channel、串行 sink dispatch；findings 是 agent stdout 自由文本，`--fix` 才启发式解析 severity/ID/title/body。Libra 可以增强结构化 manifest，但必须标注这是 Libra 增强，不是 entire parity。
- investigate：strict round-robin，`RunState` 持久化 `run_id/topic/agents/max_turns/quorum/completed_rounds/turn/next_agent_idx/stances/findings_doc/starting_sha/started_at/updated_at/pending_turn`；单线程写 `findings.md`；issue-link/untrusted seed 默认只读，非交互必须显式允许。
- launch/fix：剥离 review/investigate provenance env 后进入普通 session。Libra 的 mutating fix 必须桥接回内部 AgentRuntime serialized queue、approval/sandbox/tool gate；observed external agent 只能提供 transcript、hook event、findings、manual attach/provenance。
- ⚠️ **fix-bridge 前置（plan-20260715 W6-02 重启条件已登记）**：内部 AgentRuntime **serialized mutating 入口已就绪**，锚点：
  - `AgentRuntimeHandle::submit` / `AgentRuntimeWorker` 串行 turn queue（`src/internal/ai/runtime/worker.rs`）
  - confirmed-plan execution：`submit_confirmed_plan_execution`（`src/internal/ai/runtime/plan_execution.rs`），默认 Web 经 `HeadlessPhase1Command::StartPlanExecution`
  - 共享 mutating 安全边界：`runtime::hardening` + 既有 tool-loop approval/sandbox/ACL（`ensure_plan_execution_mutating_gate`）
  **2026-08-24 DF-09 状态**：`review --fix` 通过 `runtime::fix_bridge` 和
  `runtime::fix_execution` 接入运行中 `libra code --control write` 的
  loopback/token/controller 路径；固定请求不含外部 findings，且不创建第二条 queue。
  submit 前必须观察到 `idle`、无 pending interaction、无 plan-execution repair；遗留
  状态以 `LBR-AGENT-040` 拒绝且不提交，防止重试消费上一轮的 approval/repair。
  前台 CLI 只转发用户明确输入的 plan、用户输入、network、approval、sandbox 与 ACL
  选择，所有 mutation 仍走既有 `submit_confirmed_plan_execution`、hardening 和 tool-loop
  gate。工具或 sandbox 拒绝在任何 patch 报告前以 `LBR-AGENT-039` 停止；工具失败返回
  既有的确定性 `repair_required` 状态，而不是静默成功；只有运行时投影新 patchset 时才
  报告 `patch_applied: true`。无 runtime 或无授权仍为 `LBR-AGENT-010`，
  `ReviewFixInput::UntrustedSeed` 在发现 control endpoint 前拒绝为
  `LBR-AGENT-011`。**2026-08-25 DF-04 状态**：`investigate fix` 校验已有 run 后
  复用同一 controller lifecycle 与 runtime helper，提交独立的编译期固定请求；run id、
  topic、stances、findings、attachments 均不进入请求。它不创建第二条 queue、hardening
  表或 approval 表，无 runtime 时同样保持 `LBR-AGENT-010`。

### E8-libra：Review / Investigate run wire

- Run state 目录：`.libra/sessions/agent-runs/<run_id>/`（见「落地执行补充规格 §5」），最小文件集：`state.json`、`findings.md`、`manifest.json`、`reviewers/<agent_slug>.stdout.redacted.log`、`reviewers/<agent_slug>.stderr.redacted.log`。
- `manifest.json` 必含：`schema_version`、`run_id`、`kind`（`review|investigate`）、`agents`、`starting_sha`、`target_scope`、`terminal_state`、`created_at`、`updated_at`、`findings_oid`（如已写对象）、`redaction_report`、`manual_attach`。
- `state.json` 承载 E8-entire 语义字段（round-robin、`pending_turn`、`stances`、`quorum` 等）；investigate 单线程写 `findings.md`，review fan-in 后串行 sink。
- untrusted seed 进入 mutating workflow 须显式 flag（`ERR_AGENT_UNTRUSTED_SEED_FOR_MUTATION`）；read-only 路径默认拒绝。

### E9：Agent roster

entire 当前是 1 stable（`claude-code`）+ 7 preview（`codex`、`copilot-cli`、`cursor`、`factoryai-droid`、`gemini`、`opencode`、`pi`）+ 1 test-only canary（`vogon`）+ external 动态。Libra 当时（AG-16 基线）源码保持 7 known `AgentKind`（其后 GK-01 加入 `grok`、HM-01 加入 `hermes`、PI-01 加入仅 identity 的 `pi`，现为 10 个），但本文执行目标的第一批 supported roster 固定为 `claude-code` / `codex` / `opencode`。`gemini`、`cursor`、`copilot`、`factory-ai`、`pi`、`vogon` 和未知 external slug 必须 quarantine/unsupported，不直接写入新的 supported capability rows，也不得在 `list/status --json` 中标为 supported、hook-installable 或 launchable。

### E10：稳定错误码语义目录（fail-closed 目录）

所有 E2/E3/E4-libra/E8-libra fail-closed 路径须映射到 `StableErrorCode`（见强制补强项 #8 与「落地执行补充规格 §4」）。**本表语义键的真实编号已由 A3 于 2026-07-04 分配**（`LBR-AGENT-002`~`011`，见 `docs/error-codes.md` 与 `src/utils/error.rs` pin 测试；`LBR-AGENT-001` 早已发布为 `AgentBudgetExceeded`，未被复用；`LBR-AGENT-012` 由 A3 实现切片按 codex review 结论补分配——timeout/broken-pipe/malformed-frame 不再复用 `007` 的 IO-cap/redaction 语义）。

| 语义键 | 真实编号（A3 已分配，2026-07-04） | 触发条件 | 主要 AG |
|---|---|---|---|
| `ERR_AGENT_EXTERNAL_AGENTS_DISABLED` | `LBR-AGENT-002` | external agents 未启用但请求 list/`libra-agent-*` trust/invoke（`untrust` 不受门禁——撤销信任只会收紧安全面；`trust --dir` 与 provider-exporter 信任（DR-04b，如 `trust opencode`）为纯准备动作，不扫 `$PATH`、本身不启用任何面，亦不受此门禁） | AG-18 |
| `ERR_AGENT_PROTOCOL_VERSION_MISMATCH` | `LBR-AGENT-003` | protocol version mismatch | AG-18 |
| `ERR_AGENT_CAPABILITY_UNDECLARED` | `LBR-AGENT-004` | undeclared capability / method | AG-18 |
| `ERR_AGENT_PROVENANCE_REJECTED` | `LBR-AGENT-005` | provenance 拒绝或 hash 变化 | AG-18 |
| `ERR_AGENT_BUILTIN_SLUG_IMPERSONATION` | `LBR-AGENT-006` | built-in slug impersonation | AG-18 |
| `ERR_AGENT_IO_REDACTION_SECURITY_FAILURE` | `LBR-AGENT-007` | env/stderr/redaction 安全失败 | AG-18/AG-19 |
| `ERR_AGENT_HOOK_ENVELOPE_INVALID` | `LBR-AGENT-008` | hook envelope size/UTF-8/JSON/schema/path 校验失败 **（A0-03 已 emit，ACF-01 已集中 ingress）**：`capture::ingress` 的校验点统一携带 `HookEnvelopeInvalid` marker，`command/hooks.rs::map_capture_ingest_error` 为安装的 Claude 与隐藏的 agent 入口附加该码（exit 128，`--json` 带 `error_code`）；DB/存储/redaction 等运行时失败保持裸 fatal 以免误标。Codex 安装入口按 host policy 保持 sanitized fail-open acknowledgement，绝不写入无效 frame。 | AG-19 / ACF-01 |
| `ERR_AGENT_CHECKPOINT_STORE_INCONSISTENT` | `LBR-AGENT-009` | checkpoint ref/DB/object 恢复/操作失败 **（A0-03 已 emit）**：`command/agent/checkpoint.rs` 的 rewind 在 `parent_commit` OID 非法或其 commit/tree 对象缺失时附加该码（exit 128）。`doctor` 保持「报告 + exit 0」诊断契约（把错误 envelope 混入报告会破坏 `--json` 消费者），store 不一致由 checkpoint 操作侧 fail-closed 暴露 | AG-20 |
| `ERR_AGENT_FIX_BRIDGE_UNAVAILABLE` | `LBR-AGENT-010` | `review --fix` 或 `investigate fix` 无法发现或授权活跃的 `libra code --control write` runtime | DF-03 / DF-04 |
| `ERR_AGENT_UNTRUSTED_SEED_FOR_MUTATION` | `LBR-AGENT-011` | `ReviewFixInput::UntrustedSeed` 在 control discovery 之前拒绝，任何外部 finding/issue/transcript 都不能经 DF-03/DF-04 admission 进入运行时 | DF-03 / DF-04 |
| `ERR_AGENT_RPC_TRANSPORT_FAILED` | `LBR-AGENT-012`（A3 实现切片补分配） | rpc invoke timeout、broken pipe/子进程提前退出、malformed JSON-RPC frame（IO hard-cap 超限仍归 `007`） | AG-18 |
| `ERR_AGENT_TRACES_PUSH_DIVERGED` | 未分配（A5 方案 (b) 时在其 slice 分配） | prune/rewrite 后 `agent push` 遇 `refs/libra/traces` 非快进发散（仅当 plan.md A5 选定方案 (b) 稳定错误码 + 重推出口时启用；方案 (a) force-with-lease 等价语义无需新码） | AG-20 |
| `ERR_AGENT_RAW_ACCESS_DENIED` | `LBR-AGENT-013`（A8.5 实现切片分配） | `checkpoint export --raw`（或等价 raw 未脱敏访问）未带 `--allow-raw` → fail-closed 拒绝；redacted `--detail`/`--transcript` 路径无需授权门；拒绝与授权均写 `agent_audit_log`（granted 0/1） | AG-24a |
| `ERR_AGENT_RUN_QUEUE_FULL` | `LBR-AGENT-014` | **（A0-04 已 emit）** review/investigate run 启动时共享 admission 队列已满（活动 run 超过 `agent.max_concurrent_runs` 且等待队列达 cap 10）→ fail-closed 拒绝（exit 128，`--json` 带 `error_code`）；slot 由 RAII + PID stale-reclaim 释放 | A0-04 / §12 |

真实 `LBR-*` 编号以 `docs/error-codes.md` 为准；新增/重命名须同步 `compat_error_codes_doc_sync`，并补同码不得映射多个 variant 的唯一性守卫。

### 接口兼容性承诺矩阵

> 本节明确 `libra agent` public surface 的兼容承诺，防止后续字段/命令重命名破坏脚本与外部 binary。

| Surface | 兼容承诺 | 版本轴 | 变更流程 |
|---|---|---|---|
| `libra agent status/enable/disable/session/checkpoint/clean/doctor/push/rpc` 子命令 | 保留 canonical 入口；新增子命令 additive | CLI 语义 major | 删除/重命名需 deprecation cycle + release notes |
| `libra agent list/add/remove` | `status`/`enable`/`disable` 的 alias，**严格同语义/退出码/JSON** | CLI 语义 major | alias 只增不减；canonical 变更自动继承 |
| `--json` 输出字段名 | additive only；删除/重命名需 `schema_version` bump + migration notes | external-JSON `schema_version` | 加 compat snapshot test |
| capability matrix JSON（`list/status --json`） | additive only；`supported`/`hook_installable`/`launchable_*` 语义冻结 | external-JSON `schema_version` | roster 变更同步 docs + architecture guard |
| RPC v1 `capabilities` method | 至少保留一个 release window | RPC `protocol_version` | v2 binary 必须继续应答 |
| RPC v2 `info` method | 字段 additive；`protocol_version` 显式 | RPC `protocol_version` | 与 v1 协商语义加 snapshot test |
| E4-libra `metadata.json` / `manifest.json` | additive only；key 重命名需 migration + backfill | external-JSON `schema_version` | fixture 覆盖旧格式 |
| E3-JSONL `events/lifecycle.jsonl` 行 shape | v2 writer 必带 typed `identity_scheme`；`kind` additive；删除/重命名 kind 或 scheme 需 migration notes。v1 缺 scheme 永远是 opaque legacy data | per-line `schema_version` | event schema pin test；checkpoint/export/doctor 当前不把它当作 replay-verification parser |
| `redaction_report.json` | additive only | external-JSON `schema_version` | redaction fixture |
| E8-libra review/investigate `manifest.json` | additive only | external-JSON `schema_version` | workflow fixture |
| `AgentKind` enum / SQL CHECK | 新增变体需 migration + 文档 roster + architecture guard | DB `schema_version` + roster | 三者一致守卫 |
| E4-entire legacy reader（bare hex、missing model、UUID session_id、`.zst`） | 永久 reader 兼容 | — | writer 走 E4-libra，不带 legacy 形态 |
| E4-libra-v1 存量布局（无 manifest/redaction_report/content_hash） | 长期 reader/doctor 兼容（legacy-v1 分类，不误报不 repair） | — | writer 只输出 E4-libra；一次性 backfill 可选，见 E4-libra-v1 节 |

### Rust 契约草图（AG-16 pin）

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeclaredAgentCaps {
    pub hooks: bool,
    pub transcript_analyzer: bool,
    pub transcript_preparer: bool,
    pub token_calculator: bool,
    pub compact_transcript: bool,
    pub text_generator: bool,
    pub hook_response_writer: bool,
    pub subagent_aware_extractor: bool,
}

pub trait CapabilityDeclarer {
    fn declared_capabilities(&self) -> DeclaredAgentCaps;
}
```

Schema pin test 必须断言序列化后的 8 个 snake_case key 精确匹配 E1，不多不少。

### `AgentKind` 命名映射规则（snake_case ↔ kebab-case ↔ short-form aliases）

`AgentKind` 枚举（`src/internal/ai/observed_agents/adapter.rs:27`）在 6 个域之间通过显式函数转换，**不是**简单的字符串替换。各域命名风格与示例：

| 域 | 命名风格 | 示例 | 来源/接口 |
|---|---|---|---|
| Rust `AgentKind` 枚举变体 | PascalCase | `ClaudeCode`, `FactoryAi` | `pub enum AgentKind`（`adapter.rs:27`） |
| DB value（`agent_session.agent_kind`） | snake_case | `claude_code`, `factory_ai` | `AgentKind::as_db_str()`（`adapter.rs:40`） |
| DB value 反向解析 | snake_case（strict） | `claude_code` → `Some(ClaudeCode)`；`claude-code` → `None` | `AgentKind::from_db_str()`（`adapter.rs:66`，**strict mode，kebab 一律拒绝**） |
| CLI slug（`--agent`, `status` 输出, JSON `slug`） | kebab-case | `claude-code`, `factory-ai` | `AgentKind::as_cli_slug()`（`adapter.rs:81`） |
| CLI slug 反向解析 | kebab + snake + short form aliases | `claude-code` / `claude_code` / `claude` → `Some(ClaudeCode)` | `AgentKind::from_cli_slug()`（`adapter.rs:96`，**permissive mode**） |
| SQL CHECK constraint | snake_case | `'claude_code'`, `'factory_ai'` | migration `2026050303:17` |
| ~~当前代码 `STABLE_AGENT_SLUGS`~~（历史锚点，2026-07-04 AG-17 落地时删除） | kebab-case | 曾为 `"claude-code"`, `"gemini"`（旧 `mod.rs:216`） | CLI roster 现从 AG-16 registry（`observed_agents/registry.rs` `supported_slugs()`）派生，无独立常量 |
| 第一批 supported roster | kebab-case | `"claude-code"`, `"codex"`, `"opencode"` | 本文“第一批支持项目”；实现时应作为 capability matrix 的 supported 事实源 |
| external binary 命名 | kebab-case | `libra-agent-claude-code` | `RPC_BINARY_PREFIX = "libra-agent-"`（`rpc.rs:50`） |

**Short-form aliases**（仅 `from_cli_slug` 接受，DB 与 binary 命名永远不会使用）：
- `"claude"` → `ClaudeCode`
- `"open-code"` → `OpenCode`
- `"github-copilot"` → `Copilot`
- `"factory"` → `FactoryAi`

**规则**：
1. **所有新增 `AgentKind` 变体必须同时更新以下 6 个域**，不得遗漏：Rust enum、`as_db_str`/`as_cli_slug` 双向转换、SQL CHECK migration、docs roster、第一批 supported roster（仅当明确进入支持范围）、external binary 命名。
2. **转换函数不依赖字符串 transform**：现有实现使用 `match` 显式列举，不做 `"-"` → `"_"` 自动转换。新增变体必须**同时**更新 4 个 match 表（`as_db_str`、`as_cli_slug`、`from_db_str`、`from_cli_slug`），不依赖"自动推导"。
3. **双向不变量**：
   - `AgentKind::as_db_str(k) → from_db_str` 必须恒为 `Some(k)`
   - `AgentKind::as_cli_slug(k) → from_cli_slug` 必须恒为 `Some(k)`
   - 反向：`from_db_str` 仅接受 snake_case；`from_cli_slug` 接受 kebab/snake/short-form aliases。
4. **回归测试（已存在，固定命名映射）**（`src/internal/ai/observed_agents/adapter.rs` 单元测试）：
   - `agent_kind_round_trip`（`:261`） — round-trip `as_db_str`/`as_cli_slug` 双向
   - `agent_kind_accepts_underscore_aliases`（`:269`） — 接受 underscore alias
   - `agent_kind_rejects_unknown`（`:285`） — 拒绝未知 kind
   - `agent_kind_from_db_str_round_trips_every_variant`（`:297`） — 7 个变体 round-trip
   - `agent_kind_from_db_str_rejects_cli_slug_aliases_and_unknowns`（`:315`） — strict mode 拒绝 kebab
   - `agent_kind_as_db_str_pins_seven_snake_case_strings`（`:338`） — pin 7 个 snake_case 字面量
   - `agent_kind_as_cli_slug_pins_seven_hyphenated_strings`（`:356`） — pin 7 个 hyphenated 字面量
   - `agent_kind_from_cli_slug_accepts_short_form_aliases`（`:375`） — short form aliases
   - `agent_kind_all_returns_seven_variants_in_registration_order`（`:394`） — `all()` 顺序固定
5. **新增变体的 architecture guard**：在 `compat_agent_architecture_guard` target（已规划，Wave 1）中添加 `agent_kind_variant_count_matches_sql_check` 与 `agent_kind_roundtrip_from_db_and_cli_slug` 守卫，断言：
   - `AgentKind::all().len() == SQL CHECK 条目数`（migration 中枚举）
   - 对每个变体，`from_db_str(as_db_str(k)) == Some(k)`
   - 对每个变体，`from_cli_slug(as_cli_slug(k)) == Some(k)`
6. **external binary slug 发现**（`discover_rpc_agents`）：kebab-case slug 直接匹配（无 short-form alias 解析），不做 re-hydration 到 snake。未知 slug 走 quarantine/unsupported，不写入 `agent_session.agent_kind` CHECK enum。

## 与参考代码的功能差距分析

> **核对基线（2026-06-16）**：本章基于 `/Volumes/Data/entireio/cli`（Go 实现的 entire CLI，功能参考）与 `/Volumes/Data/entireio/cli-checkpoints`（entire 落盘的 checkpoint 归档）的**当前**源码逐项核对，并对照 Libra 现仓库实现。每条差距都映射到本文 AG-16~AG-24a 与上文 E1–E10 wire 契约。旧 d0a714 分析版的 10 节结论已并入此处并升级为 source-grounded 形态；旧分析里引用的 `/run/media/eli/...` 路径与"9 agents"等口径以本章为准。

### 参考项目说明

- `/Volumes/Data/entireio/cli`：entire CLI 的 Go 实现，提供完整的 agent 捕获、hook 分发、多 agent 协作、review / investigate / spawn 等能力。核心包：`cmd/entire/cli/agent/`（capability 模型、registry、event、chunking、skill events、external 插件）、`cmd/entire/cli/lifecycle.go`（生命周期 dispatcher）、`cmd/entire/cli/{review,investigate}/`、`cmd/entire/cli/checkpoint/`。
- `/Volumes/Data/entireio/cli-checkpoints`：entire 运行产生的 checkpoint 数据归档（非源代码），按 `<id[:2]>/<id[2:]>/N/` 分片，含 `metadata.json`、`full.jsonl`、`context.md`、`prompt.txt`、`content_hash.txt`。它反映 entire 实际落盘的 checkpoint 数据模型，是 Libra checkpoint 丰富度与 fixture 的参考来源。

### 1. Agent 命令面差距（→ AG-17）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| `entire agent list`：列出已安装和可用的 agents，安装项标 `✓` | 无 `libra agent list`；只有 `status` | 缺少面向用户的 agent 目录/安装状态一览命令 |
| `entire agent add <agent>` / `remove <agent>`，支持 `--local-dev`、`--force` | `libra agent enable` / `disable`，无 `--local-dev` / `--force` | 安装/卸载语义和选项不完整；本地开发迭代和强制重装场景未覆盖；第一批仅 `claude-code`/`codex`/`opencode` 可进入 supported/installable 目标 |
| `entire hooks <agent> <verb>`：按 agent 的 `HookNames()` 动态注册顶层 hook verb | `libra hooks <provider> <subcommand>` 与隐藏 `libra agent hooks` 存在，但按 provider 硬编码、不按 agent 动态注册 | hook 分发层与 agent registry 未完全打通；新增 agent 需手动改命令代码 |

落地：`list` 作为 `status` 的 focused listing；`add <name>`/`remove <name>` 等价 `enable`/`disable --agent <name>`，**旧入口保持 canonical 不删除**；JSON list 字段冻结 `slug/agent_kind/stability/hook_installable/installed/transcript_readable/external_binary`（安装态 wire key 统一为 `installed`，以「第一批支持项目」capability matrix 为唯一事实源，不引入 `hooks_installed` 别名）。alias 精确契约（避免「alias 比 canonical 功能多」或退出码分叉）：

1. alias 必须与 canonical **严格同语义、同退出码、同 JSON 形状**：`add` == `enable --agent`，`remove` == `disable --agent`；`add`/`remove` **无 name** 时与无参 `enable`/`disable` 一致，作用于全部 stable agents（`mod.rs:117` 「Empty means all stable agents」）。任何 alias-only 的行为差异视为契约违规。
2. `--local-dev`/`--force` 若实现，必须**同时**挂在 canonical `enable`/`disable` 与 alias 上，不得只给 alias，以保持「旧入口 canonical」的完整性。
3. 明确并统一 `add gemini` / `add cursor` / `add copilot` / `add factory-ai` 与对应 `enable --agent <name>` 在「非第一批 supported roster」输入上的行为：必须 actionable unsupported 或 skip diagnostic，不得静默成功，不得写 hook 配置，不得把状态标为 supported/installable/launchable。

### 2. Agent 能力模型差距（→ AG-16，契约 E1）

entire `cmd/entire/cli/agent/agent.go` 定义核心 `Agent`（identity 6 + transcript storage 3 + legacy 6）+ ~18 个 optional capability interface，每个都有 `As<Cap>(ag) (T, bool)` gate helper；`DeclaredCaps`（`capabilities.go`）是 **8 个 bool** 的 wire 门控。Libra 当前 `observed_agents/adapter.rs` 只有 `ObservedAgent`(5 方法) + `ObservedAgentHooks`/`TranscriptTruncator`/`TranscriptChunker`(无 impl)。

| entire 能力接口 | 当前 libra 状态 | 建议 |
|---|---|---|
| `HookSupport`（install/uninstall/are-installed/parse） | Claude Code/Codex/OpenCode 三个第一批 provider 已有 `HookProvider`；Gemini 仅 legacy uninstall/data compatibility，不再 supported/installable | 维持 first-batch matrix；新增 provider 时必须同步 registry、docs、tests/INDEX 与 compat pin |
| `ProtectedFilesProvider` | 未单独实现为 optional trait；当前仍使用 adapter `protected_dirs` | agent 可声明受保护文件，避免误改/误捕获 |
| `TranscriptAnalyzer` / `PromptExtractor` / `TranscriptPreparer` | `TranscriptAnalyzer`、`PromptExtractor` 已在 AG-21 为首批 transcript fixtures 落地；M2 已为 Claude 接入有界 flush-wait preparer，且只在 provider-root 预授权后运行 | 按 agent 解析/准备/分析 transcript（`PromptExtractor` gate 复用 `transcript_analyzer`；其它 provider preparer 仍为 optional） |
| `TokenCalculator` / `ModelExtractor` | `TokenCalculator` / `ModelExtractor` 已在 AG-21 为 Claude/Codex/OpenCode fixtures 落地 | 从 transcript 提取 token 用量（E6 key）和模型信息 |
| `TextGenerator` | 无 | 第一批仅为 Claude Code/Codex/OpenCode 设计 `--print` 式独立文本生成能力；其它 agent 不进入首批支持 |
| `TranscriptCompactor` | 无 | transcript 压缩/condensation（→ Entire Transcript Format） |
| `HookResponseWriter` | 无 | agent 向 hook 调用方写回 systemMessage |
| `RestoredSessionPathResolver` | 无 | 恢复会话时解析路径 |
| `Launcher` / `SkillDiscoverer` / `SessionBaseDirProvider` | read-only review/investigate launcher 已落地；skill event extraction 已落地；独立 `SkillDiscoverer` / `SessionBaseDirProvider` trait 未公开 | agent 启动器、skill 发现、会话基础目录 |
| `SubagentAwareExtractor` | 仅内部 `sub_agent` 有相关逻辑 | 外部 agent 也支持子 agent 感知的文件/token 提取 |
| `CapabilityDeclarer` + `DeclaredCaps`（8 bool 门控） | 无 | external 二进制按 declared caps 解锁能力，未声明 fail closed（E1） |

`DeclaredCaps` 8 个冻结 wire key：`hooks`、`transcript_analyzer`、`transcript_preparer`、`token_calculator`、`compact_transcript`、`text_generator`、`hook_response_writer`、`subagent_aware_extractor`。`SessionBaseDirProvider`/`ModelExtractor`/`SkillEventExtractor` 故意不进 declared caps（built-in 直接判定）——这条规则必须随之移植。

### 3. Hook 与生命周期差距（→ AG-19，契约 E3）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| `DispatchLifecycleEvent(ctx, ag, event)`：规范化 `agent.Event` → 框架动作 | `hooks/lifecycle.rs` 已有 `apply_lifecycle_event` + `LifecycleEventKind`(11 变体) | **Libra 已有 dispatcher 原语**；当前代码内置 provider parser（`providers/{claude,gemini}`）已只产 `LifecycleEvent`、不直接写 checkpoint（写入集中在 `runtime.rs`）。执行本文档时第一批目标是保留 Claude 路径并补 Codex/OpenCode provider；Gemini 只能作为历史实现事实，不进入 supported roster。AG-19 真实 delta 是 owner filtering + `SubagentStart/End`，并**约束未来 external-binary parser 维持同一边界** |
| 标准化 `EventType`：SessionStart/TurnStart/TurnEnd/Compaction/SessionEnd/**SubagentStart/SubagentEnd**/ModelUpdate/ToolUse（9 个） | `LifecycleEventKind` 已有 14 个变体并包含 `SubagentStart`/`SubagentEnd`；Codex provider parser/settings 已映射原生 subagent hooks；**A0-02 已接通** `CheckpointScope::Subagent`：每个 subagent 边界物化独立 checkpoint（`parent_checkpoint_id` 链回最近 committed） | 已补 subagent 两事件与独立 `scope='subagent'` checkpoint；后续仅剩 temporary-scope 等扩展 |
| Agent ownership filtering：按记录的 `AgentType` first-writer-wins，忽略非属主转发事件 | 靠 `make_dedup_key`，无 agent-kind 归属 claim | 多 provider 转发时可能重复 checkpoint；第一批仅需覆盖 Claude Code/Codex/OpenCode 的 owner claim（`SessionStart`/`TurnStart` 豁免），非首批 agent 不得触发 supported 写入路径 |
| Codex trust-gap detection：检测用户未本地批准的新 hook | 无 | 安全/透明性不足；补 `codex.HookTrustGaps` 等价（结构性 key-presence 比对，仅 Codex SessionStart banner 提示） |

**AG-19 是扩展现有 `LifecycleEvent` 体系，不是新造平行 `ObservedAgentEvent`。**

### 4. Transcript 与 Checkpoint 差距（→ AG-20/AG-21，契约 E4-entire/E4-libra/E5）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| `ChunkTranscript`/`ReassembleTranscript` + `ChunkJSONL`/`ReassembleJSONL`，阈值 `MaxChunkSize = 50 MiB` | AG-20 writer 已按 manifest-relative transcript chunks 落地；`TranscriptChunker` trait 仍无 provider-specific impl | 第一批 writer/export 路径已覆盖大 transcript 分片；provider-specific chunk/reassemble trait 仍为后续 parity 扩展 |
| Rewind preview / cleanup / condensation / shadow branches / manual-commit strategy | `checkpoint rewind --dry-run/--apply` 是 **worktree restore**（`checkpoint.rs:142`，委派 `restore --source <parent_commit>`，与 prune 无关）；`libra agent clean [--all]` → `prune_checkpoint_commits`（`history.rs:1066`）**已提供 cleanup/prune**（按 catalog 重建 `refs/libra/traces`） | 缺 rewind preview、condensation、shadow branch 等高级策略；**cleanup/prune 已实现**，不要误标为缺而重复造轮子（rewind ≠ prune） |
| checkpoint 元数据含 entire-style root/session export（E4-entire import）与 E4-libra writer tree | `checkpoint show` 只展示固定安全结构摘要，隐藏 metadata 和内部 object OID | 须支持 E4-entire import reader + E4-libra export/manifest + lazy 大 transcript 读取，默认 show 不把其内部字段形成公开契约 |

### 5. 外部插件 / RPC 差距（→ AG-18，契约 E2）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| External plugin 协议：`entire-agent-<name>` 二进制，subcommand + JSON-over-stdio，`ProtocolVersion = 1`，`info` 声明 capability，30s timeout，stdout/stderr 各 10 MiB cap，`ENTIRE_*` env，`external_agents` settings gate | `libra agent rpc list/invoke` 发现 `libra-agent-*`，JSON-RPC v1，`RPC_BINARY_PREFIX="libra-agent-"`、`RPC_DEFAULT_TIMEOUT=30s`、`RPC_MAX_FRAME_BYTES=16 MiB`、`negotiate_capabilities()`，**exec-bit 校验已实现**（`rpc.rs:586`） | 缺 `info`/protocol version、hooks/prepare/analyze/token/text/subagent method、settings gate、provenance、内置 slug 仿冒防护、`env_clear`+allowlist、stderr 捕获、docs parity。**勿重做** exec-bit（已有） |
| `CapabilityDeclarer` + `DeclaredCaps` 门控可选接口 | 无 | external 二进制无法声明能力（同 §2） |

落地：保留 Libra **JSON-RPC 传输**（不切 subcommand+stdio），只对齐能力面、cap 集、版本协商；env 用 `LIBRA_*`，**不复用 `ENTIRE_*`**。

### 6. 多 Agent / Review / Investigate 差距（→ AG-22/AG-23，契约 E8-entire/E8-libra）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| `entire review [--agent]`：`AgentReviewer`/`Process`/`Sink`/`RunMulti` 多 agent 并发 + fan-in + 串行 sink | 无命令层 review；内部 workflow 规划在 AG-13~AG-15 | 无法按指定 agent 运行 review；findings 是自由文本 manifest（entire **无结构化 Finding**，`--fix` 才用启发式 `reviewFinding{ID,Title,Body}`） |
| `entire investigate`：strict round-robin、`RunState`/`PendingTurn`/`TurnStance`、quorum/stall/pause/cancel、`fix`/`show`/`clean` | 无 investigate 命令 | 缺多 agent 轮询调查；`plan_changed` 用 whole-file 指纹（非 per-finding dedup）；untrusted seed 默认拒绝（需 `--allow-untrusted-seed`） |
| `LaunchFixAgent` / `Spawner`：非交互启动 agent 会话；fix 前剥离所有 `ENTIRE_REVIEW_*`/`ENTIRE_INVESTIGATE_*` env | 无 | `--fix`/investigate fix 必须回到内部 AgentRuntime serialized queue + approval/sandbox/tool gate，observed agent 只当数据源/launcher |
| `entire attach --agent` / `entire review attach` | 无 `--agent` 过滤 | attach/resume 不能按 agent 筛选（`--agent` = 创建该 session 的 agent，用于 transcript 解析） |

### 7. Skill Discovery 差距（→ AG-21，契约 E7）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| `SkillDiscoverer` + `skilldiscovery` 注册表：按 agent 提供 curated review skills（`claude-code`→`/review`,`/security-review`,`/simplify`；`codex`→`/review`）+ install hints | `skills/` 有通用 skill 系统（loader/parser/dispatcher/scanner），**无 agent-specific discovery** | 外部 agent 无法被发现/推荐专属 skill；`SkillEvent`（E7）extraction 已落地（进入 checkpoint 提取 metadata），但**未纳入 searchable session/checkpoint/search 投影** |

### 8. Agent 覆盖差距（→ AG-16，契约 E9）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| 内置 1 stable（Claude Code）+ 7 preview（Codex、Copilot CLI、Cursor、Factory AI Droid、Gemini CLI、OpenCode、Pi）+ 1 test-only canary（Vogon，`IsTestOnly`）+ external 动态 | AG-16 基线时源码 `AgentKind` 7 类，hook-installable 仅 `claude-code`/`gemini`；Codex/OpenCode 为 stable-promoted 无 hook provider；无 Pi / Vogon（历史基线：PI-01 起 `pi` 为 `supported=false` 的已登记 identity，仍无 Vogon） | 执行目标不是补齐全部 promoted agents，而是**只支持第一批 `claude-code`/`codex`/`opencode`**。须补 Codex/OpenCode HookProvider，并把 `gemini`/`cursor`/`copilot`/`factory-ai`/`pi`/`vogon`/未知 external 名从 supported/installable/launchable 输出移除或标为 unsupported/quarantine。 |

### 9. 测试与架构差距（→ AG-24）

| entire CLI | libra 当前 | 差距说明 |
|---|---|---|
| `architecture_test.go`：agents 禁止 import `strategy`/`checkpoint`/`session`/`commands`/top-level `cli`；每个 agent 包必须 `init()` 调 `agent.Register` | `tests/compat/agent_docs_contract.rs`、`tests/compat/agent_run_non_exhaustive_guard.rs`（须在 `Cargo.toml` 注册 `[[test]]`） | 缺 import 约束与 self-register 强制测试 |
| `agent_test.go`/`registry_test.go`/`capabilities_test.go`/`chunking_test.go` + 大量 integration/E2E | 命令层与内部单元测试覆盖基础路径 | 需补 chunking、capability gating、external protocol、multi-agent review/investigate 测试（目标命名见本文「验收命令」） |

### 10. 来自 cli-checkpoints 的数据模型差距（→ AG-20，契约 E4）

归档实测（2026-06-16）：**4,377 个 checkpoint（根 `metadata.json` 计数）、5,949 个 session 目录**；session/checkpoint 分布 3,439×1、685×2、…、**最大 61 session**（`7b/7c2be8a262/`）；最大 `full.jsonl` ≈ **46.5 MiB**；**全归档仅 1 个 `.zst`**（`e6/5d9bec561a/0/full.jsonl.zst`，取代 `full.jsonl`）；`context.md` 仅 1,504 个（≈75% session 缺失）；`prompt.txt` 缺失 ~828；旧 v0.5.1 记录**无 `model` 字段**、`session_id` 是裸 UUID。

每个 session 目录含：`metadata.json`（per-session `CommittedMetadata`）、`full.jsonl`（或 `.zst`）、`prompt.txt`、`content_hash.txt`（`sha256:<64-hex>`，**无换行**）、可选 `context.md`。根目录 `metadata.json` = `CheckpointSummary`（聚合 + `sessions[]` 路径映射）。

libra 当前 `agent_checkpoint` 表关注 `parent_commit`、`tree_oid`、`metadata_blob_oid`、`traces_commit`，对上述用户可读上下文文件缺直接导出。建议：

1. 如需展示/导出 `context.md`、`prompt.txt` 摘要，应另行设计显式授权的 export/read 路径；不得扩张默认 `libra agent checkpoint show` 的安全摘要契约（仍不得读 MB 级 transcript）。
2. `libra agent session show` 在 `--extract-transcript` 之外增加 `--extract-context` / `--extract-prompt`。
3. metadata blob 中规范存储 transcript/context/prompt 的 OID 指针（无 Sea-ORM entity，走 raw SQL / blob）；**import reader** 须兼容 E4-entire fixture，**writer** 输出 E4-libra tree（见「外部 Agent 持久化详细设计」），不得把 entire per-session 目录当作 writer 默认。

## Gate 8 实施阶段

### Phase 14：外部 Agent capability、CLI 与 RPC contract

目标：先把 entireio/cli 的 Agent 能力模型稳定成 Libra 的公共 contract，再改 CLI/外部 binary。该阶段只定义和验证“能否调用某能力”，不改变 checkpoint writer 语义。

- 在 `src/internal/ai/observed_agents/adapter.rs` 增加 `DeclaredAgentCaps` / `ObservedAgentCapability`，覆盖 hooks、transcript analyze/prepare、token/text/compaction、hook response、subagent-aware 等 E1 能力。
- 为 optional trait 增加 capability-gated helper：built-in adapter 可通过 trait impl + declared caps 进入；external binary 必须先声明 capability，未声明直接拒绝调用。
- `agent_for` / registry 输出 capability matrix，但 `supported=true` 只能给第一批 `claude-code`、`codex`、`opencode`；当前源码其它 known `AgentKind` 只能显示为 unsupported/quarantined/migration-background，不得标为 `hook_installable`、`installed`、`launchable_review` 或 `launchable_investigate`。
- `libra agent list` 是 `status` 的 focused listing；`libra agent add <name>` 等价 `enable --agent <name>`；`remove <name>` 等价 `disable --agent <name>`；旧入口保持 canonical。
- 升级 `libra-agent-<name>` RPC：在现有 JSON-RPC v1 上增加 `info`、protocol version、capability schema、**E2 settings gate + trust/quarantine/provenance**（「落地执行补充规格 §2」）、`env_clear`+allowlist、repo-root/env 注入、timeout/IO cap、内置 slug 仿冒防护；PATH conflict 去重亦在此。**exec-bit 校验已实现（`rpc.rs:586`），勿重做。**
- 所有 fail-closed RPC 失败须映射 **E10** 语义键及其真实 `LBR-*` 编号，错误消息含 binary path/slug/method 与可操作下一步。不得使用已被 `AgentBudgetExceeded` 占用的 `LBR-AGENT-001`。
- 所有新增 public JSON 必须带 `schema_version` 或 `protocol_version`；`capabilities` v1 兼容窗口至少保留一版，`info` v2 与旧 `capabilities.methods[]` 的关系要有 snapshot test 固定（须同时固定两种 wire 形状）。
- **RPC 版本兼容矩阵（AG-18，消除同名异构 `capabilities` 歧义）**：
  1. v1 method 仍叫 `capabilities` → `{methods:[string]}`；v2 binary **必须继续应答**该 method（至少一个 release window）以兼容旧 client。
  2. v2 新增 `info` method，其 `capabilities` 字段是 E1 的 8-bool object；文档/代码须显式标注「此 `info.capabilities` ≠ v1 `capabilities` method」。
  3. client 协商顺序：先试 `info`；缺失或 `protocol_version` 不符则回退 v1 `capabilities`；两者皆失败则 discovery **fail-open = skip-and-log**。
  4. `info` 缺 `protocol_version` 视为 v1；version mismatch **fail-closed**。
- AG-18 不能把当前 `rpc.rs` 的 stderr 继承行为（`rpc.rs:166` `Stdio::inherit()`）当作安全实现；v2 必须改为捕获 stderr、截断、redaction，并在错误里包含 binary path、slug、method、**E10** 稳定错误码和可操作下一步。

验收：

- `libra agent list --json` 每个首批 agent 都有 capability/stability/support_wave 字段，schema 测试固定字段名；非首批 agent（`gemini`/`cursor`/`copilot`/`factory-ai`）不在该 listing 中出现（仅保留在静态 registry 以保证历史会话可读、doctor 仍可诊断残留 hook），因此列表天然满足「不得标为 `supported=true` 或可 install/launch」。
- `libra agent add gemini` / `add cursor` / `add copilot` / `add factory-ai` 返回 actionable unsupported，不静默成功；`libra agent add claude-code` 走 Claude hook install，`add codex` / `add opencode` 在各自 HookProvider 落地后走对应安装流程。
- fake `libra-agent-test` fixture 覆盖 protocol mismatch、capability 未声明、method error、stdout 超限、timeout、PATH conflict。
- fixture 覆盖 stderr 泄露风险：外部二进制输出疑似 token/email/path 到 stderr 时，默认用户输出和 JSON 错误必须只出现 redacted/truncated 摘要。
- `rg -n "claudecode|claude_code provider|src/internal/ai/claudecode" src docs` 不出现被复活的 provider 设计；允许 `claude-code` external-agent slug 和历史迁移说明。

### Phase 15：lifecycle dispatcher 与 checkpoint/export

目标：把 external-agent hook/parser 输出归一成 provider-independent lifecycle event，由统一 dispatcher 做校验、redaction、owner filtering 与 checkpoint/export，而不是让 provider hook 直接写 checkpoint。

- 扩展现有 `LifecycleEvent` / `LifecycleEventKind`（**E3-enum**），补 `SubagentStart`、`SubagentEnd`、tool/subagent/model/skill/token 等字段；已有变体保持兼容。
- 建立 central validation：session id/provider session id 非空；tool/subagent event 必须有对应 id；`cwd` 可信；path 不得 traversal；unknown agent kind quarantine（**E3-JSONL** / `ERR_AGENT_HOOK_ENVELOPE_INVALID` 对应的真实编号）。
- 建立 owner filtering：根据 transcript path/session owner/provider session id 判定事件归属，避免多 adapter 重复 checkpoint。
- Hook providers 和 external binary parser 只返回 `LifecycleEvent` 或 provider-neutral builder；checkpoint writer 只消费 validated/redacted event，写入 **E3-JSONL** `events/lifecycle.jsonl` 与 session log（见「外部 Agent 持久化详细设计」）。
- **Writer 输出 E4-libra tree**（`metadata.json`、`manifest.json`、`events/lifecycle.jsonl`、`transcript/<agent_kind>.jsonl`、`redaction_report.json`、`content_hash.txt`），保留 `refs/libra/traces`、raw SQL `agent_*` 表和 Libra 对象存储。**E4-entire** 仅用于 import fixture 与 legacy reader，不得作为 writer 默认布局。
- `checkpoint list` 默认只读 catalog metadata；`checkpoint show` 默认只读 catalog 的固定安全摘要（不读 metadata、manifest、redaction report、content hash 或 object OID）。显式 `--transcript` / `--detail` 或 export 路径才可读取大 transcript 或 lifecycle JSONL，且必须 redaction + size cap。
- 大 transcript 分片按 **E5 manifest-relative** 路径声明；写入协议必须记录 crash recovery matrix，按**真实写序**（注意 `agent_checkpoint` INSERT 在 ref CAS 之后、`append_checkpoint_commit` 之外）：(a) blob/tree 写入 → (b) `object_index` enqueue → (c) ref CAS 提升 → (d) `agent_checkpoint` INSERT/UPSERT（`runtime.rs:900`）→ (e) 用户输出，逐阶段失败后的可观测状态、`doctor` 修复动作和幂等重试规则；重点标注 (c)→(d) 崩溃残留「ref 有 commit、catalog 无行」（`ERR_AGENT_CHECKPOINT_STORE_INCONSISTENT` 对应的真实编号）。`doctor` repair 为净新建（baseline 只读、仅一类 FK-orphan）。
- 关闭 prune 两类并发窗口（A loose-object：ref CAS 前 loose object 不可达被误删；B catalog-vs-ref：ref 已提升但 DB 行未 INSERT，catalog-driven `rebuild_checkpoint_history` 会丢弃已可达 checkpoint）：实现的临时保护 ref / writer lease / in-progress marker **必须覆盖到 DB INSERT 完成为止**；或 prune 重建前对比 ref 可达 commit 集与 catalog，ref 多于 catalog 时 fail-closed。

验收：

- **Writer fixture** 断言 E4-libra tree（`manifest.json`、`events/lifecycle.jsonl`、`redaction_report.json`）；**Reader fixture** 另覆盖 E4-entire import（multi-session、缺失 optional、裸 hash、Codex JSONL envelope、OpenCode whole-JSON、`full.jsonl.zst`）。
- `checkpoint show` 对 49 MiB 级 transcript 默认不一次性读取；instrumented reader 证明默认路径只访问 catalog 的安全摘要，绝不读取 metadata/manifest/transcript 对象。
- redaction 测试覆盖 `events/lifecycle.jsonl`、`transcript/<agent_kind>.jsonl`、`redaction_report.json`；raw bytes 不能进入默认 stdout/JSON。
- invalid session id、path traversal、unknown agent kind、duplicated owner event fail closed 或 quarantine，且不 panic。
- checkpoint writer crash/retry 测试覆盖 DB 行缺失、ref 缺失、object_index 缺失、CAS conflict，且 **concurrent prune 拆成窗口 A（loose-object）与窗口 B（ref 已提升 / DB 未 INSERT）两个用例**；`agent_checkpoint` INSERT 当前非幂等（无 `ON CONFLICT`），重试前须探测 `traces_commit` 是否已存在或改 UPSERT，须有回归测试；`doctor` 输出必须能定位三类缺口并给出修复或人工处理建议。

### Phase 16：transcript intelligence、review 与 investigate workflow

目标：补齐 entireio/cli 在 transcript 提取、review、多 Agent investigate 上的用户可见能力，同时保持 mutating 操作只由内部 AgentRuntime 执行。

- 在 observed agent adapter 层补 `TranscriptAnalyzer`、`PromptExtractor`、`TranscriptPreparer`、`TokenCalculator`、`ModelExtractor`、`TextGenerator`、`TranscriptCompactor`、`HookResponseWriter`、`SubagentAwareExtractor`、`SkillEventExtractor`。
- extractor 默认 fail-open：checkpoint 仍可保存，但 metadata 标 `unknown` 或 `partial` 并记录 warning。`rewind --apply`、hook install/uninstall、external binary launch/fix 等 mutating path 必须 fail closed。
- 实现 `AgentReviewWorkflow`（**E8-entire** 语义 + **E8-libra** run wire）：多 reviewer 并发，事件 fan-in 到单一 dispatcher；sink serial dispatch 且不得阻塞；findings 写入 `.libra/sessions/agent-runs/<run_id>/`（`state.json`、`findings.md`、`manifest.json`、redacted reviewer logs）。DF-03 交付固定、无外部 seed 的 admission，DF-09 已把同一请求接入既有 AgentRuntime 的受控执行路径；approval/sandbox/tool gate、repair 结局与新 patch 投影均由四类 outcome 测试钉住。无授权 runtime 时仍返回 `ERR_AGENT_FIX_BRIDGE_UNAVAILABLE` 对应的真实编号。
- 实现 `AgentInvestigateWorkflow`：**E8-entire** strict round-robin + **E8-libra** `state.json`/`manifest.json` 持久化 run id/topic/agents/quorum/max_turns/next_agent_idx/pending_turn/stances/findings_doc/starting_sha；支持 continue/show/clean。DF-04 已让 `investigate fix` 校验 run 后复用 AG-22 的同一受控 bridge，并只提交不含 run 内容的固定请求；untrusted seed 进入 mutation 时返回 `ERR_AGENT_UNTRUSTED_SEED_FOR_MUTATION` 对应的真实编号。
- issue link / seed prompt 属于 untrusted seed：默认只读，必须显式 flag 或 UI approval 才可进入高权限 workflow。
- reviewer/investigator 一律经隔离 workspace（`materialize_isolated_workspace` 抽取为 public seam，必选路径；ignore 规则排除 secrets）+ 最小权限只读形态 spawn（codex `--sandbox read-only`、claude `--permission-mode plan`、opencode 非危险模式；CLI 版本变化时按 plan.md §0.3.2 约定复核），测试断言实际 spawn 参数与工作目录指向隔离 workspace；in-place 运行只允许显式危险 flag 且默认拒绝。
- reviewer findings/stances 与被引用的 transcript/checkpoint 摘要在注入后续 agent prompt 或汇总前，与 seed 同等对待：标注 provenance=untrusted、走与 seed 相同的 redaction 管线、prompt 中以 spotlighting 明确定界；`review show` / `investigate show` 渲染前剥离 ANSI/终端控制序列（外部 stdout 自由文本可注入转义序列伪造终端输出）。
- review/investigate launchability 与 observed-agent capability 分开；registered/readable 不等于 launchable reviewer。
- 所有 review/investigate run 都必须有 terminal state（success/error/cancel/timeout/partial），取消和超时必须释放外部进程、reader thread、locks、workspace lease 和 pending turn；review 的取消入口为 `review cancel <run_id>`，前台阻塞 run 的 SIGINT/SIGTERM 等价于 cancel（共用同一 cleanup）。
- `session list`、`checkpoint list`、`review list`、`investigate list` 默认分页（`--limit 50`/cap 500/keyset cursor）；任何读取 transcript body 的路径必须是显式 detail/flag，并以 streaming/chunk reader 实现。
- 本地三 agent 采集 smoke（plan.md A6.5/§0.3）是第一期硬门禁：Phase 16 read-only workflow 开工前，`codex`/`claude`/`opencode` 三条真实采集链路必须已按 plan.md §0.3 通过 `agent_local_capture_smoke_test` 验收。

验收：

- Claude/Codex/OpenCode launchable fake fixture 覆盖 review fan-in；Gemini/Cursor/Copilot/FactoryAI fixture 必须证明非首批 agent 走 unsupported/manual attach fallback，不能进入 launchable path。
- review sinks 压力测试：单个 reviewer 高频输出不会阻塞其它 reviewer；cancel 后 task 收敛并写 terminal state。
- investigate 测试覆盖 max-turns、quorum reached、no-new-findings stalled、agent failure pause、continue resume，以及共享 bridge 的 fixed-admission、repair/no-patch 和 no-runtime fallback。
- read-only review/investigate 不依赖完整内部 AgentRuntime / Web-only 迁移；`review --fix` 与 `investigate fix` 的 mutating tool 调用均经过同一 AgentRuntime serialized queue、approval/sandbox/tool gate。任何新增 mutating 入口未就绪时，测试必须断言 actionable unsupported，而不是跳过或假成功。
- 压力测试覆盖大量 findings、慢 reviewer、外部进程 stderr flood、cancel during pending turn，并断言无 unbounded memory growth 或卡死。
- 安全断言：reviewer/investigator spawn 参数为最小权限只读形态且工作目录为隔离 workspace（非仓库根）；findings/stances 注入下一轮 prompt 前带 provenance=untrusted 标注并经 redaction；`show` 输出对含 ANSI 转义序列的 findings 渲染安全。

### Phase 17：docs、compat、release closeout

目标：把 Gate 8 public behavior、JSON schema、fixtures 和用户文档收敛，避免 `docs/development/internal/code-agent-runtime.md`、本文、`docs/commands/agent.md` 继续漂移。

- 本文包含 capability matrix、list/add/remove alias、RPC protocol（E2）、**E3-enum/E3-JSONL** lifecycle、**E4-libra/E4-entire** checkpoint/export、**E5** chunking、**E8-libra/E8-entire** review/investigate、**E10** 错误码与用户流。
- 更新 `docs/commands/agent.md` / zh-CN 文档（若存在）与 `COMPATIBILITY.md`，把 `libra agent` 标记为 Libra-only extension，并列出 JSON output compatibility guarantees（含「接口兼容性承诺矩阵」新增行）。
- 更新 `tests/INDEX.md`：新增/重命名的 `agent_*`、`observed_agents_*`、`agent_review_*`、`agent_investigate_*` 测试 target 必须有 wave、purpose、source mapping。
- 旧 d0a714 分析关闭表必须保留：每个旧 phase 映射到 AG-16~AG-24a 或说明因当前架构变化废弃（例如 `claudecode` provider）。
- release notes / migration notes 明确 `enable/disable` 仍可用，`list/add/remove` 是 alias；external binary protocol version bump 的兼容窗口和错误提示要写清；**E4-libra writer 与 E4-entire import** 的差异须在 release notes 说明。
- 补合规实现与 closeout：transcript/prompt/context/stderr/review findings 的 retention、GC、本地删除一致性、raw export 显式授权、append-only `agent_audit_log`、**redaction_report** 可审计字段必须先由 AG-24a 进入实现和测试，再由 AG-24 同步用户文档或运维文档；D1/R2 mirror 已生效（`cloud sync`/`restore`），session erasure tombstone 传播和 `cloud restore` 双向 tombstone 优先已是当前发布契约；仅 R2 payload 物理删除仍 deferred。
- 交付前复核上文「独立分析结论（11 维度）」唯一表与 **「评级门禁闭环核对」** 证据清单；所有「必须落到实施的门禁 / 证据」要么有测试和文档证据，要么在 release notes 中明确延后原因和重启条件；AG-24a 须提供合规实现证据，AG-24 须逐行核对「落地执行补充规格」§1~§10。

## 任务卡（AG-16~AG-24a）

| 卡 | 依赖 | Scope | Evidence | Must-not |
|---|---|---|---|---|
| AG-16 Observed Agent capability contract | 无；Gate 8 第一张卡 | `observed_agents/adapter.rs`、registry、doctor/status JSON schema | `DeclaredAgentCaps`、capability-gated helper、第一批 supported roster（`claude-code`/`codex`/`opencode`）、unknown/quarantine policy | 不声称非首批 agent 可安装 hooks 或可 launch；不改存储 schema前先改 writer |
| AG-17 CLI alias parity | AG-16 | `src/command/agent/*`、`docs/commands/agent.md`、compat tests | `list/add/remove` 兼容别名；stable/preview/read-only/launchable 字段；enable/disable 旧入口不破坏；gemini 降级为 **uninstall-only 通道**（`remove/disable` 可卸载已安装的 Libra-managed hooks、幂等、卸载后 `add/enable` 返回 actionable unsupported、存量捕获数据只读保留） | 不删除 `status/enable/disable`；不把 add/remove 解释成内部 AgentRuntime 管理；卸载不得删除用户自有 hook entry 或已捕获数据 |
| AG-18 External `libra-agent-<name>` protocol v2 | AG-16 | `observed_agents/rpc.rs`、`command/agent/rpc.rs`、external protocol docs | versioned `libra-agent-<name>` protocol、fake binary fixtures、timeout/IO/conflict/settings gate、`env_clear`+allowlist（secret 不泄露）、provenance、内置 slug 仿冒防护、stderr capture/redaction、RPC 版本兼容矩阵 snapshot、terminal-state 枚举 + idempotent-retry 测试 | 不用 MCP；不调用未声明能力；不继承或泄露 stderr/secrets；不重做已实现的 exec-bit |
| AG-19 Normalized observed-agent lifecycle dispatcher | AG-16；AG-18 可并行 | hooks runtime、lifecycle dispatcher、SessionStore/SQLite 写入边界 | `LifecycleEvent` 扩展、central validation、owner filtering、redaction-before-persist、tool/subagent/model/skill event tests | 不让 provider hook 直接写 checkpoint；不让 invalid session/tool id fail-open |
| AG-20 E4-libra checkpoint export and lazy transcript IO | AG-16、AG-19 writer contract | `history.rs`、`command/agent/checkpoint.rs`、objects/DB/Web detail | E4-libra root/manifest/events/transcript/redaction_report payload、E4-entire import reader、content_hash、E5 manifest-relative chunking/zstd、metadata-first list + safe-summary show（`--limit 50`/cap 500/keyset cursor）、大 transcript fixture、按真实写序的 crash recovery matrix、doctor 三类检测+repair（净新建）、prune 窗口 A/B 并发测试、`agent_checkpoint` INSERT 幂等、E4-libra-v1 存量布局 legacy reader/doctor 分类（见 E4-libra-v1 节）、prune/rewrite 后 `agent push` 非快进语义（force-with-lease 等价或 `ERR_AGENT_TRACES_PUSH_DIVERGED` + 重推出口，plan.md A5 二选一） | 默认路径不读完整 transcript；`checkpoint show` 还不得读 metadata/manifest 或输出内部 object OID；不把大 payload 存 SQLite；不留下 ref/DB/object_index 不一致却返回成功；不把 `commit_hash`（返回字段）与 `traces_commit`（DB 列）混用；writer 不得输出 entire per-session 目录为默认 |
| AG-21 Transcript intelligence and skill-event extraction | AG-16、AG-18、AG-20 | transcript analyzer/preparer/token/model/subagent/skill traits | optional extractor traits、fallback semantics、Claude/Codex/OpenCode fixture、missing optional file tests | 不让 extractor error 阻断 checkpoint；mutating path 不允许 silent fallback |
| A6.5 本地三 Agent 采集 smoke（plan.md §0.3/§3，第一期硬门禁） | AG-17、AG-19、AG-20、AG-21 | `tests/agent_local_capture_smoke_test.rs`、`tests/harness/agent_local_capture.rs`、`Cargo.toml`、`tests/INDEX.md` | `agent_local_capture_smoke_test`（`LIBRA_RUN_LOCAL_AGENTS=1` env-gate + `#[ignore]`，串行）：本机真实 `codex`/`claude`/`opencode` 各自完成 hook install → 最小非破坏会话 → lifecycle/session/checkpoint/`refs/libra/traces` 采集 → safe-summary/redaction 断言 → 卸载 smoke；evidence 仅 redacted summary | 不得以 fake fixture 或单 agent 通过替代；不得在 CI 默认启用；任一 agent 缺 binary/登录态/HookProvider 时只能标 blocked，不得声称第一期完成 |
| AG-22 Agent review workflow parity | read-only: AG-16、AG-18（external RPC spawn）、AG-21；reviewer 是外部 agent 进程，fan-out 机制是 external RPC 并发 spawn + workspace 隔离，**不是**内部 `SubAgentDispatcher::dispatch_batch`（后者服务内部 sub-agent）；`materialize_isolated_workspace`（`sub_agent_dispatcher.rs:738`）可作为 reviewer worktree 隔离 helper 复用候选，须在 AG-22 中显式抽取为 public seam；fix 路径另需 AgentRuntime serialized fix 入口**经源码确认存在** | review workflow、findings manifest、可选 AgentRuntime fix bridge | read-only: multi-agent review fan-in、bounded sinks、findings schema、terminal states({success,error,cancelled,timeout,partial})、manual attach/provenance、`review list` 分页 + `review cancel` 清理、最小权限只读 spawn 断言 + 隔离 workspace（public seam）、findings 注入前 provenance=untrusted + redaction + spotlighting、`show` 渲染前 ANSI 剥离；fix-ready: `review --fix` 等价路径进入 AgentRuntime；fix-not-ready: `--fix` 稳定 unsupported 错误 | 不把 reviewer stdout 当 canonical result；不绕过 approval/sandbox 执行 fix；不让 cancel/timeout 泄漏进程或锁；不以 in-place 工作目录运行 reviewer（默认拒绝）；**fix 入口未经源码确认存在时不得声称 `review --fix` 可用**（先交付 read-only） |
| AG-23 Agent investigate workflow parity | read-only: AG-16、AG-18（external RPC spawn）、AG-21；与 AG-22 同理，investigate 的 multi-agent round-robin 启动外部 agent 进程，不依赖 AG-13 `dispatch_batch`；fix 路径同 AG-22 前置 | investigate workflow、run state、quorum/stall、可选 fix | read-only: strict round-robin、state.json、pending turn/stance、quorum/max-turns/continue/show/clean fixtures、`investigate list` 分页、并发 run-id lock、terminal-state 释放进程·reader·lock·lease·pending-turn、复用 AG-22 的隔离 workspace seam + 最小权限只读 spawn 断言、stances/findings 注入下一轮 turn 前 provenance=untrusted + redaction + spotlighting、`show` 渲染前 ANSI 剥离；fix-not-ready: fix 返回稳定 unsupported 错误 | 不并发写 findings；不默认信任 issue-link seed；不把 review 并发模型套到 investigate；不以 in-place 工作目录运行 investigator（默认拒绝）；**fix 入口未确认存在时不得声称 investigate fix 可用** |
| AG-24a / A8.5 合规实现面 | AG-20、AG-21 | `agent_audit_log`、raw 访问授权（`--allow-raw`）、retention GC、erasure | append-only audit、`--allow-raw` gate（仅未脱敏 raw；redacted detail/transcript 无需授权门）、`agent.retention.*` settings（含 `findings_days`）、本地三面删除一致性、`agent_audit_log_test` | 不把合规实现降级为 A9/AG-24 文档同步；不让 `clean --all` 或 GC 删除 audit log |
| AG-24 Gate 8 docs, tests, and compatibility closeout | AG-16~AG-23 + AG-24a | docs/tests/compat/release notes | 本文、`docs/development/internal/code-agent-runtime.md`、`docs/commands/agent.md`、COMPATIBILITY、tests/INDEX 同步；旧 d0a714 分析关闭表；retention/GC/raw export 合规说明 | 不把 `claudecode` provider 写回文档；不让 MCP/control 面边界回退；不发布无 schema/version/retention 说明的 public surface |

### 落地执行补充规格（DoD / settings / migration / release）

> 本节把上文评审建议转成执行附件。AG-16~AG-24a 任一 PR 若触达对应能力，必须把本节相关行作为 PR checklist；不能只引用任务卡标题后直接实现。

#### 1. 每张 AG 卡的完成定义（Definition of Done）

| 卡 | 最小可合并 PR 边界 | 必须同步的证据 | 可延期但必须写明的内容 |
|---|---|---|---|
| AG-16 | `AgentKind` registry、8-bool capability schema、第一批 roster pin、unsupported/quarantine 输出 | capability snapshot、architecture guard、`docs/commands/agent.md` capability 字段说明 | 非首批 agent 的未来支持计划 |
| AG-17 | `list/add/remove` alias 与 canonical 命令同语义、同退出码、同 JSON | command tests、help/examples、unsupported agent 输入测试 | `--local-dev`/`--force` 可延期，但不得只挂 alias |
| AG-18 | RPC v2 `info` + v1 兼容、settings gate、provenance、env allowlist、stderr capture/redaction | fake binary fixture、secret 不泄露测试、protocol snapshot、错误码文档 | fd-based exec 在不支持平台的 TOCTOU 降级说明 |
| AG-19 | Codex/OpenCode HookProvider、central validation、owner filtering、`RedactedBytes` 写入入口 | invalid envelope、owner claim、trust-gap、raw input redaction 测试 | Gemini/Cursor 等非首批 provider 的 migration/background 状态 |
| AG-20 | E4-libra checkpoint export layout、E4-entire import reader、lazy IO、keyset pagination、UPSERT/doctor repair、prune A/B 窗口保护 | large transcript、`.zst`、crash recovery、doctor repair、`EXPLAIN QUERY PLAN` 测试 | condensation/shadow branch 高级策略 |
| AG-21 | transcript/token/model/subagent/skill extractor 接入首批 provider | E6 token mapping、E7 skill event、missing optional file partial 测试 | provider 无上游能力时的 empty registry 解释 |
| AG-22 | read-only review workflow、findings manifest、terminal states、cancel/timeout resource release，以及 DF-03/DF-09 受控 `review --fix` | fake reviewer fan-in、sink backpressure、四类 review-fix outcome + no-runtime `LBR-AGENT-010` 回归测试 | 无 DF-04 残留；后续 findings-driven mutation 需另立安全设计 |
| AG-23 | read-only investigate workflow、round-robin state、continue/show/clean、run-id lock，以及 DF-04 受控 `investigate fix` | quorum/max-turns/stall/pause/resume、pending-turn cleanup、fixed-admission/repair/no-runtime fix 测试 | findings-driven mutation 不在当前固定请求范围内 |
| AG-24a / A8.5 | `agent_audit_log`、raw 访问授权（`--allow-raw`）、retention GC（transcript/stderr/findings 三窗口）、erasure 本地一致性 | `agent_audit_log_test`、raw gate、GC 不删 audit、erasure 三面一致测试 | R2 payload 物理删除；session erasure 的 D1 tombstone/catalog 删除已落地，restore tombstone 优先且不会复活被 erase 的 session |
| AG-24 | docs/compat/release notes/tests/INDEX/source-of-truth 全部收敛 | drift guards、release notes、retention/raw export docs、compat matrix | 未实现项必须有延后原因、重启条件和用户可见限制 |

每张卡的 PR 描述必须包含：变更边界、未触碰项、测试命令、稳定错误码变更、migration/backfill 状态、用户可见行为、回滚路径。若只交付 read-only 降级形态，PR 标题或正文必须明确 `read-only`，不得让用户误以为 mutating fix 已可用。

#### 2. Settings 与用户授权规格

| setting key | 默认值 | 类型 | 作用 | 写入/修改入口 | 安全要求 |
|---|---:|---|---|---|---|
| `agent.external_agents.enabled` | `false` | bool | 是否发现并注册外部 `libra-agent-*` binary | `libra agent rpc trust` 或未来 settings 命令；也可手工配置 | false 时 `rpc list`/`trust`/`invoke` 一律以 `ERR_AGENT_EXTERNAL_AGENTS_DISABLED` 拒绝（不执行 PATH 扫描；`untrust` 豁免——撤销信任只收紧安全面），不注册、不 invoke |
| `agent.external_agents.trusted_dirs` | `["~/.libra/agents"]` | string[] | 受信 binary 目录 allowlist | `libra agent rpc trust --dir <path>` | canonical path；父目录不得 world-writable |
| `agent.external_agents.approved_binaries` | `{}` | map slug -> path/sha256/device/inode/mtime | 已批准 binary provenance 记录 | `libra agent rpc trust <path>` / `untrust` | 首次发现 quarantine；hash 或 inode 变化后重新 quarantine |
| `agent.external_agents.env_allowlist_extra` | `[]` | string[] | 额外透传 env（默认不建议） | 仅显式配置 | 禁止通配；不得匹配 `*_API_KEY`、`*_TOKEN`、`*_SECRET`、`*_PASSWORD`、`LIBRA_STORAGE_*`、`LIBRA_D1_*` |
| `agent.retention.transcript_days` | `90` | integer | stopped-session transcript/prompt/context 保留期 | settings | active session 不受 GC |
| `agent.retention.stderr_days` | `30` | integer | stderr/debug blob 保留期 | settings | GC 后保留聚合计数 |
| `agent.retention.findings_days` | `90` | integer | review/investigate run 目录状态（`.libra/sessions/agent-runs/<run_id>/`：findings.md/manifest/state/reviewer 日志）保留期 | settings | 到期由 `clean --gc` 清理 run 目录；对象化 findings blob 与 `object_index` 行是内容寻址、可能被共享，per-run retention 不删除（交由未来仓库级 object GC 可达性回收）；不触碰 `agent_audit_log` |
| `agent.max_transcript_read_bytes` | `268435456` | integer | detail/transcript 路径单次读取上限（256 MiB） | settings | 超限必须截断 + redaction + `truncated:true` |
| `agent.max_concurrent_runs` | `2` | integer | review/investigate run 并发上限 | settings | **A0-04 已强制**（`internal::ai::run_admission`）：超限进队列（cap 10）阻塞，队满返回 `LBR-AGENT-014` fail-closed；`0` 视为非法（clamp 到 1，config 解析拒绝 0） |
| `agent.max_reviewers_per_run` | `4` | integer | 单次 review reviewer 并发 | settings | 超限排队，不静默丢弃 |

授权流：

1. `libra agent rpc list --json` 对未知 binary 输出 `quarantined:true`、`reason`、`path`、`sha256`，但不注册为 callable agent。
2. `libra agent rpc trust <path> --agent <slug>` 记录 absolute path + sha256 + device/inode/mtime；若 slug 与 built-in 冲突，返回稳定错误，不能 trust。
3. `libra agent rpc untrust <slug>` 删除 approved record；后续 discovery 回到 quarantine。
4. `libra agent add <slug>` 只安装 supported roster 的 hook；external binary trust 不等于 hook install、review launch 或 mutating permission。
5. 所有 settings 写入都必须有 `--json` 输出与审计/诊断事件；失败不得留下半写配置。

#### 3. Migration / DDL 执行草案

| 交付点 | SQLite migration | D1 / cloud mirror | down / rollback | 验收 |
|---|---|---|---|---|
| AG-16 registry guard | 无 schema 变更；若新增 `AgentKind` 才改 CHECK | 不适用 | 不适用 | enum/SQL/doc roster 三者一致测试 |
| AG-18 trusted binary provenance | 新增 `agent_external_binary_trust`（slug、path、sha256、device、inode、mtime、approved_at、approved_by、schema_version）或明确使用 config KV | 不适用 | 删除表或回滚 config keys | secret env fixture + provenance mismatch 测试 |
| AG-20 pagination | 新增 `idx_agent_session_started_paging` on `agent_session(started_at DESC, session_id)`；新增 `idx_agent_checkpoint_created_paging` on `agent_checkpoint(created_at DESC, checkpoint_id)`（tiebreaker 为 `session_id`/`checkpoint_id` 升序，非 `id DESC`；实测见 `sql/migrations/2026070802_agent_checkpoint_paging.sql`） | D1 mirror 已生效；同步 D1 同名索引 | drop index | `EXPLAIN QUERY PLAN` 命中索引 |
| AG-20 checkpoint idempotency | `agent_checkpoint` INSERT 改 UPSERT/探测；必要时新增 unique guard | D1 mirror 同步 UPSERT 语义（`cloud sync`） | 保留旧 reader；down 不得删除数据 | crash replay 不主键冲突 |
| AG-20 doctor repair | 视实现需要新增 `agent_checkpoint_repair_log` | D1 mirror 已生效；repair 同步范围按具体 repair 交付验证；session tombstone 传播已落地，仅 R2 payload 物理删除 deferred | repair log 可保留不回滚 | 三类不一致可诊断/修复 |
| DR-05/M4 import tombstone | `agent_import_identity` + `agent_import_tombstone` + anti-resurrection triggers | session tombstone 传播已落地（D1 发布、mirror 级联删除、restore tombstone 优先）；R2 payload 物理删除 deferred | identity 可在测试中 down；tombstone 仅在表为空时可 down，已有 erase 记录则事务性拒绝，必须前滚 | empty up/down/up + non-empty rollback refusal |
| AG-24a audit | 新增 `agent_audit_log` append-only 表 | D1 mirror 已生效；不可变 audit 摘要同步待建 | down 不得删除审计数据；只能停止新写入 | raw export 写 audit；clean/GC 不删 audit |

Forward DDL 默认必须 idempotent（RENAME-rebuild 例外由 runner 的 claim-first 事务保证单次执行，见 `sql/migrations/README.md`）；每个 forward migration 如有 `_down.sql`，不得删除用户 transcript/checkpoint/audit 数据。涉及 `agent_session`、`agent_checkpoint`、`agent_usage_stats` 行 shape 的变更必须 bump DB row `schema_version` 并提供 backfill SQL；external JSON `schema_version` 与 RPC `protocol_version` 不随 DB migration 自动变化。

#### 4. 稳定错误码语义目录（E10）

| 语义键 | 触发条件 | 默认退出码 | 输出要求 | 文档/测试 |
|---|---|---:|---|---|
| `ERR_AGENT_EXTERNAL_AGENTS_DISABLED` | external agents 未启用但请求 list/trust/invoke 外部 binary（`untrust` 豁免） | 128 | 提示启用 setting 或 trust 命令 | `docs/error-codes.md` + AG-18 |
| `ERR_AGENT_PROTOCOL_VERSION_MISMATCH` | protocol version mismatch | 128 | 包含 slug、binary path、expected/actual version | AG-18 protocol fixture |
| `ERR_AGENT_CAPABILITY_UNDECLARED` | undeclared capability / method | 128 | 包含 method、capability、next step | AG-18 capability fixture |
| `ERR_AGENT_PROVENANCE_REJECTED` | provenance 拒绝或 hash 变化 | 128 | 包含 redacted path、sha256 摘要、trust 指令 | AG-18 provenance fixture |
| `ERR_AGENT_BUILTIN_SLUG_IMPERSONATION` | built-in slug impersonation | 128 | 包含 slug 与 external path；说明 built-in 不可覆盖 | AG-18 PATH conflict fixture |
| `ERR_AGENT_IO_REDACTION_SECURITY_FAILURE` | env/stderr/redaction 安全失败 | 128 | 不输出 raw stderr/prompt；只给 redacted summary | AG-18/AG-19 redaction |
| `ERR_AGENT_HOOK_ENVELOPE_INVALID` | hook envelope UTF-8/JSON/schema/path 校验失败 | 128 | 不回显 raw stdin；说明 provider/verb | AG-19 hook tests |
| `ERR_AGENT_CHECKPOINT_STORE_INCONSISTENT` | checkpoint ref/DB/object/object_index 写入或恢复失败 | 128 | 包含 checkpoint_id、缺失对象类别、doctor 建议 | AG-20 crash tests |
| `ERR_AGENT_FIX_BRIDGE_UNAVAILABLE` | `review --fix` 或 `investigate fix` 没有活跃获授权 Code runtime | 128 | 明确启动 `libra code --control write` 的恢复动作 | AG-22/AG-23 fail-closed tests |
| `ERR_AGENT_UNTRUSTED_SEED_FOR_MUTATION` | untrusted seed 请求进入 mutating workflow | 128 | 提示显式 approval/flag；标 provenance | AG-22/AG-23 seed tests |
| `ERR_AGENT_RPC_TRANSPORT_FAILED` | rpc invoke timeout、broken pipe/子进程提前退出、malformed JSON-RPC frame（IO hard-cap 超限归 `ERR_AGENT_IO_REDACTION_SECURITY_FAILURE`） | 128 | 包含 slug、method、失败类别；不回显 raw frame | AG-18 transport fixture |
| `ERR_AGENT_TRACES_PUSH_DIVERGED` | prune/rewrite 后 `agent push` 遇 `refs/libra/traces` 非快进发散（仅 plan.md A5 选定方案 (b) 时启用） | 128 | 包含 remote、ref、重推出口指引 | AG-20 push tests |

实际落地时真实 `LBR-*` 编号以 `docs/error-codes.md` 为准；本表是分配前的语义清单。「默认退出码」由 `src/utils/error.rs` 的 category 派生（`Cli`→129，其余运行期类别→128），不能逐码自由指定：本表全部语义键均为运行期拒绝/未就绪/授权类（与 `LBR-UNSUPPORTED-001` 先例一致），故取 128；若实现确需 129，必须走 `Cli` category 并在 PR 中说明理由。新增、重命名或删除任何错误码必须同步 `StableErrorCode`、`docs/error-codes.md`、JSON snapshot 和 `compat_error_codes_doc_sync`，并验证没有复用已发布编号。

#### 5. Review / Investigate 用户流与持久化

Read-only review 命令面（AG-22 最小形态）：

```text
libra review --agent <slug>... [--since <rev>] [--checkpoint <id>] [--json]
libra review list [--json] [--limit N] [--cursor <keyset>]
libra review show <run_id> [--json]
libra review cancel <run_id>
libra review clean [--run <run_id>] [--all]
libra review --fix [--json]   # 仅转发明确用户决定；复用既有 runtime approval/sandbox/ACL gate
```

`review list` 是 run_id 的枚举入口，走统一分页契约（默认 `--limit 50`、cap 500、keyset cursor、`--json` 带 schema/version）；`review cancel <run_id>` 触发 `cancelled` terminal state 并释放 external process、reader task、locks、workspace lease，前台阻塞 run 的 SIGINT/SIGTERM 等价于 cancel（共用同一 cleanup）。

Read-only investigate 命令面（AG-23 最小形态）：

```text
libra investigate start --topic <text> --agent <slug>... [--max-turns N] [--quorum N]
libra investigate list [--json] [--limit N] [--cursor <keyset>]
libra investigate show <run_id> [--json]
libra investigate continue <run_id>
libra investigate cancel <run_id>
libra investigate clean [--run <run_id>] [--all]
libra investigate fix <run_id>   # 复用 review 的受控 bridge；只提交固定请求，不转发 run 内容
```

`investigate list` 与 `review list` 同一分页契约（默认 `--limit 50`、cap 500、keyset cursor、`--json` 带 schema/version）。

Run state 最小布局：

```text
.libra/sessions/agent-runs/<run_id>/
  state.json
  findings.md
  manifest.json
  reviewers/<agent_slug>.stdout.redacted.log
  reviewers/<agent_slug>.stderr.redacted.log
```

`manifest.json` 必须包含 `schema_version`、`run_id`、`kind`（`review|investigate`）、`agents`、`starting_sha`、`target_scope`、`terminal_state`、`created_at`、`updated_at`、`findings_oid`（如已写对象）、`redaction_report`、`manual_attach`。AG-22/AG-23 的 stdout findings 是证据输入，不是 canonical structured finding；DF-09 的 `review --fix` 固定请求明确不读取或转发这些 findings。未来若新增 findings 驱动的 fix bridge，必须先在内部 AgentRuntime 中重新解析，并重新经过 provenance、redaction、approval、sandbox 与 tool gate。

#### 6. 可观测性命名规范

| span / metric | 触发点 | 必带字段 | 禁止字段 |
|---|---|---|---|
| `agent.rpc.discover` | PATH/settings discovery | slug、external_binary、quarantined、reason | raw env、raw stderr |
| `agent.rpc.invoke` | 每次 RPC method 调用 | slug、method、protocol_version、timeout_ms、frame_bytes、terminal_state | prompt、token、raw response |
| `agent.hook.ingest` | hidden hook stdin 处理 | provider、verb、event_kind、frame_bytes、validated、partial | raw stdin、tool_input |
| `agent.redaction.apply` | redaction 执行 | rules_hit、size_cap_triggered、fail_closed | 原文片段 |
| `agent.checkpoint.write` | checkpoint writer | checkpoint_id、session_id、stage、cas_retries、object_count | transcript body |
| `agent.clean.prune` | prune/GC | deleted_objects、deleted_sessions、window_guard、duration_ms | raw path outside repo |
| `agent.doctor.repair` | doctor repair | inconsistency_type、repaired、manual_required | raw transcript |
| `agent.review.run` | review run | run_id、agent_count、terminal_state、duration_ms | reviewer raw stdout |
| `agent.investigate.run` | investigate run | run_id、turn、next_agent_idx、terminal_state | seed raw text |

测试里可用 tracing subscriber 或 fake sink 断言 span 字段存在且不含 secret 样本。任何新增长生命周期路径都必须先补 span 命名，避免后续按自由文本日志诊断。

#### 7. Fixture 与测试资产计划

| fixture 类别 | 位置 | 生成/存储策略 | 必测行为 |
|---|---|---|---|
| fake external binary | `tests/fixtures/agent_rpc/` | 小型 Rust/shell fixture 或 test helper 临时生成 | protocol mismatch、timeout、oversize、stderr flood、env echo |
| Claude/Codex/OpenCode hook envelope | `tests/fixtures/agent_hooks/` | 小 JSON 样本，覆盖 valid/invalid/unknown event | parser 只产 `LifecycleEvent`；invalid fail-closed |
| checkpoint export | `tests/fixtures/agent_checkpoints/` | 小样本提交仓库；大 transcript 用测试内生成 | root/session layout、legacy bare hash、missing optional |
| large transcript | 测试内生成临时文件 | 不提交 49 MiB 原文；生成 49 MiB JSONL 和单行超限样本 | 默认 lazy；detail streaming；chunk boundary |
| `.zst` transcript | 小压缩 fixture | 提交最小 `.zst` 样本 | reader 兼容 `.zst`；writer 方向按 manifest 固定 |
| review/investigate fake agents | `tests/fixtures/agent_workflows/` | fake reviewer 输出可控 stdout/stderr/延迟 | fan-in、backpressure、cancel、terminal state |

仓库内 fixture 原则：默认单文件小于 1 MiB；超过 5 MiB 的测试数据必须由测试生成或压缩并说明原因。含 token/email/path 的 fixture 必须使用假值并在测试中断言不会出现在 stdout/JSON/tracing。

#### 8. 性能与压力验收

| 场景 | 数据规模 | 验收标准 | 证据 |
|---|---:|---|---|
| `agent session list` | 10,000 sessions | 默认 `--limit 50` 不读 transcript；查询命中 `(started_at, id)` 索引 | `EXPLAIN QUERY PLAN` + instrumented reader |
| `agent checkpoint list` | 50,000 checkpoints | 默认 `--limit 50`，cap 500；cursor 稳定无重复/遗漏 | pagination property test |
| large transcript show | 49 MiB JSONL + `.zst` | 默认 `checkpoint show` 只读 catalog 安全摘要；`--transcript` streaming，不一次性保留完整 Vec | reader byte-count 断言 |
| RPC stderr flood | 10 MiB stderr | 捕获 64 KiB cap + redaction + `stderr_truncated:true` | fake binary fixture |
| review sink | 4 reviewers 高频输出 | 单 reviewer flood 不阻塞其它 reviewer；内存缓冲不超过 64 KiB per sink | stress test + timeout |
| concurrent prune/write | writer 窗口 A/B | prune 不删除 in-flight objects；ref 多于 catalog 时 fail-closed | deterministic interleaving test |

性能测试默认应保持 L1 deterministic；需要慢测时放入明确 target，并在 `tests/INDEX.md` 标注 wave 与运行条件。

#### 9. 发布、回滚与兼容窗口

| 发布项 | 默认发布状态 | 回滚方式 | release notes 必写 |
|---|---|---|---|
| AG-16 capability/status JSON | enabled | additive 字段可保留；不回滚已公开字段 | supported roster 仅 `claude-code`/`codex`/`opencode` |
| AG-17 alias | enabled | alias additive，不删除 canonical | `status/enable/disable` 仍 canonical |
| AG-18 external RPC v2 | external discovery 默认 disabled | 关闭 `agent.external_agents.enabled`；untrust binary | v1/v2 兼容窗口、trust 流程、安全默认值 |
| AG-19 Codex/OpenCode hooks | opt-in via `agent add` | `agent remove <slug>` 删除 Libra-managed entries | 不删除用户 hook；Gemini 不再 supported/installable |
| AG-20 checkpoint/export | enabled for new writes | reader 兼容旧 layout；writer 不输出 legacy | migration/backfill、doctor repair 建议 |
| AG-22/AG-23 read-only | preview 或 explicit flag | disable command surface 或 return stable unsupported | `--fix` 是否可用；未就绪时原因和重启条件 |
| cloud R2 physical deletion | deferred（session-erasure tombstone 传播已随 plan-20260714 PD-03 生效：sync 发布 + 级联删除 D1 镜像行、restore tombstone 优先且落回本机 fence） | R2 payload 在擦除后仍物理存在于 durable tier | release notes 写明 R2 payload 不物理删除；tombstone/catalog 面已闭环 |

任何 release notes 都必须区分“已实现默认行为”“preview/opt-in 行为”“明确延期行为”。尤其是 `review --fix`、investigate fix、D1/R2 deletion propagation、external binary discovery，不得使用会被理解为已默认启用的措辞。

#### 10. 跨文档同步矩阵

| 变更类型 | 必改文件 | 必改测试/守卫 |
|---|---|---|
| CLI 子命令、flag、help/examples | `docs/commands/agent.md`、本文、`COMPATIBILITY.md` | `command_test`、help examples compat |
| JSON 字段 / schema_version | 本文、`docs/commands/agent.md`、release notes | schema snapshot、`compat_agent_docs_contract` |
| `AgentKind` / roster / support wave | 本文、`docs/commands/agent.md`、SQL migration（如 CHECK 变化） | capability matrix pin、architecture guard |
| RPC protocol / external binary trust | 本文、external protocol docs、`docs/error-codes.md` | `agent_rpc_external_test`、error code sync |
| checkpoint export layout | 本文、`docs/commands/agent.md`、migration notes | `agent_checkpoint_export_test` |
| retention / raw export / audit | 本文、operator/user docs、`docs/error-codes.md` | docs contract、audit tests |
| internal AgentRuntime fix bridge | `docs/development/internal/code-agent-runtime.md`、本文 | AG-22/AG-23 fix bridge or unsupported tests |
| test target add/rename | `Cargo.toml`、`tests/INDEX.md`、本文验收命令 | target itself must be runnable |

AG-24a 合规实现与 AG-24 closeout 必须逐行核对本矩阵。若某项未同步，PR 不能声明 Gate 8 完成；只能声明对应 AG 的局部实现。

### AG-16~AG-21 统一 Provider 接口落地实施计划（trait 草图 + 改动清单）

> 本节是 AG-16~AG-21 的可执行落地计划。结论支点（2026-06-22 source-grounded 复核）：**(1) 存储面无需迁移**——外部 Claude/Codex hook 捕获**不**走 git-internal AI 对象模型（`is_ai_object()` 族 `Run/Task/ToolInvocation/RunUsage/Evidence/Decision/ContextFrame/Intent/Plan/PatchSet/ContextSnapshot`），而是按 §「持久化与对象边界」和 §「文档边界与 Gate 8」的有意差异，落 `agent_session`/`agent_checkpoint`/`agent_usage_stats` 裸 SQL + `refs/libra/traces` 上的 Git-compatible `blob/tree/commit`。该 typed 模型仅由**内部** `libra code` AgentRuntime 使用（`orchestrator/persistence.rs` 构造 `RunEvent/TaskEvent/ContextFrame` 并 `.append(...)`，`projection/rebuild.rs` 反序列化投影进 `ai_index_*`）。**(2) Provider 接口需要统一,但不是新建**——Libra 已具备「一个核心 trait + 可选能力 trait」骨架，但存在三处碎片化必须收敛。Provider/capability 轴与存储对象模型是**两个独立问题**,唯一共享契约是归一化的 `LifecycleEvent` + `RedactedBytes`;本计划只动 provider/capability/lifecycle 轴,**不改存储对象模型**。

#### 0. 历史起点 → 目标对照（source-grounded）

> 本表保留 2026-06-17/07-04 起跑时的差距判断，用于解释 AG-16~AG-24a 的拆卡来源。当前实现是否完成，以本文件「当前状态」、测试矩阵、`tests/INDEX.md` 与 `plan.md` §10 为准；不要把本表的历史「缺口」列当作当前未完成项。

| 轴 | 历史起点锚点 | 起跑时缺口 | 目标 / 当前 closeout 口径 | AG |
|---|---|---|---|---|
| 注册键 | `AgentKind`（`adapter.rs:27`，7 变体，6 域命名映射已完整） | 无（已是单键） | 保持 `AgentKind` 为唯一注册键 | — |
| 核心 trait | `ObservedAgent`（`adapter.rs:191`：`provider_kind/provider_name/stability/read_transcript/protected_dirs`） | 无能力探测访问器 | 加 `as_*` 能力访问器 + `declared_capabilities()` 默认自省 | AG-16 |
| hook 能力 | **两套并存**：`ObservedAgentHooks`（`adapter.rs:223`，**0 impl**，dead）与 `hooks::HookProvider`（`provider.rs:101`，claude+gemini 真实 impl） | 重复且靠字符串桥（`runtime.rs:557` `"claude"→"claude_code"`）对接 | **删 `ObservedAgentHooks`**；hook 能力＝`ObservedAgent::as_hooks() -> Option<&dyn HookProvider>`，由 `AgentKind` 解析 | AG-16/AG-19 |
| hook 注册表 | `find_provider(name)`（`providers/mod.rs`，仅 `"claude"`/`"gemini"`） | 字符串键、缺 codex/opencode | 当前 `providers/{claude,codex,opencode}` 已落地 first-batch provider；Gemini 仅 legacy compatibility | AG-19 |
| 能力声明 | **无** `DeclaredAgentCaps`/`CapabilityDeclarer`（grep src/ 零命中，仅 E1 文档契约已冻结） | built-in 无统一能力面；external 无 8-bool 协商 | 落地 8-bool `DeclaredAgentCaps` + `CapabilityDeclarer`（E1） | AG-16/AG-18 |
| 可选能力 trait | 仅 `TranscriptTruncator`（`adapter.rs:242`）+ `TranscriptChunker`（`adapter.rs:251`，无 impl） | 缺 E1 其余能力 | 补 `TranscriptAnalyzer/PromptExtractor/TranscriptPreparer/TokenCalculator/ModelExtractor/TextGenerator/TranscriptCompactor/HookResponseWriter/SubagentAwareExtractor/SkillEventExtractor` | AG-16/AG-21 |
| lifecycle 事件 | `LifecycleEventKind` 13 变体（含 `SubagentStart`/`SubagentEnd`）+ `#[non_exhaustive]` | — | **A0-02 已落地**：subagent events 进入 metadata，且 `CheckpointScope::Subagent` 在边界物化独立 checkpoint | AG-19 / A0-02 |
| roster | `STABLE_AGENT_SLUGS`=`claude-code`/`gemini`（`mod.rs:216`） | 与第一批 `claude-code`/`codex`/`opencode` 不一致 | 当前删除独立常量，CLI roster 从 registry `supported_slugs()` 派生；Codex/OpenCode HookProvider 已落地，Gemini unsupported + uninstall-only | AG-17/AG-19 |
| external 安全 | `RpcAgent::spawn`（`rpc.rs:162`）`Stdio::inherit()` 且**未 `env_clear`** | 子进程继承 `*_API_KEY`/`LIBRA_STORAGE_*`/`LIBRA_D1_*` | 当前 `env_clear()` + allowlist、stderr capture/redact、settings gate、provenance、内置 slug 仿冒防护已落地；fd-exec 仍延期 | AG-18 |
| redaction | `RedactedSink`（`redaction.rs:219`）Phase-1 placeholder，未接 writer | 任何新持久化路径可绕过 redaction | 当前 hook ingest/checkpoint/export 路径有 redaction-before-persist 与 raw `--allow-raw` audit；未来新增 uploader/writer 仍必须保持类型/测试门禁 | AG-19/AG-20/AG-24a |
| checkpoint 幂等 | `agent_checkpoint` 纯 INSERT（`runtime.rs:900`，无 UPSERT） | 重放/崩溃重试主键冲突；窗口 B | 当前 catalog insert idempotency、doctor repair、prune window guard 和 reader/export tests 已落地 | AG-20 |

#### 1. 统一后的 trait 草图

> 与上文「Rust 契约草图（AG-16 pin）」「`AgentKind` 命名映射规则」对齐；下方为 **illustrative sketch**，绑定契约仍是 E1 的 8 个 snake_case key 与 schema pin test。Rust 没有 Go 的 interface 运行时断言,故 entire 的 `As*(ag)(iface, ok)` 在 Libra 用「核心 trait 上默认返回 `None` 的能力访问器」表达：built-in adapter 由 trait impl 决定 override 成 `Some(self)`，external RPC shim 由 `DeclaredAgentCaps` 的 bool 决定。

```rust
// ── 单一注册键（现状保留，adapter.rs:27）────────────────────────────
pub enum AgentKind { ClaudeCode, Cursor, Codex, Gemini, OpenCode, Copilot, FactoryAi }

// ── 8-bool 能力声明（新增；E1 + AG-16 已固定字段）──────────
// 故意不进 DeclaredAgentCaps：ModelExtractor / SkillEventExtractor /
// SessionBaseDirProvider；PromptExtractor 无独立 key，gate 复用 transcript_analyzer。
pub struct DeclaredAgentCaps { /* 8 bool，字段见 E1 */ }

/// external `libra-agent-*` 用它覆盖 `declared_capabilities()` 的自省默认值；
/// built-in adapter 不实现本 trait，走 trait-impl 自省。
pub trait CapabilityDeclarer { fn declared_capabilities(&self) -> DeclaredAgentCaps; }

// ── 核心 trait（现状 + 新增能力访问器，adapter.rs:191）──────────────────
pub trait ObservedAgent: Send + Sync {
    fn provider_kind(&self) -> AgentKind;
    fn provider_name(&self) -> &'static str;
    fn stability(&self) -> AgentStability { AgentStability::Stable }
    fn read_transcript(&self, s: &AgentSessionCtx) -> Result<Option<Vec<u8>>>; // 返回 raw，由 runtime 过 Redactor
    fn protected_dirs(&self) -> &'static [&'static str];

    // ↓ 新增：Rust 版 `As*` 能力探测。默认 None，实现某能力的 adapter override 为 Some(self)。
    fn as_hooks(&self) -> Option<&dyn HookProvider> { None }            // 取代 dead 的 ObservedAgentHooks
    fn as_transcript_analyzer(&self) -> Option<&dyn TranscriptAnalyzer> { None }
    fn as_prompt_extractor(&self) -> Option<&dyn PromptExtractor> { None } // gate 复用 transcript_analyzer
    fn as_transcript_preparer(&self) -> Option<&dyn TranscriptPreparer> { None }
    fn as_token_calculator(&self) -> Option<&dyn TokenCalculator> { None }
    fn as_model_extractor(&self) -> Option<&dyn ModelExtractor> { None }   // 不进 8-bool
    fn as_text_generator(&self) -> Option<&dyn TextGenerator> { None }
    fn as_transcript_compactor(&self) -> Option<&dyn TranscriptCompactor> { None }
    fn as_hook_response_writer(&self) -> Option<&dyn HookResponseWriter> { None }
    fn as_subagent_aware_extractor(&self) -> Option<&dyn SubagentAwareExtractor> { None }
    fn as_skill_event_extractor(&self) -> Option<&dyn SkillEventExtractor> { None } // 不进 8-bool
    fn as_transcript_truncator(&self) -> Option<&dyn TranscriptTruncator> { None }   // 现状保留
    fn as_transcript_chunker(&self) -> Option<&dyn TranscriptChunker> { None }       // 现状保留

    // 默认按访问器自省导出 8-bool（E1）；external RPC shim 由 CapabilityDeclarer override。
    fn declared_capabilities(&self) -> DeclaredAgentCaps {
        DeclaredAgentCaps {
            // hooks: self.as_hooks().is_some(), transcript_analyzer: self.as_transcript_analyzer().is_some(), …
            // compact_transcript: self.as_transcript_compactor().is_some(), …（8 个，对应 E1）
        }
    }
}

// ── hook 能力：复用现有 HookProvider（provider.rs:101，方法不变），删除 ObservedAgentHooks ──
pub trait HookProvider: Sync { /* provider_name/source_name/supported_commands/parse_hook_event/
    dedup_identity_keys/lifecycle_fallback_events/command_output/post_process_event/
    install_hooks/uninstall_hooks/hooks_are_installed —— 现状签名保持 */ }

// ── 其余可选能力 trait（新增，语义取自 E1/entire）────────────────────────
pub trait TranscriptAnalyzer: ObservedAgent { /* get_transcript_position / extract_modified_files_from_offset */ }
pub trait PromptExtractor: ObservedAgent   { /* extract_prompts(from_offset)；external 由 transcript_analyzer 解锁 */ }
pub trait TranscriptPreparer: ObservedAgent { fn prepare_transcript(&self, s: &AgentSessionCtx) -> Result<()>; }
pub trait TokenCalculator: ObservedAgent   { fn calculate_token_usage(&self, data: &[u8], from: usize) -> Result<CompletionUsageSummary>; } // E6
pub trait ModelExtractor: ObservedAgent    { fn extract_model(&self, data: &[u8]) -> Result<Option<String>>; }
pub trait TextGenerator: ObservedAgent     { /* generate_text(prompt, model) */ }
pub trait TranscriptCompactor: ObservedAgent { /* compact_transcript */ }
pub trait HookResponseWriter: ObservedAgent { fn write_hook_response(&self, message: &str) -> Result<()>; }
pub trait SubagentAwareExtractor: ObservedAgent { /* extract_parent_and_subagents(parent, child_sources)：modified-files 并集 + parent/child usage 分型 */ }
pub trait SkillEventExtractor: ObservedAgent { fn extract_skill_events(&self, data: &[u8], from: usize) -> Result<Vec<SkillEvent>>; } // E7
// 现状保留：TranscriptTruncator (adapter.rs:242)、TranscriptChunker (adapter.rs:251)

// ── lifecycle 事件：补 2 变体 + non_exhaustive（lifecycle.rs:35；E3 695/698）──────────
#[non_exhaustive]
pub enum LifecycleEventKind {
    SessionStart, TurnStart, ToolUse, ModelUpdate, Compaction, CompactionCompleted,
    PermissionRequest, SourceEnabled, SourceDisabled, TurnEnd, SessionEnd,
    SubagentStart, SubagentEnd,  // 新增；同步 Display 与 dispatcher match
}

// ── 注册/解析：AgentKind 单键（mod.rs:69），删字符串 find_provider ────────────────
pub fn agent_for(kind: AgentKind) -> &'static dyn ObservedAgent;                 // 现状已有
pub fn hooks_for(kind: AgentKind) -> Option<&'static dyn HookProvider> {          // 取代 find_provider(name)
    agent_for(kind).as_hooks()
}
```

**SubagentStart/End 来源说明**：当前 boundary 事件仅由 Codex 原生 hook 产生（`SubagentStart` / `SubagentStop` → Libra `subagent-start` / `subagent-end`）；Claude 的 forward map 为 SessionStart/UserPromptSubmit/PreToolUse/PostToolUse/Stop/SessionEnd（DR-00 起 `PreToolUse` 与 `PostToolUse` 一并转发到 `tool-use`，二者都映射 `LifecycleEventKind::ToolUse`），其中**不含任何 subagent 边界事件**，不会从 Task transcript 合成伪 boundary。Claude `Task` 只提示可能存在子代理活动；M5 通过 `<session>/subagents/*.jsonl` 发现真实 content，且没有稳定 hook ID 时保持 `unresolved`。`SubagentAwareExtractor` 的多源输入仅用于父 metadata 的文件并集与 usage 汇总，不制造 lifecycle 边界。

#### 1.1 Provider interface 详细设计

统一 provider interface 的目标不是引入第三套抽象，而是把当前分散的 `ObservedAgent`、`HookProvider`、stable-promoted transcript adapter、external RPC shim 收敛到一个 `AgentKind`-keyed registry。所有命名、capability、hook install、transcript read、launchability、JSON status 都必须从同一 registry 派生。

**设计原则**：

1. `AgentKind` 是唯一强类型 key。CLI slug、DB value、provider name、config paths、protected dirs、support wave、capability matrix 都是 `AgentKind` 的派生属性。
2. `ObservedAgent` 是 core identity + transcript access trait；`HookProvider` 是 hook 能力 trait；其它能力通过 `as_*` optional accessor 暴露。不得再新增与二者平行的 `Provider`/`Adapter`/`Integration` trait。
3. Built-in provider 的 capability 由 Rust trait impl 自省；external `libra-agent-*` 的 capability 由 RPC `info.capabilities` 声明。external binary 即使实现了方法，未声明 capability 也必须 fail-closed。
4. Provider parser 只产 canonical `LifecycleEvent`；持久化、redaction、owner filtering、checkpoint writer 全部在 central runtime 中完成。
5. Registry 是静态、可审计、可测试的；不使用动态 plugin self-register 来扩展 built-in `AgentKind`。external binary 只能进入 external/quarantine path，不能扩展 `agent_session.agent_kind` CHECK enum。

**模块目标结构**：

```text
src/internal/ai/observed_agents/
  adapter.rs          # AgentKind, ObservedAgent, AgentSessionCtx, core errors
  capability.rs       # DeclaredAgentCaps, capability accessors, optional capability traits
  registry.rs         # AgentRegistration table + agent_for(kind) + capability matrix
  builtin/
    claude_code.rs
    codex.rs
    opencode.rs
    stable_promoted.rs
  rpc.rs              # external libra-agent-* shim implementing ObservedAgent

src/internal/ai/hooks/
  provider.rs         # HookProvider, ProviderHookCommand, install options
  providers/
    claude.rs
    codex.rs
    opencode.rs
```

`hooks/providers/*` 可保留 provider-specific config writer/parser 代码，但 registry 查找不能再按字符串 `find_provider("claude")`；必须由 `AgentKind` 经 `agent_for(kind).as_hooks()` 取得。

**AgentRegistration 静态表**：

```rust
pub struct AgentRegistration {
    pub kind: AgentKind,
    pub slug: &'static str,
    pub db_value: &'static str,
    pub provider_name: &'static str,
    pub support_wave: Option<&'static str>,
    pub supported: bool,
    pub config_paths: &'static [&'static str],
    pub protected_dirs: &'static [&'static str],
    pub adapter: &'static dyn ObservedAgent,
}
```

Rules：

- `slug == kind.as_cli_slug()`，`db_value == kind.as_db_str()`，二者必须由 architecture guard 断言。
- 第一批只有 `claude-code`、`codex`、`opencode` 设置 `supported=true`、`support_wave=Some("first_batch")`。
- `gemini`、`cursor`、`copilot`、`factory-ai` 等可保留 adapter 作为 migration/background，但 `supported=false`，不得从该表导出 `hook_installable=true` 或 `launchable_* = true`。
- `provider_name` 是 hook/RPC attribution 字段，不是 DB value。Claude 可以是 `claude`，但写 DB 时必须使用 `kind.as_db_str() == "claude_code"`。
- `config_paths` 用于 `list --json`、doctor 和 install preview；provider-specific installer 仍负责实际读写。

**Capability matrix 派生规则**：

| JSON 字段 | 来源 | 说明 |
|---|---|---|
| `registered` | `AgentRegistration` 存在 | 源码知道该 kind，不代表 supported |
| `supported` | registration.supported | 只对第一批 true |
| `support_wave` | registration.support_wave | 第一批固定 `first_batch` |
| `transcript_readable` | core `ObservedAgent::read_transcript` 可用且 adapter 不返回 preview-only `NotYetImplemented` | stable-promoted 可 true，但非首批仍 `supported=false`；`pi` 保持 false，因其通用 reader 关闭，会话内容由 PI-35 的有界会话源与 PI-10 的显式 import 读取 |
| `hook_installable` | `agent.as_hooks().is_some() && supported` | capability + roster 双门控 |
| `installed` | `as_hooks().hooks_are_installed()` | 只在 `hook_installable=true` 时调用；否则 false |
| `launchable_review` | registry row `launchable_review`（AG-22 已落地：首批 `claude-code`/`codex`/`opencode` 为 true；`libra review` launcher 以该 flag 为唯一门控事实源，supported ≠ launchable） | registered/readable 不等于 launchable |
| `launchable_investigate` | registry row `launchable_investigate`（AG-23 已落地：首批 `claude-code`/`codex`/`opencode` 为 true；`libra investigate` launcher 以该 flag 为唯一门控事实源，与 `launchable_review` 独立声明、独立门控） | 与 review 分开 |
| `external_binary` | RPC shim registration | built-in false；external true 且必须带 absolute path |
| `capabilities` | `DeclaredAgentCaps` | 8-bool wire shape，字段名固定 |

**DeclaredAgentCaps 8-bool contract**：

```rust
pub struct DeclaredAgentCaps {
    pub hooks: bool,
    pub transcript_analyzer: bool,
    pub transcript_preparer: bool,
    pub token_calculator: bool,
    pub compact_transcript: bool,
    pub text_generator: bool,
    pub hook_response_writer: bool,
    pub subagent_aware_extractor: bool,
}
```

Wire key 必须是 snake_case，顺序由 schema pin test 固定。以下能力故意不进 8-bool：

- `ModelExtractor`：built-in transcript fallback；external 应通过 hook/RPC event 或 transcript analyzer 提供 model。
- `SkillEventExtractor`：当前 built-in-only，external 不通过 E1 暴露。
- `SessionBaseDirProvider` / restored path resolver：本地 path convention，不是 external protocol 能力。
- `PromptExtractor`：概念上属于 transcript analysis，external gate 复用 `transcript_analyzer`。
- `TranscriptTruncator` / `TranscriptChunker`：Libra 内部 rewind/export 能力，后续若外部化必须 bump E1。

**Built-in capability gate**：

Built-in adapter 不需要手写 `DeclaredAgentCaps`。默认 `declared_capabilities()` 按 `as_*().is_some()` 自省生成。实现者添加能力时必须同时：

- 实现对应 optional trait。
- override `ObservedAgent::as_<cap>() -> Some(self)`。
- 添加 capability matrix snapshot test。
- 若能力影响用户可见行为，同 PR 更新 `docs/commands/agent.md`。

**External RPC capability gate**：

External binary discovery 成功后创建 `RpcObservedAgent`，它必须保存 `DeclaredAgentCaps`。每个 optional method call 都按以下顺序处理：

```text
resolve external binary registration
  -> settings/provenance/env/stderr safety gate
  -> protocol_version compatible
  -> declared capability bool == true
  -> method-specific timeout/IO cap
  -> RPC invoke
  -> parse bounded response
  -> validate/redact before caller sees data
```

若 method 存在但 capability bool 为 false，返回 stable error `ERR_AGENT_CAPABILITY_UNDECLARED`。若 capability bool 为 true 但 method 缺失或 protocol mismatch，返回 stable error 并 mark provider degraded；不得 fallback 到 raw shell execution 或 guessed parser。

**HookProvider contract 细化**：

| 方法 | 允许副作用 | 禁止副作用 | 失败语义 |
|---|---|---|---|
| `parse_hook_event` | 无；只解析 envelope 到 `LifecycleEvent` | 写 DB、写 object、读完整 transcript、spawn 外部进程 | malformed/unknown fail-closed |
| `install_hooks` | 只写 provider config 中 Libra-managed entries | 删除用户 hook、创建 session/checkpoint、改工作树业务文件 | fail-closed；原子写回或不写 |
| `uninstall_hooks` | 只删除 Libra-managed entries | 删除用户配置、删除已捕获数据 | fail-closed；无配置时成功 no-op |
| `hooks_are_installed` | 只读 provider config | 创建/修复 config、写状态 | 读/parse 失败返回 error，由 caller 标 unknown/false |
| `command_output` | 返回 provider 期望 stdout payload | 读取 secret、依赖 DB 写入成功后才生成 | serialize 失败 fail-closed |
| `post_process_event` | 仅小范围 metadata enrich，必须 bounded | 写 checkpoint、绕过 redaction、读任意 path | error fail-closed unless documented partial extractor |

`parse_hook_event` 必须接收 provider-native event name，但输出的 `LifecycleEventKind` 只用 canonical enum。未知 upstream event 默认 fail-closed，除非 provider 明确把该 hook 定义为 pass-through/no lifecycle action。

**Install/uninstall 原子性**：

- Installer 先解析 existing config 到 raw-preserving structure，保留 unknown top-level keys、unknown hook event、non-Libra command、matcher、comments（TOML 可保留时必须保留）。
- Installer 只 upsert commands whose prefix matches current Libra managed prefix；`--force` 只删除并重建 Libra-managed entries。
- 写回必须使用 temp sibling + fsync + atomic rename；写后重新读取验证。验证失败要 restore 或返回明确错误，不能把 `installed=true` 写入 JSON/status。
- Disable/remove 不删除 `agent_session`、`agent_checkpoint`、`refs/libra/traces`。

**Provider lookup 流程**：

```text
CLI slug / hook route / DB row
  -> AgentKind::from_cli_slug or AgentKind::from_db_str
  -> registration_for(kind)
  -> enforce supported/support_wave for public command
  -> agent_for(kind)
  -> capability accessor (as_hooks/as_transcript_analyzer/...)
  -> central runtime / command handler
```

Special cases：

- Hook route should prefer `libra hooks <slug> <verb>` and map slug through `AgentKind::from_cli_slug()`。内部 hidden route 可保留 compatibility shim，但最终都必须进入同一 `AgentKind` path。
- DB reads must use `AgentKind::from_db_str()` strict parser；禁止用 CLI alias parser 读取 DB value。
- External binary slug 不能映射到 built-in `AgentKind`；发现 `libra-agent-claude-code` / `libra-agent-codex` / `libra-agent-opencode` 时 skip-and-log。

**生命周期与 provider interface 的边界**：

- `LifecycleEvent` 是 provider interface 与 persistence writer 的唯一共享数据结构。
- `LifecycleEvent` 不应包含 provider raw JSON；需要 provider-specific metadata 时放入 bounded `metadata` map，且每个 key 必须有 schema/version 和 redaction 规则。
- `ToolUse` 事件必须尽量包含 normalized file deltas（`modified_files`、`new_files`、`deleted_files`），避免 checkpoint writer 为了推导文件变更读取 raw `tool_input`。
- `SubagentStart`/`SubagentEnd` 可由 hook parser 或 transcript extractor 合成；合成者必须写 `provenance.source = "hook" | "transcript"`。

**迁移顺序**：

1. AG-16：新增 `capability.rs`、`registry.rs`、`AgentRegistration`、capability matrix JSON；保留旧 `find_provider` thin shim 但标 deprecated。
2. AG-16 同 PR 或后续：删除 dead `ObservedAgentHooks`，改调用点用 `as_hooks()`。
3. AG-17：CLI `list/add/remove` 从 registry 派生输出；不再用 `STABLE_AGENT_SLUGS` 作为唯一事实源。
4. AG-18：external RPC shim 实现 `ObservedAgent` + `CapabilityDeclarer`，按 `DeclaredAgentCaps` gate method。
5. AG-19：`hooks/providers` 增 Codex/OpenCode；`process_hook_event_with_target` 从 `AgentKind` 取 hook provider；删除 runtime 中 provider_name 字符串转 DB value 的 match。
6. AG-20/AG-21：把 transcript analyzer/token/subagent/skill 等 optional traits 接入 checkpoint/export，但保持 extractor fail-open、writer fail-closed。

**Provider interface architecture guards**：

- `AgentKind::all()`、SQL CHECK enum、registry table、本文 first-batch roster 必须由 compat test 比对。
- 每个 `AgentRegistration` 的 `slug` / `db_value` 必须等于 `AgentKind` 方法返回值。
- `supported=true` 的 registration 必须有 `support_wave`；`support_wave=first_batch` 的集合必须恰好是 `claude-code`、`codex`、`opencode`。
- `hook_installable=true` 只能来自 `supported=true && as_hooks().is_some()`。
- `find_provider(&str)` 如果暂时保留，只能调用 `hooks_for(AgentKind)`，不能拥有独立 match table。
- provider modules 禁止 import checkpoint writer、command handlers、internal AgentRuntime mutating modules；parser 只能依赖 lifecycle/provider/common validation 类型。

#### 2. 改动清单（按 AG，逐文件 + 现状锚点）

**AG-16 — capability contract / roster / quarantine**
- 新增 `src/internal/ai/observed_agents/capability.rs`：`DeclaredAgentCaps`（8 bool，精确匹配 E1）+ `CapabilityDeclarer` + 新可选能力 trait 定义（见 §1）。
- 改 `adapter.rs:191` `ObservedAgent`：加 `as_*` 访问器（默认 `None`）+ `declared_capabilities()` 自省默认实现。
- **删 `adapter.rs:223` `ObservedAgentHooks`**（0 impl，dead dup）；其能力由 `ObservedAgent::as_hooks()` 表达。
- 新增按 `AgentKind` 索引的静态 capability matrix，落 `observed_agents/registry.rs`（`slug/agent_kind/db_value/supported/support_wave/registered/transcript_readable/hook_installable/installed/launchable_review/launchable_investigate/external_binary/config_paths/capabilities`，见「第一批支持项目」）。gemini/cursor/copilot/factory-ai → quarantine/unsupported。**注**：CLI 侧 roster 常量 `mod.rs:216` `STABLE_AGENT_SLUGS` 的收敛不在 AG-16——AG-16 只冻结 `observed_agents/{capability,registry}.rs` 事实源，CLI roster 由 AG-17 承接（与 plan.md A1「任务归属澄清」同口径）。
- 测试（注册 `Cargo.toml [[test]]` + `tests/INDEX.md`）：`compat_agent_capability_matrix_pin::{declared_agent_caps_wire_keys_are_exactly_e1, known_agent_capability_matrix_matches_current_roster, unsupported_external_agent_kind_is_quarantined}`；`compat_agent_architecture_guard::{agent_kind_enum_sql_check_and_doc_roster_stay_in_sync, all_known_agent_kinds_resolve_non_null_adapter, observed_agent_modules_do_not_import_runtime_or_checkpoint_layers}`。
- Must-not（卡）：**不改 writer 先于 storage schema**；不把非首批 agent 标 supported/installable。

**AG-17 — CLI alias parity**
- 改 `src/command/agent/*`：`list`/`add`/`remove` 作为 `status`/`enable`/`disable` 的**严格同语义/退出码/JSON** alias；`add`/`remove` 无 name 等价无参（全部 stable agents，`mod.rs:117`）；非首批输入返回 actionable unsupported（不静默成功、不写 hook、不标 installable）。
- 改 `mod.rs:216` `STABLE_AGENT_SLUGS`：`claude-code`/`gemini` → `claude-code`/`codex`/`opencode`（CLI roster 从 AG-16 registry 派生，不再作独立事实源，见迁移顺序 #3）。
- gemini 降级为 **uninstall-only 通道**：`remove gemini` / `disable --agent gemini` 可卸载存量 Libra-managed hooks、幂等（未安装状态重复 remove exit 0 或明确提示）、只删 Libra 自有 entry、保留用户条目、不删已捕获数据；卸载后 `add/enable gemini` 返回 actionable unsupported；存量 `agent_kind=gemini` 数据只读可查（与 E4-libra-v1 节一致）。
- list JSON 字段冻结：`slug/agent_kind/stability/hook_installable/installed/transcript_readable/external_binary`（+ roster 段的 supported/support_wave/launchable_*；安装态 wire key 统一为 `installed`，与「第一批支持项目」matrix 一致，不用 `hooks_installed`）。
- 测试：`command_test::{agent_list_add_remove_aliases_parse, agent_list_json_contains_capability_fields, agent_add_non_hook_installable_returns_actionable_unsupported, agent_remove_gemini_uninstalls_legacy_hooks_idempotent, agent_remove_preserves_user_hook_entries}`。

**AG-18 — external `libra-agent-<name>` protocol v2 + 安全**
- 改 `observed_agents/rpc.rs`：实现 v2 `info`（含 8-bool `capabilities` object，E2），与 v1 `capabilities` method（`rpc.rs:375` `negotiate_capabilities()`）**并存**；external shim 实现 `ObservedAgent`，其 `as_*` 访问器按 `DeclaredAgentCaps` bool 返回 `Some`，3 个非声明能力（`model_extract`/`skill_events`/`session_base_dir`）按 v1 `methods[]` 解锁，`PromptExtractor` 由 `transcript_analyzer` 解锁，未声明 fail-closed。
- **安全必修**：`RpcAgent::spawn`（`rpc.rs:162`）spawn 前 `env_clear()` 再注入 allowlist（`LIBRA_AGENT_PROTOCOL_VERSION`/`LIBRA_CLI_VERSION`/`LIBRA_REPO_ROOT`），杜绝继承 `*_API_KEY`/`LIBRA_STORAGE_*`/`LIBRA_D1_*`；stderr capture+redact；`discover_rpc_agents`（`rpc.rs:552`）加内置 slug 仿冒防护（`RPC_BINARY_PREFIX="libra-agent-"`，`rpc.rs:50`）。
- 测试：`agent_rpc_external_test::{info_success_registers_binary, version_mismatch_is_skipped_with_reason, timeout_and_oversize_are_fail_closed, undeclared_capability_method_is_rejected, stderr_is_capped_redacted_and_not_inherited}`。

**AG-19 — normalized lifecycle dispatcher**
- 改 `hooks/lifecycle.rs:35`：加 `SubagentStart`/`SubagentEnd` + `#[non_exhaustive]`，同步 `Display` 与 dispatcher match（未知事件 skip-and-log，E3 698）。
- 改 `hooks/runtime.rs:557`：删 `"claude"/"gemini"` provider_name→agent_kind 字符串桥，改用 `hooks_for(AgentKind)`；同步删 `providers/mod.rs::find_provider` 字符串注册表（或保留 thin shim 标 deprecated）。
- 新增 Codex / OpenCode `HookProvider`（新 builtin adapter + `as_hooks()`）：Codex 和 OpenCode 的配置入口必须按真实上游 CLI 版本实测固定（Codex 需处理用户级 `[hooks.state]` trust/enabled 门控；OpenCode 预期为 plugin/config 入口），不得默认写未证实的 `.codex/hooks.json` / `.opencode/hooks.json` / `[features] hooks=true`。gemini `HookProvider` 不再列 supported/installable。
- central validation + owner filtering（first-writer-wins，`SessionStart`/`TurnStart` 豁免）+ redaction-before-persist：所有写入只接受 `RedactedBytes`（接 `RedactedSink`，`redaction.rs:219`），provider parser 仍只产 `LifecycleEvent`、不直接写 checkpoint。
- 测试：`agent_lifecycle_event_test::{capture_ingress_validation_matrix, owner_claim_prevents_duplicate_checkpoint, subagent_end_materializes_distinct_subagent_scope_checkpoint}`；trust 配置见 `agent_enable_install_path_test::{codex_enable_writes_canonical_binary_path_and_trust_entries, codex_enable_rejects_malformed_trust_config_without_partial_mutation}`；`agent_checkpoint_redaction_test::raw_hook_input_is_redacted_before_persist`。

**AG-20 — checkpoint export / lazy IO（存储面，保持 bespoke）**
- 改 `history.rs:880` `append_checkpoint_commit` / `command/agent/checkpoint.rs`：E4 root/session payload、`content_hash`（`sha256:` 前缀）、chunking/zstd（落地 `TranscriptChunker`，`adapter.rs:251` 现无 impl）、metadata-first list + fixed safe-summary show（`--limit 50`/cap 500/keyset cursor）。
- 改 `runtime.rs:900` `agent_checkpoint` INSERT → 幂等（UPSERT/探测 `traces_commit`），消除窗口 B；doctor 三类检测+repair（见「doctor repair 矩阵」）；prune 窗口 A/B 并发保护。
- **存储不变量**：继续写 `blob/tree/commit` + catalog 行，**不**构造 git-internal `is_ai_object()` 类型；返回字段 `commit_hash` 不与 DB 列 `traces_commit` 混用。
- 测试：`agent_checkpoint_export_test::*`（见测试矩阵）。

**AG-21 — transcript intelligence / skill events**
- 在 claude-code / codex / opencode adapter 上实现新可选能力 trait：`TranscriptAnalyzer`/`PromptExtractor`/`TokenCalculator`（E6 wire key → `CompletionUsageSummary` 显式映射）/`ModelExtractor`/`SubagentAwareExtractor`/`SkillEventExtractor`（E7 `SkillEvent` + curated registry）。extractor 缺失/可选字段缺失 **fail-open 标 `partial`**；redaction/path/写入仍 fail-closed。
- 测试：`agent_transcript_intelligence_test::{claude_codex_opencode_fixtures_extract_metadata_or_partial, token_usage_mapping_uses_e6_wire_keys, missing_optional_files_return_partial_not_panic, skill_events_project_for_claude_and_codex}`。

#### 3. 存储边界声明（本计划**不**触碰）

- 外部捕获持久化**保持** §「持久化与对象边界」契约：`agent_session`/`agent_checkpoint`/`agent_usage_stats` 裸 SQL（无 SeaORM entity）+ `refs/libra/traces` 的 `blob/tree/commit`，SQLite 只存摘要与 OID 指针。
- **不**把外部捕获迁到 git-internal AI 对象模型(`Run/Task/ToolInvocation/RunUsage/...`)。理由：(a) §「文档边界与 Gate 8」禁止外部捕获与内部 `libra code` DB 表语义/checkpoint 类型混用；(b) AG-16 must-not「不改 storage schema 先于 writer」；(c) git-internal 对该对象族**只提供序列化与内容寻址**，loose-object writer / ref 锚定 / gc 保留全是宿主责任且这些对象**不可进 packfile**——迁移成本高、收益仅「内外统一查询」，非本计划目标。
- 若未来确需统一查询面,正确做法是**新增**一层只读投影器(capture store → typed 对象 + 复用 `ai_index_*`/`ProjectionRebuilder` 模式),且**先修订 spec 契约**,绝不替换现有 writer。
- 因此 provider/capability 轴与存储对象模型解耦,本计划唯一对存储的接触点是 AG-19/AG-20 的 `RedactedBytes` 写入约束与 AG-20 的幂等/导出格式。

#### 4. 执行顺序与并行

1. **AG-16**（先行，Gate 8 第一张卡）：纯契约 + roster pin + 删 dead trait,除 trait 面与 roster 外无行为变化。
2. **AG-17** ∥ **AG-18**：alias parity 与 external RPC v2+安全可并行（均只依赖 AG-16）。
3. **AG-19**（依赖 AG-16；AG-18 可并行）：lifecycle 扩展 + Codex/OpenCode `HookProvider` + 字符串桥拆除 + redaction-before-persist。
4. **AG-20**（依赖 AG-16、AG-19 writer 契约）：导出格式 + 幂等 + doctor repair + chunking。
5. **AG-21**（依赖 AG-16、AG-18、AG-20）：能力 trait 在 claude/codex/opencode 落地。
6. **AG-22** ∥ **AG-23**（依赖 AG-16、AG-18、AG-20/AG-21）：先落 read-only review/investigate；mutating `--fix` 必须等待内部 fix bridge。
7. **AG-24a**（依赖 AG-20、AG-21）：retention GC（transcript/stderr/findings 三窗口）、erasure、本地对象/SQLite/ref 一致性、raw 访问授权（`--allow-raw`）和 append-only audit。
8. **AG-24**（依赖 AG-16~AG-24a）：docs、compat、tests/INDEX、release notes 和 source-of-truth drift guard 收口。

> 每张卡落地时同步测试模块声明、独立目标的 Cargo 注册与索引行，以及本节锚点和测试矩阵（AG-24a 看实现证据，AG-24 看收口证据）。

### 测试目标与 INDEX 同步

> **运行入口**：Cargo 目标以 `tests/INDEX.md` 为准。下表保留用例的模块限定名；`agent_ai_suite` 收录 Agent 集成模块，`compat_suite` 收录兼容守卫，独立 span 目标显式登记在 `Cargo.toml`。命令层的 `tests/command/agent_checkpoint_test.rs` 由 `tests/command/mod.rs` 纳入 `command_test`。
>
> **2026-07-03 漂移修正**：内部运行时计划事实源已改为 `docs/development/internal/code-agent-runtime.md`，`docs/development/agent.md` 与旧 `docs/development/code-agent-runtime.md` 不在当前事实源路径。后续 compat doc guard 应补一个 source-of-truth 测试，禁止本文或 companion doc 重新引入 `../agent.md` / `../web-only.md` / `../code-agent-runtime.md` 的 Markdown 链接。

| AG / 契约 | target 状态 | 必须包含的 `<target>::<test_fn>` | 注册 / INDEX / 命令要求 |
|---|---|---|---|
| AG-16 / E1 / E9 | `compat_agent_capability_matrix_pin`：已注册（2026-07-04，AG-16 落地） | `compat_agent_capability_matrix_pin::declared_agent_caps_wire_keys_are_exactly_e1`; `compat_agent_capability_matrix_pin::known_agent_capability_matrix_matches_current_roster`; `compat_agent_capability_matrix_pin::unsupported_external_agent_kind_is_quarantined` | 新增 target 时同步 `Cargo.toml` + `tests/INDEX.md`；未注册前不得把该命令列入当前必跑清单 |
| AG-16 + AG-24 | `compat_agent_architecture_guard`：已注册（2026-07-04，AG-16 落地；`observed_agent_modules_do_not_import_runtime_or_checkpoint_layers` 放行 doc 注释与 `orchestrator::types` 数据 seam——`derived.rs:70` 既存投影依赖） | `compat_agent_architecture_guard::observed_agent_modules_do_not_import_runtime_or_checkpoint_layers`; `compat_agent_architecture_guard::all_known_agent_kinds_resolve_non_null_adapter`; `compat_agent_architecture_guard::external_agent_info_is_required_for_registration`; `compat_agent_architecture_guard::agent_kind_enum_sql_check_and_doc_roster_stay_in_sync` | 新增 target 时同步 `Cargo.toml` + `tests/INDEX.md`；失败才可作为 Gate 8 阻断信号 |
| AG-24 partial（已交付） | `compat_agent_docs_contract`：已注册 | `compat_agent_docs_contract::agent_doc_keeps_claudecode_marked_removed_not_active` | 守卫 `claudecode` 不得复活 + 文档事实一致性 |
| AG-24a/AG-24 docs/schema/compliance/source-of-truth | `compat_agent_docs_contract`：已注册 | `compat_agent_docs_contract::agent_doc_tracks_schema_versioning_and_retention_policy`; `compat_agent_docs_contract::agent_doc_tracks_code_agent_runtime_source_of_truth` | 守卫 public schema/retention/raw export 约束与旧事实源链接不复活；新增 public schema 时同步该 target、`tests/INDEX.md` 和 `tests/compat/README.md` |
| AG-24 partial（已交付） | `compat_agent_run_non_exhaustive_guard`：已注册 | （见 `agent_run/` 下 `#[non_exhaustive]` 各 enum） | Wave 1；守卫内部 agent run 类型演进 |
| AG-17 | `command_test`：已注册 target；AG-17 五个测试已实现（2026-07-04，`tests/command/agent_roster_test.rs`） | `command_test::agent_list_add_remove_aliases_parse`; `command_test::agent_list_json_contains_capability_fields`; `command_test::agent_add_non_hook_installable_returns_actionable_unsupported`; `command_test::agent_remove_gemini_uninstalls_legacy_hooks_idempotent`; `command_test::agent_remove_preserves_user_hook_entries` | `list` / `add` / `remove` alias 落地时补测试；未补前不得声称 AG-17 有 command coverage |
| AG-18 / E2 | `agent_rpc_external_test`：已注册（2026-07-04，A3 落地；`agent_ai_suite` 模块；`agent.rpc.invoke` span 断言独立于 `agent_rpc_span_test`——单测试二进制规避 tracing callsite-cache 并发竞态） | `agent_rpc_external_test::info_success_registers_binary`; `agent_rpc_external_test::version_mismatch_is_skipped_with_reason`; `agent_rpc_external_test::timeout_and_oversize_are_fail_closed`; `agent_rpc_external_test::undeclared_capability_method_is_rejected`; `agent_rpc_external_test::stderr_is_capped_redacted_and_not_inherited` | Wave 1/2；原场景名 `agent_external_protocol_v2_matrix` 只作为目的说明，不再作为命令名 |
| AG-19 / E3 | `agent_lifecycle_event_test`：已注册（`agent_ai_suite` 模块） | `agent_lifecycle_event_test::capture_ingress_validation_matrix`; `agent_lifecycle_event_test::owner_claim_prevents_duplicate_checkpoint`; `agent_lifecycle_event_test::unknown_event_type_is_skipped_not_fatal`; `agent_lifecycle_event_test::kind_mismatch_still_fails_closed`; `agent_lifecycle_event_test::simultaneous_stop_race_yields_single_owner_checkpoints`; `agent_lifecycle_event_test::subagent_end_materializes_distinct_subagent_scope_checkpoint` | Wave 1；覆盖 owner claim、unknown event、kind mismatch、race closure、Gemini uninstall-only；**A0-02**：SubagentStart/End 物化独立 `scope='subagent'` checkpoint |
| AG-19 redaction | `agent_checkpoint_redaction_test`：已注册（`agent_ai_suite` 模块） | `agent_checkpoint_redaction_test::raw_hook_input_is_redacted_before_persist`; `agent_checkpoint_redaction_test::tool_response_is_redacted_too`; `agent_checkpoint_redaction_test::assistant_message_is_redacted_too`; `agent_checkpoint_redaction_test::extractor_warning_does_not_include_secret_owner_or_prompt`; `agent_checkpoint_redaction_test::extraction_derived_strings_are_redacted_in_metadata` | Wave 1；与 lifecycle/checkpoint writer 同步，覆盖 prompt/tool_response/assistant/derived metadata redaction |
| AG-20 / E4 / E5 | `agent_checkpoint_export_test` / `agent_checkpoint_reader_test` / `agent_doctor_repair_test` / `command_test` agent clean/push/checkpoint slices：已注册 | `agent_checkpoint_export_test::writer_emits_all_six_e4_libra_entries`; `agent_checkpoint_export_test::content_hash_format_and_recompute`; `history::tests::checkpoint_writer_chunks_transcript_with_task_scoped_test_threshold`（lib）; `agent_checkpoint_export_test::chunking_oversize_single_line_is_hard_error`; `agent_checkpoint_reader_test::checkpoint_list_walks_keyset_pages_without_overlap_or_gap`; `agent_checkpoint_reader_test::checkpoint_show_hides_catalog_internals_and_metadata_in_human_and_json`; `agent_doctor_repair_test::class2_missing_catalog_row_detected_and_repaired`; `command_test::agent_checkpoint_rewind_dry_run_and_apply_restore_worktree_only` | Wave 1；E4 writer/export、metadata-first list + safe-summary show、pagination、doctor repair、prune/rewrite and push force-with-lease are split across focused targets in `tests/INDEX.md` |
| AG-20 existing rewind guard | `command_test`：已接入 | `command::agent_checkpoint_test::agent_checkpoint_rewind_dry_run_and_apply_restore_worktree_only` | `tests/command/agent_checkpoint_test.rs` 已在 `tests/command/mod.rs` 中 re-export；用 `cargo test --test command_test agent_checkpoint_rewind` 验证 |
| AG-21 | `agent_transcript_intelligence_test`：已注册（2026-07-05，A6 落地；`agent_ai_suite` 模块） | `agent_transcript_intelligence_test::claude_codex_opencode_fixtures_extract_metadata_or_partial`; `agent_transcript_intelligence_test::token_usage_mapping_uses_e6_wire_keys`; `agent_transcript_intelligence_test::missing_optional_files_return_partial_not_panic`; `agent_transcript_intelligence_test::skill_events_project_for_claude_and_codex` | Wave 2；新增时同步 `tests/INDEX.md`；若拆 target，矩阵必须同步 |
| A6.5 本地三 Agent 采集 smoke（plan.md §0.3） | `agent_local_capture_smoke_test`：已注册（2026-07-05，A6.5 落地；`agent_ai_suite` 模块，driver 在 `tests/harness/agent_local_capture.rs`） | `agent_local_capture_smoke_test::local_capture_smoke_codex`; `agent_local_capture_smoke_test::local_capture_smoke_claude_code`; `agent_local_capture_smoke_test::local_capture_smoke_opencode` — 每个均 `#[ignore]` + `#[serial]` + `LIBRA_RUN_LOCAL_AGENTS=1` env-gate；harness 固化 plan.md §0.3.2~§0.3.6 全流程（preflight/只读登录检查/pinned `$LIBRA_BIN` sha256/hook install 断言/真实会话（进程组超时 kill）/Libra 侧 session/checkpoint/traces/doctor 断言/卸载 smoke/redacted evidence） | Wave local-only（`tests/INDEX.md` Wave 7）；CI 默认必须 skip；缺 binary/登录态时不发起付费会话、redacted 阻断原因落盘 summary.json，且（门控已显式开启时）测试以 BLOCKED panic 失败——blocked 与真实绿跑在退出码/通过数上机械可区分（2026-07-12 收敛，见 plan.md §0.3.6 失败分层）；不得以 fake fixture 替代 |
| AG-22 / E8 | `agent_review_workflow_test`：已注册（`agent_ai_suite` 模块） | `agent_review_workflow_test::fake_reviewers_cover_success_error_cancel_and_slow_output`; `agent_review_workflow_test::review_sink_is_not_blocked_by_high_frequency_reviewer`; `agent_review_workflow_test::review_read_only_emits_findings_manifest_and_manual_attach`; `agent_review_workflow_test::review_fix_bridge_admission`; `agent_review_workflow_test::review_fix_bridge_{approval_denied,sandbox_denied,tool_failure,success_patch}`; `agent_review_workflow_test::review_fix_returns_unsupported_until_bridge_ready`; `agent_review_workflow_test::cancel_releases_reviewer_processes_and_locks`; `agent_review_workflow_test::review_list_cli_paginates_with_keyset_cursor_envelope` | Wave 1；DF-03 锚定 token/controller admission，DF-09 锚定四类 controlled outcome；固定请求不含 external findings，不新建 mutation queue。无 runtime 的 mandatory fallback 仍是 `LBR-AGENT-010`。 |
| AG-23 / E8 | `agent_investigate_workflow_test`：已注册（`agent_ai_suite` 模块） | `agent_investigate_workflow_test::round_robin_reaches_quorum_and_max_turns`; `agent_investigate_workflow_test::stalled_cancelled_paused_and_continue_resume_are_pinned`; `agent_investigate_workflow_test::investigate_read_only_persists_state_and_findings_doc`; `agent_investigate_workflow_test::investigate_fix_bridge`; `agent_investigate_workflow_test::investigate_fix_returns_unavailable_without_runtime`; `agent_investigate_workflow_test::concurrent_same_run_id_fails_closed`; `agent_investigate_workflow_test::investigate_list_cli_paginates_with_keyset_cursor_envelope` | Wave 1；DF-04 锚定共享 controller/runtime helper、固定请求不含 run id/topic/findings、repair/no-patch 结果，以及 mandatory `LBR-AGENT-010` no-runtime fallback。 |
| AG-24a / A8.5 compliance | `agent_audit_log_test` + command slices：已注册 | `agent_audit_log_test::audit_log_rejects_update_and_delete_but_allows_insert_select`; `agent_audit_log_test::denied_access_is_recorded`; `agent_audit_log_test::retention_defaults_are_documented_values`; `command_test::allow_raw_gate`; `command_test::agent_clean_gc_drops_expired_all_scopes_and_keeps_audit_log`; `command_test::erase_session_local_removes_rows_and_preserves_audit_log`; `command_test::agent_erasure_local_tombstone`; `command_test::agent_clean_findings_retention_gc` | Wave 1/3；raw export audit, retention defaults, transcript/stderr/findings run-dir GC, and local erasure are implemented；**A0-09**：findings run-dir GC 已落地；**PD-04** 起对象化 findings blob 亦随过期 run 回收——仅回收无幸存 run manifest 引用、且 refs 不可达的 oid（内容寻址可能与历史中的普通 blob 撞 oid，删之即损坏仓库）；`object_index` 行无条件回收，`agent doctor` 可据 manifest 重建 |
| A0-10 cloud tombstone propagation / R2 deferral | `compat_agent_docs_contract` doc-guard + `agent_cloud_tombstone_test`（L3）：已注册 | `compat_agent_docs_contract::agent_doc_declares_cloud_tombstone_deferred`; `agent_cloud_tombstone_test::cloud_tombstone_propagates_for_agent_capture`（无 `test-live-cloud` + `LIBRA_D1_*` 时 skipped） | Wave 1/5；D1/R2 mirror、普通 checkpoint D1 prune fence/catalog 删除、session erasure tombstone 传播与 catalog 删除均已生效；`cloud restore` 双向 tombstone 优先（远端 + 本机 `agent_import_tombstone`），本地 erase 后 restore 不再复活 session；**仍 deferred 的只有 R2 物理删除**；doc-guard 钉住此真相不可漂移 |

AG-24a/AG-24 交付时必须逐行核对：没有 target、没有具体 test function、没有 `Cargo.toml` / `tests/INDEX.md` 注册、或验收命令未覆盖，均视为测试方案未闭环。

## 验收命令

只有触达 `src/internal/ai/observed_agents/*`、`src/command/agent/*`、external `libra-agent-*` RPC、agent checkpoint/export、review/investigate workflow、或 external-agent docs/tests 时才必跑。当前命令必须区分 deterministic targets 与 local-only ignored smoke：

```bash
# 当前已落地的兼容守卫（必须持续通过）
cargo test --test compat_suite compat_agent_docs_contract::
cargo test --test compat_suite compat_agent_run_non_exhaustive_guard::
cargo test --test compat_suite compat_agent_capability_matrix_pin::
cargo test --test compat_suite compat_agent_architecture_guard::
# 当前可运行的 agent command 聚合目标
cargo test --test command_test agent
cargo test --test command_test agent_checkpoint_rewind

# Agent capture / checkpoint / workflow targets
cargo test --lib observed_agents
cargo test --test agent_ai_suite agent_rpc_external_test::
cargo test --test agent_ai_suite agent_lifecycle_event_test::
cargo test --test agent_ai_suite agent_checkpoint_redaction_test::
cargo test --test agent_ai_suite agent_checkpoint_export_test::
cargo test --test agent_ai_suite agent_checkpoint_reader_test::
cargo test --test agent_ai_suite agent_doctor_repair_test::
cargo test --test agent_ai_suite agent_transcript_intelligence_test::
cargo test --test agent_ai_suite agent_review_workflow_test::
cargo test --test agent_ai_suite agent_investigate_workflow_test::
cargo test --test agent_ai_suite agent_audit_log_test::
# Agent 第一期本地硬门禁（真实 codex/claude/opencode，CI 默认 skip；见 plan.md §0.3/A6.5）
LIBRA_RUN_LOCAL_AGENTS=1 LIBRA_LOCAL_AGENT_SET=codex,claude-code,opencode cargo test --test agent_ai_suite agent_local_capture_smoke_test:: -- --ignored --test-threads=1

cargo test --test agent_ai_suite agent_review_workflow_test::
cargo test --test agent_ai_suite agent_investigate_workflow_test::
cargo test --test agent_ai_suite agent_audit_log_test::
rg -n "AgentReviewWorkflow|AgentInvestigateWorkflow|findings_doc|pending_turn|quorum|round-robin" src/internal/ai src/command docs/development/tracing/agent.md

# docs/source-of-truth drift
rg -n "claudecode|claude-code|libra-agent-|agent list|agent add|agent remove|LifecycleEvent|refs/libra/traces" docs/development docs/commands COMPATIBILITY.md tests/INDEX.md
! rg -n "\\]\\(\\.\\./agent\\.md\\)|\\]\\(\\.\\./web-only\\.md\\)|\\]\\(\\.\\./code-agent-runtime\\.md\\)" docs/development/tracing/agent.md docs/development/tracing/code.md docs/development/internal/code-agent-runtime.md

```

## Historical transcript import（DR-05 / M4）

`libra agent import` 是外部 capture 的历史回填入口，支持 Claude Code、
Codex 的 provider-root 文件，以及按显式 session id 调用受信 OpenCode
export bridge。selector 必须在 `--session`、`--path`、`--since`、`--all`
中四选一；batch discovery 默认 20、硬上限 100，并通过 `--cursor` 分页；每源
`min(agent.max_transcript_read_bytes, 16 MiB adapter hard cap)`、每批累计原始输入
64 MiB，整批还有 120 秒绝对 deadline；显式配置高于 hard cap 时必须诊断实际
有效值。累计预算按
held fd/export 实际读取字节计费（成功、malformed、unauthorized、oversized 候选
都计费；不信任打开前 metadata，授权后增长也计入）；若 child discovery 在返回可信
字节数前失败，则保守计入该 child 剩余的全部每源 allowance，避免失败重试绕过 batch
cap；deadline 在 discovery 前
开始，并贯穿 traversal/read/parse、分批 reservation、object construction 与 CAS，
超时会停止后续阶段并释放/abandon 当前 owner 的全部未提交 identity、coverage
reservation 与 marker；恢复事务自身失败时必须把 cleanup error 与 doctor 修复方向
链入原错误，禁止静默丢弃。事务 commit 不使用可取消的外层 timeout：每次 commit 前
立即检查 deadline，随后等待明确提交结果；最终 ref/catalog/claim/identity 已原子
提交时，即使结果返回时越过 deadline，也必须报告成功，不能伪报 partial。
discovery 的 helper 阶段与 held-fd 读取分别受同一绝对 deadline 的私有 helper
进程约束；不过命令进程仍会在 descriptor 交接前同步完成 source 分类、
canonicalize、安全打开与 rewind。因而 NFS/FUSE 等处的阻塞 provider filesystem
syscall 仍可突破命令总预算：该设置是 helper/deadline-aware 阶段的边界，而不是严格的
端到端 host deadline。要与 FD-only wire 及 timeout 后 autonomous replay 一起提供
后者，仍需 long-lived owner 或由 provider ABI 交付 pre-authorized descriptor。
checkpoint persistence 前先在 `metadata_kv(scope=agent_import_index_repair)` 取得
session 级耐久 barrier marker；value 固定携带 owner、generation、identity_id、
source identity、state 与 lease，活跃 lease 串行化跨进程 import，只有精确
owner/generation 可以变更或退役 marker。候选结束后不仅等待 background
`object_index` pending 归零，还比较当前 CLI 调用专属的 terminal-failure counter；
队列消息在 enqueue 时固定归属，超过 60 秒预算后才完成也不会污染下一次嵌入式调用。
超时或更新失败
会保留 repair-pending marker，并仅以精确 identity_id+fence_token 把该次 committed
identity 降为 partial；进程崩溃保留 active generation，lease 过期后的 takeover
必须先完成修复。下一次 replay 在允许 coverage no-op 前，先由绝对
deadline 可杀的私有 helper 前台遍历该 session 的 E4 manifest/tree；helper 先取得
SQLite writer slot，在同一事务复核 marker owner/generation、session ownership 与
erase tombstone，再按 writer 的 type/size 语义幂等修复完整 object set。该事务与
session erase 的 catalog/index 删除串行化，禁止 erase 后重新插入 cloud-eligible 行；
无法有界修复时 fail-closed 保留 marker，并提示 `libra agent doctor --repair`。
session erase 的最终 catalog 事务清理该 marker。
JSON/non-TTY 必须显式 `--yes`，且确认发生在 transcript 内容读取或 exporter
调用之前；TTY 提示固定包含 agent、当前仓库范围、候选数/上限、脱敏写入及
`agent push` 可能上传脱敏 traces 的风险。

文件授权沿用 `TranscriptSource` seam，但最终边界是 Unix 上逐 component 的
`openat(O_NOFOLLOW|O_NONBLOCK)` 和单次 held fd；provider root 自 `/` 起逐段
no-follow 打开并 pin，preparer 只消费该 fd，不重新按路径打开；根外路径、
symlink、FIFO 及缺少等价安全打开的平台 fail-closed。Claude batch discovery
在 consent 前通过 pinned no-follow project-directory fd 枚举并相对 fd 打开每个
source；Codex 的 year/month/day 与 rollout 文件也逐层相对 held fd 打开，绝不先
跟随嵌套目录 symlink。writer 只持久化
coverage-v1 typed allowlist projection，顺序
固定为 normalize → typed-field redact → digest → object/ref/catalog。原始 envelope、
unknown provider field、绝对 provider-home source path 不进入 syncable metadata；
verified repository `working_dir` 保留 ADR-DR-15 compatibility exception。

每个 source 由 `agent_import_identity` 管理 lease/fence/progress；每个 logical turn
仍由共享 `agent_coverage_claim`/`agent_coverage_revision` 管理跨 live/export/import
去重与 incomplete→complete 升级。identity、claim、catalog 与 ref CAS 在最终事务
共同验 fence；live/export 可递增 fence 抢占 `reserved_import`，import 不抢占 live。
revision 不写入 `parent_checkpoint_id`，也不改变结构仓库 parent。

complete-vs-different-complete 不再只有 claim 上的状态位：迁移 `2026071405` 增加
`agent_coverage_conflict`，以 claim 的
`(session_id, logical_turn_key, coverage_schema_version)` 为一对一外键，只保留首个
challenger。冲突事务在 claim 切到 `conflicted` 的同时，持久化 challenger 的 typed
canonical redacted payload、digest、source channel、observed_at 与确定性
`incoming_redaction_report_json`；raw envelope 和命中原文不得进入该表。后续冲突用
`ON CONFLICT DO NOTHING` 保留首证据。doctor 只输出哈希化 turn identity、incumbent
revision/digest 与 challenger digest/source/time/redaction 摘要，并保持
`manual_required`；repair 不自动选边。该表不建立独立保留期：session erase/final
claim prune 通过外键或显式 prune 同事务删除，dry-run 在回滚模拟中执行相同删除；
checkpoint history rebuild 将 claim 回退至更早存活 revision 时清除 stale conflict，
并恢复 `catalog_committed` 状态。down migration 若表非空必须 fail-closed，防止降级
静默丢弃冲突 provenance。

归属门要求 transcript 中恰有一个可 canonicalize 的 `cwd`，其 Libra storage 必须
等于当前仓库（同一 storage 的 sibling linked worktree 合法）；provider session id 必须由已授权 source 内容唯一证明，不能只信
文件名。复用 `(agent_kind, provider_session_id)` session 前再次核对 session id、
规范化 Libra storage/repository identity 与 source fingerprint；live session 即使从
仓库子目录启动也按 storage identity 正确复用。无明确终态证据时 session 保持
`active`，最后一轮强制为可升级 `incomplete`。`erase_session_local` 在 prune/delete 之前写
`agent_import_tombstone` 并 fence import/export/coverage owner；tombstone 以
`(agent_kind, provider_session_id)` 阻断导入，并保留无外键 `erased_session_id` 供
只读投影。创建/复用 session、claim reservation、import identity、export generation、
committed/subagent ref+catalog transaction 都检查该屏障。自动 discovery/import 不复活；
import 的 attempt marker 与 reservation/tombstone 检查同事务创建；live/export/
subagent 也在对象构造前原子校验 session/tombstone/coverage fence 并 fail-closed
创建 marker。即使 catalog 仍为空，erase 也会因 live marker fail-closed。
tombstone 拒绝最终 ref/catalog 事务后，writer 将本次新建 OID 写入不受普通 TTL
遗忘的 durable cleanup marker；只有在没有其它 live writer 且经全部仓库 GC roots 完成
诊断证明后才退役 ownership。`cleanup_pending` 表示 writer 已退出，因此不等待普通
TTL 即可由 `agent doctor --repair` 处理；同 session 的 durable ownership 未退役时，
erase 只会 fail-closed 拒绝，不会自行运行 drain。inline recovery 不 unlink 共享 loose object，也不删除
`object_index` 行（worktree index writer 不共享 SQLite lock）；物理回收交给仓库 GC 的
grace/locking 策略。每个可能新建的 OID 在真正写 loose object **之前**先作为 provisional
preclaim 持久化到 attempt marker；只有本 writer 的 no-clobber publish 成功，并在
后续事务中写入 `created_oids`，该 OID 才可被恢复清理删除。publish 后、确认前崩溃
选择安全泄漏，未确认 preclaim 只退役 marker、绝不删除对象。过期普通 marker 会由
显式 `agent doctor --repair`/GC 提升为恢复候选并做同一套可达性清理；正常
append、失败 finalizer 与 erase 不执行全仓库 drain。损坏 marker 必须校验 metadata target/key、
commit 和每个 OID，返回带 `libra agent doctor` 修复方向的错误，不得切片 panic；
doctor 直接报告损坏 marker 为 `manual_required`，并可对有效过期普通 marker 及任意
TTL 状态的 `cleanup_pending` marker 执行同一套全仓库 root 可达性 drain；过期普通
marker 被显式维护清理后，writer 的最终 ref/catalog
事务必须重新校验 marker fence，不能恢复后继续 CAS。loose object 先写共享私有目录
`objects/info/libra-tmp` 中的唯一临时文件，再用不覆盖
发布；已存在 final path 必须解压、校验 object hash/声明长度并逐字节匹配，不能把
崩溃留下的部分文件当作命中复用；后续写入每次最多检查私有目录 64 项并清理超过
24 小时且名称精确匹配 `.<40-or-64-lowercase-hex-oid>.tmp-<decimal-pid>-<uuid>` 的普通文件，
其它文件/目录保留。文件与目录 fsync 只在 `--sync-data`/`LIBRA_SYNC_DATA` 启用时执行。
marker schema v3 为每次注册加入随机 writer `generation`；对象 preclaim、写后
ownership 确认、最终 ref/catalog CAS 与成功/失败清理都精确比较 generation，禁止
过期 writer 把同 checkpoint ID 的 takeover marker 当成自己的 marker。
诊断性 reachability 的 GC roots 覆盖 refs、reflog、全部已注册
worktree index 与 sequencer/rebase 状态；先在 SQLite writer transaction 外快照、
遍历，再在最终 ownership 退役事务内复核 DB 与 filesystem roots，避免持锁完成长遍历。
通过有界 storage 读取覆盖
loose、pack 与 alternate，对每个对象设置 64 MiB load-cost 上限并复算 OID；全遍历
另受 250,000 个访问对象与 30 秒 deadline 约束，单次 storage read 也使用剩余
deadline；worktree registry/index 快照也在该总 deadline 下的可杀 helper 内完成，
以 no-follow/nonblocking 打开普通文件、从持有 descriptor 做 `limit + 1` 有界读取，
并只解析/校验这批精确字节，拒绝 FIFO/symlink、增长和路径 reopen 竞态；index 最多
256 个且总读取不超过 64 MiB。任一损坏、单对象超限或总量超限
都会保留 cleanup ownership 并 fail-closed 延后。
import provisional session 的清理由持久化 `import_provisional=true` 且零 checkpoint
决定，不依赖当前进程是否创建该行；lease takeover 会 fence 并清理旧普通 attempt
marker。live/export/subagent 在 marker 注册后的任一失败都必须运行 finalizer：释放
仍归属本 owner 的 claim/export job，并仅清普通 marker，保留 cleanup job；
只有 `--restore-erased --yes` 会在确认原 session catalog 已删除后，于同一事务追加
`restore_erased_import` audit 并移除本地 tombstone。D1/R2 mirror 的
session erasure tombstone/catalog 删除已随 plan-20260714 PD-03 落地，`cloud restore` 双向 tombstone 优先且不复活已擦除 session；仅 R2 payload 物理删除仍 deferred。普通 checkpoint D1 prune fence/catalog 删除亦已实现。

Machine negotiation：`agent list --json` 默认冻结 schema v1；显式
`--schema-version 2` 才增加 versioned `methods[]`（`transcript_discoverable`、
`importable`、`export_bridge`）。import batch schema v1 返回 `results`/`skipped`/
`partial_results`/`failures`/`next_cursor`，逐项状态为 `imported`/`noop`/`partial`/
`skipped`/`failed`；自动发现的跨仓库/已擦除候选进入脱敏 `skipped`，显式 selector
仍失败。`results` 仅计完整成功 selection，耐久
部分进度单列且不计入 `succeeded`。OpenCode 的 batch discovery 明确 unsupported，只有显式 session export
可 import。unsupported schema 是 exit 129/category `cli`。partial 非零退出并保留
`schema_version`、nullable `next_cursor` 与逐项脱敏 stable-code detail；若同一 session 的后续 turn 失败，已耐久提交的 turn
数量也作为 partial summary 返回。逐项 `skipped`/`failures` 的 `session_id` 是 provider
session id 的 `sha256:<12 hex>` 短哈希，绝不取自 source locator、digest 或 commitment。
discovery helper 只以封闭 reason enum 回报失败，由父进程渲染固定可操作消息；仅依赖 argv
的 selector（`--limit`、`--agent`、`--path`、session id 语法、OpenCode batch、`--since`）
在 spawn helper 前由父进程校验。retention prune 在同一事务删除/回退相关 coverage
revision/current claim，并清理 import checkpoint cursor，避免 dangling current pointer。
最终 coverage 消失后，对应终态、无 owner 的 `agent_import_identity` 必须物理删除；
`agent clean --gc` 也会收走零 checkpoint identity，不能重置为 `discovered` 导致复活。
dry-run 必须在回滚事务中模拟选定 checkpoint 的 coverage 删除，使
`import_identities_pruned` 与同参数真实 GC 精确一致且不产生持久变更。
`2026071402` down migration 只允许空表；存在任意 import recovery state 时必须拒绝
回滚，避免测试/开发 rollback 静默丢失恢复身份。已发布的 `2026071403` tombstone
migration 保持不变；`2026071404` 以 schema trigger 补上旧 binary 的 session/checkpoint
写入兼容屏障，其 down migration 在存在 tombstone 时拒绝移除屏障。

## 子代理磁盘内容归属（DR-06 / M5）

Claude capture 在 live `Stop`/`SessionEnd` 与历史 import 的父会话写入旁路扫描
`<project>/<provider-session>/subagents/*.jsonl`。项目根、session 目录和 subagents
目录逐 component 以 `O_NOFOLLOW` 打开；枚举期间持有目录 fd，每个 JSONL 再通过
`openat` 相对同一 fd 打开，任何 symlink/non-regular source 都 fail-closed。目录项数
最多 2,048，单次 live capture 最多接纳 16 个 child source，并让整组原始 child
bytes 共用 16 MiB hard cap 与调用方绝对 deadline。历史 import 不另开预算旁路：child
bytes 与父 transcript 共用 `agent.max_transcript_read_bytes` 配置上限和 64 MiB batch
累计原始输入上限，失败读取已经消耗的 bytes 仍计入预算；若 helper 无法返回可信计数，
则按剩余的全部每源 allowance 保守计费。安全打开后的 provider-root-relative
身份只用于构造固定长度的瞬态 preimage；父端在重新核验授权 root、storage binding、
capture scope 与 workspace fence 后，才以 repository key 和 subagent 专属 domain 产生
新 content 的耐久 key：`source/subagent-hmac-v2/<64-lower-hex>`。project slug、provider
session 目录名、文件名、绝对路径、basename-only 身份以及未经密钥保护的 SHA 都禁止进入
claim、revision、checkpoint metadata、trace 或 cloud mirror。

每个文件 normalize 为 typed Claude turn，逐字段 redaction 后只序列化 allowlist
projection。损坏 JSONL 行被跳过但将 source 标为 `partial` 并产生不含原文的 warning；
raw line/unknown field 不进入对象、digest 或 metadata。父 checkpoint 的 extraction 使用
实际 child bytes 扩展 `SubagentAwareExtractor`：modified-files 去重并集，child usage 只从
child transcript 加总。父 transcript 中出现 `Task` 不再把父 session 总量伪标为
`subagent_usage`；没有可归属 child source 时只标 partial/warning。

迁移 `2026071406` 引入三层关系：

- `agent_subagent_content_claim` 以
  `(parent_session_id, provider_kind, opaque_source_key, content_schema_version)`
  唯一；新写入的 `content_schema_version=2` 的 `opaque_source_key` 必须是上述
  repository-keyed V2 HMAC，不持久化本地 project slug/文件名；空或仅 metadata 的 child
  source 没有 normalized turn evidence，必须标成 `partial`；claim 保存单调
  `revision_cursor`、独立单调 `sync_revision`、current revision/leaf 与短 lease/fence
  reservation；
- `agent_subagent_content_revision` append-only 保存每个已提交 content revision；
  byte-identical 重复发现 no-op，内容变化只前推该 source，不写
  `agent_checkpoint.parent_checkpoint_id`，也不存在 checkpoint-global supersede；
- `agent_subagent_link` 把 content checkpoint 与可空 boundary checkpoint 分开保存。
  只有 provider 给出稳定 child/tool ID 且恰好匹配一个 boundary 时才 `resolved`；否则
  `unresolved`。boundary 后到时可只更新 association，不改 metadata/traces commit 或
  revision 历史。

`content_schema_version=1` 的 `source/sha256/...` claim、其 revision 和已经写出的
checkpoint/trace metadata 是旧版本的不可变兼容证据，不能通过更新复合主键或复制 revision
来“迁移”：revision 对 claim 有外键且 checkpoint ID 也必须保持唯一。新 capture 不会写
V1；发现同一 source 的 V1 claim 时会拒绝制造平行 V2 历史，并保留为 read-only
recovery/doctor 输入。若将来需要物理改写，必须另立带 DDL/data-migration、cloud 和
immutable-artifact 证明的计划，不能把它作为普通 capture 的副作用。
cloud 边界对升级仓库保持相容（plan-20260924 R85）：sync 与 restore 把 session 行的 legacy（未版本化或 V1）
import-ownership 字段投影省略、其它 metadata 原样；远端 catalog 尚未持有的 V1 claim/revision 及其 content
checkpoint 的 link 只留本地（checkpoint 照常镜像），每次成功 sync 输出一个固定
`cloud_sync.agent_capture.warning`；旧版本已镜像的 V1 行原样保留且仍可 restore。sync 失败只输出一个带固定
具体原因的 warning 并以 `LBR-CONFLICT-002`（`agent capture mirror failed: <reason>`）结束，restore 失败保持
`LBR-NET-002`（`agent capture restore failed: <reason>`）。云采集允许名单之外的本地 kind（`hermes`、Pi 及未知后续 kind）
是仅本地采集：sync 在凭据、D1、R2 之前以 `LBR-CONFLICT-002` 拒绝（`--force` 亦然），提示存在仅本地采集时持续拒绝、直到
后续版本提供该 kind 的完整云支持（plan-20260911 DEFER-PI-08），期间用用户选定的外部工具备份整个仓库（PI-05）。

content checkpoint、source revision/current leaf、link association 与 traces ref CAS 在
同一事务提交；tombstone、provider/session owner 与 reservation fence 均在最终事务复核。
对象产生后事务失败只允许留下不可达对象和 `cleanup_pending` marker；catalog/revision/
current leaf/ref 不得部分可见。prune 可回退 current leaf，但必须递增 claim
`sync_revision`，且不得回退 `revision_cursor` 或复用修订号。down migration 在存在
revision high-water、reservation 或已推进 session generation 时拒绝回滚。session erase
通过外键级联 claim/revision/link；doctor 对 current
`unresolved_subagent_link` 报 `manual_required`，不猜测、不自动修复。
cloud sync/restore 按 session → checkpoint → revision → link → claim 顺序镜像这三张
companion 表（claim 最后发布，确保其全部依赖已存在）；claim 的 transient
owner/lease/attempt 不上传，restore 只恢复 idle claim，
但保留空 current leaf 的 `revision_cursor` high-water。session、checkpoint、claim 与 link
使用独立的单调 `sync_revision`，不再把本地 wall clock 当作冲突代次；source revision
保持 immutable。prune 重建或已验证 doctor repair 时只允许在 checkpoint 其它 identity 字段
不变的前提下推进 `tree_oid`/`metadata_blob_oid`/`traces_commit` 和 checkpoint generation；旧 clone 不能写回
重建前的行。同一 generation 或 immutable identity 内容分歧时 restore 整体回滚。远端
`agent_capture_generation` manifest 以
`publishing`/`complete` 状态和 writer token 把五类批次 fenced 为一个可恢复发布：中断后
下次 sync 可 takeover，restore 只接受前后两次读取均为同一 complete generation 的快照。
manifest 绑定 fenced traces head、object-index catalog generation 与 checkpoint 可达
object-index 投影的 canonical digest/count；capture 阶段对所需 OID 做有界查询，不扫描/下载
无关的大仓库历史。普通 checkpoint retention 在本地 prune 事务写耐久 tombstone，sync 先发布
fence 再删除远端 checkpoint/revision/link，D1 拒绝旧 clone 重建该 identity；session erase 不写
该 fence。restore 在下载对象或应用通用 refs metadata 前，用稳定的 completed generation 检查普通
prune tombstone；通用 metadata 跳过 generation-fenced traces ref。远端 completed 代次仍含已在
本地普通裁剪的 checkpoint 时 fail-closed 并要求先 sync，不复活其对象、ref、catalog 或 companion。
若 deferred erase 使 D1 留有本地缺失且无 fence 的 checkpoint，sync 在开始新
generation 前失败并保留上一 completed 快照。当前客户端只读写 v2 远端 session/checkpoint 表，首次把 legacy session/checkpoint
以 generation 0 收养，清理旧版 best-effort mirror 留下的无 session checkpoint orphan，
再安装 trigger 拒绝旧版无 fence 写入。显式恢复本地已擦除 identity 时，持久化的 capture
incarnation 会让 session generation 严格前进，并为新 child source 派生新的 opaque namespace，
避免复用 D1 保留的旧 revision key；这不等同于删除远端旧 capture。restore 在五类 capture catalog
表和 fenced object-index 投影之间共享 100,000 行聚合预算；完整 object-index 分页使用 keyset cursor，
并在前后校验 trigger 维护的 catalog generation，变化时最多重试三次。
sync 在完成 manifest 前对已有 R2 payload 重算内容 hash；缺失或损坏对象由已验证本地对象覆盖并回读。
restore 在同一 manifest fence 内读取 object index，已有本地对象须
解码并重算 hash，损坏对象会从 R2 原子重下；完整 traces 链和全部 checkpoint tree/blob
验证通过前不得写入 catalog。检测到代次变化最多重试三次。每次 D1 请求最多 30 秒，agent-capture sync/restore 总计
最多 120 秒；发布完成前还会复读全部远端关系并验证 session 依赖、revision/current/link
一致性，以及每个 checkpoint 的 ref 路径和全部可达对象都已上传。旧版没有 manifest 且
存在 capture 行的远端备份须先由当前客户端执行一次 `libra cloud sync` 才能 restore；
没有 capture 行的旧备份按纯 Git 备份跳过该层。restore 只读探测远端 schema，不安装
legacy writer barrier、不执行 generation-0 adoption。任一 companion 行
上传/恢复失败均进入显式失败计数并使 agent-capture mirror 步骤失败；machine JSON 模式
不会先输出成功 envelope 再返回失败。

## 捕获数据只读图（DR-07 / M6）

`libra --json agent graph <session>` 已落地为 capture 表之上的只读投影，与顶层
`libra graph --json <thread-uuid>` 的 orchestrator thread 投影严格分离；不 import
`ProjectionResolver`、`ThreadBundle`、`ai_index_*`，也不合成 `thread_id`。**W5-08 起
interactive ratatui 双 pane TUI 入口已删除**：裸 `libra agent graph <session>` 在解析
session 与 resolve repo 之前即以 usage error + 迁移 hint 稳定拒绝（`cli.rs::command_preflight`
对非结构化 graph 调用跳过仓库预检）；全局 `--json` 与 `--machine` 是唯一输出路径，
schema v1 冻结不变。`--repo` 在 root command preflight 阶段决定目标 storage（结构化调用），
因此可从仓库外安全查看另一仓库。

读取列采用固定 allowlist：session 只读 id/kind/state/time，checkpoint 只读结构
`checkpoint_id` 与 `created_at`，coverage 只读 logical key/schema/completeness/revision/checkpoint/channel/time，
subagent 只读 link state 与结构外键，tombstone 只读 `erased_session_id`。禁止读取
`working_dir`、`metadata_json`、description、redaction report、coverage digest、对象 OID
内容或 transcript blob。整个查询在一致的 SQLite 只读事务中完成，不取得 lease，不调用
discovery/import/export，不写 ref/object/catalog/claim/tombstone。

JSON v1 固定为 `{schema_version,state,session,turns,subagents}`。indexed turn 按
`logical_turn_key`/coverage schema 排序，ordinal 为返回数组中的零基派生序号；revision 历史
append-only 展示。共享 whole-transcript checkpoint 可同时支撑多个 turn，任何单 turn 升级
都不会隐藏它。没有已提交 coverage revision 的旧 session 以 `unindexed` checkpoint
chronology 呈现，不回填。subagent content 节点原样显示 `resolved`/`unresolved`。命中本地
tombstone 时返回 `erased` 空图且不重建 session；session 与 tombstone 均不存在时返回
`LBR-AGENT-021`。机器 schema、隐私列白名单、共享 checkpoint、legacy、erased、`--repo`
preflight 与运行前后 capture/import/export 表零变化均由 `agent_graph_test` 钉死。

## 常见陷阱与纠偏

| 陷阱 | 风险 | 纠偏 |
|---|---|---|
| 把 observed external agent 当成内部受控 AgentRuntime | review/investigate fix 绕过 approval/sandbox/tool gate，产生不可审计 mutation | observed agent 只提供 transcript、hook event、findings、manual attach/provenance；fix/mutation 必须桥接回内部 AgentRuntime |
| 默认读取或展示完整 transcript | 接近 50 MiB 的真实 transcript 造成延迟/OOM，并泄露 prompt、stdout、owner email | list 与 session/Web summary 默认只读 metadata/content hash；`checkpoint show` 只读 catalog 安全摘要；body 只在显式 detail 路径读取，按 chunk/stream 处理并 redaction |
| 把 registered、hook-installable、launchable 混成一个状态 | 用户看到非首批 agent 或 HookProvider 未落地的 Codex/OpenCode 就误以为可 `add` 或可自动 spawn reviewer | capability matrix 单独声明 `supported`、`support_wave`、`registered`、`transcript_readable`、`hook_installable`、`launchable_review`、`launchable_investigate`；非首批路径返回 actionable unsupported 或 manual attach fallback |
| external binary 能力未声明就被调用 | 恶意或旧版本 `libra-agent-*` 可触发未验证方法、挂起或写入错误数据 | AG-16/AG-18 要求 declared caps + protocol version + settings gate + timeout/IO cap；未声明 fail closed |
| unknown agent kind 直接写 DB enum | Pi/Vogon/custom external 导入失败或破坏 `agent_session.agent_kind` CHECK | unknown/quarantine policy，不强插 DB enum |
| 把外部二进制 stderr 当作普通终端输出 | token、路径、prompt 片段或内部错误绕过 JSON/redaction/quiet 契约直接泄露 | AG-18 v2 捕获 stderr，统一 cap/redact 后进入诊断摘要；默认不继承 child stderr |
| checkpoint 写入成功消息早于 ref/DB/object_index 收敛 | 用户看到“已保存”，但 cloud restore、doctor 或后续 show 找不到对象/DB 行 | AG-20 必须有 crash recovery matrix 和 doctor repair；任何 ref/DB/object_index 缺口不得返回成功 |
| prune 与 checkpoint writer 并发 | 窗口 A：ref CAS 前 loose object 被 prune 删除；窗口 B：ref 已提升但 DB 行未 INSERT，catalog-driven prune 重建 ref 时把已可达 checkpoint 抹掉 | AG-20 的 writer lease/临时保护 ref/in-progress marker 须覆盖到 **DB INSERT 完成**，或 prune 重建前比对 ref 可达集与 catalog 后 fail-closed；并发测试拆 A/B 两用例 |
| 外部二进制 spawn 不 `env_clear` | child 继承父进程全部 env，恶意/旧版 `libra-agent-*` 直接读取 `*_API_KEY`/`LIBRA_STORAGE_*`/`LIBRA_D1_*` 等凭证（当前 `rpc.rs` 无 `env_clear`） | AG-18 spawn 前 `env_clear()` + 仅注入显式 allowlist；回归测试用会回显 env 的 fake binary 断言拿不到任何 secret |
| 外部二进制冒用内置 slug | PATH 上的 `libra-agent-claude-code`/`libra-agent-codex`/`libra-agent-opencode` 被注册为内置身份，对用户/JSON 呈现为可信内置 agent（仿冒） | discovery 对 slug ∈ 第一批 supported roster / built-in `AgentKind` 的外部二进制 skip-and-log；external agent JSON 带 `external_binary:true`+绝对路径；回归测试钉死 |
| 把 redaction-before-persist 当作已生效不变量 | `RedactedSink` **trait**（`redaction.rs:219`）仍是 Phase-1 placeholder（未接生产路径） | G4 已把 checkpoint writer 入口（`CheckpointCommitParams` 四 blob 入参）改为只收 `RedactedBytes` newtype，类型层面挡 `&[u8]`；uploader 依赖 writer 保证；未来新增独立持久化 sink 仍须保持类型/测试门禁，不得绕过 redaction |
| 发布 public JSON 但没有 schema/version | 后续字段重命名或删除破坏脚本、Web UI 和外部 binary | 所有 `--json`、RPC `info`、checkpoint export、review/investigate state 都带 schema/protocol version 和 snapshot/schema pin test |
| 没有 retention/GC/raw export 规则 | redacted 或 raw transcript、prompt/context、review findings 在本地或 cloud-enabled 部署中无限期保留，难以满足隐私删除要求 | AG-24a 必须实现 retention（transcript/stderr/findings 三窗口）、GC、本地删除一致性、raw 访问授权（`--allow-raw`）和 append-only audit；AG-24 再同步用户文档、已落地的 session tombstone 传播 / restore tombstone-first 边界，以及仅 R2 payload 物理删除仍 deferred 的 release notes |
| 把完整内部 AgentRuntime / Web-only 迁移当作 `libra agent` 外部捕获前置 | AG-16~AG-21 被错误阻塞，或实现者把外部捕获能力塞进内部 Code UI runtime | 按前置依赖决策矩阵执行：外部捕获/read-only review 可独立推进；只有 mutating fix/action 依赖内部 AgentRuntime serialized fix bridge |
| 把 AG-13 `dispatch_batch` 当作 review/investigate 的 multi-agent fan-out 机制 | reviewer 是外部 agent 进程（Claude Code/Codex/OpenCode），fan-out 依赖 AG-18 external RPC spawn；`dispatch_batch` 是内部 `SubAgentDispatcher` 方法，服务内部 sub-agent，两者是不同机制；误用会导致 review 无法启动外部 reviewer 或被迫先实现不相关的内部 batch dispatch | AG-22/AG-23 read-only 依赖 AG-18 external RPC spawn + AG-16/AG-21，不依赖 AG-13 `dispatch_batch`；`materialize_isolated_workspace` 可复用作 reviewer worktree 隔离，但须显式抽取 |

## 还未实现的功能

> **2026-07-08 A0-01 现状复核**：对下表逐项做了源码核对（10 路并行调查，回指 `file:line` 锚点），确认本表**据实、无超前声明**。复核结论的任务状态表（哪些是 `继续实现`、哪些是 `文档守卫`）记录在 [`docs/development/plan/plan-20260708.md`](../plan/plan-20260708.md) 的「A0-01 现状复核结果」小节：真实实现项为 A0-02/03/04/06/07/08/09，文档守卫项为 A0-05/10/11。任一表项状态变化时，两处必须同步刷新。进度：**A0-02 已实现**（subagent 边界物化独立 `scope='subagent'` checkpoint）；**A0-03 已实现**（`LBR-AGENT-008` hook envelope 校验 + `LBR-AGENT-009` checkpoint store 不一致 runtime emit）；**A0-04 已实现**（`internal::ai::run_admission` 跨进程 run-level 并发/队列强制 + `LBR-AGENT-014`）；**A0-05 已实现**（DF-03/DF-09/DF-04 让 `review --fix` 与 `investigate fix` 复用同一受控 runtime helper；固定请求不转发 external findings/run 内容；无 runtime 的 `LBR-AGENT-010` 与 untrusted seed 的 `LBR-AGENT-011` 仍 fail closed）；**A0-06 已实现**（findings 对象化 `findings_oid` + `review/investigate attach` manual_attach 命令面 + doctor `missing_findings_object` 修复；scoped review 已由 plan-20260714 PD-02 落地）；**A0-07/08/09 已实现**（skill 投影/registry、external RPC trusted_dirs+env_allowlist_extra+`rpc trust --dir`、findings retention run-dir GC）；**A0-10 已实现（session tombstone 传播随 plan-20260714 PD-03 落地；R2 物理删除仍 deferred）**：三重守卫（`compat_agent_docs_contract::agent_doc_declares_cloud_tombstone_deferred` + `command_test::agent_erasure_local_tombstone` + L3 `agent_cloud_tombstone_test`）随实现翻转钉新事实，见下表「数据模型」行；**A0-11 文档守卫已收口**（本表「还未实现的功能」的 5 项 deferred parity 决策——`agent add/remove --local-dev/--force`、provider-specific transcript compaction/reassemble trait、optional capability traits、external RPC method family beyond v2 info/capability gate、非首批 supported roster——已从本表传播到 [`docs/commands/agent.md`](../../commands/agent.md) 的「Deferred parity (non-goals)」、[`docs/development/commands/agent.md`](../commands/agent.md) 的「Deferred / Non-goal parity」与 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md) 的 `agent` 行；非首批 roster 由 `command_test::agent_roster_surface` + `compat_agent_capability_matrix_pin` 钉住）。

> **2026-08-25 DF-04 状态更正**：上述 A0-05 的历史性“二者均 unsupported”描述已被
> `review --fix` / `investigate fix` 的受控执行 bridge 取代：两者只向活跃、获授权的
> Code runtime 提交各自的固定请求，并逐项转发用户对既有 plan、approval、sandbox、
> network 与 ACL gate 的明确决定。investigation 的 run id/topic/stances/findings/
> attachments 均不进入 mutating runtime；无 runtime 时两者仍返回 `LBR-AGENT-010`。

| 类别 | 未完成项 | 当前处理 | 参考来源 / 卡 |
|---|---|---|---|
| 兼容矩阵说明 | Libra 外部代理捕获扩展, 不是 Git 命令 | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 | libra 当前实现 |
| Agent 迁移约束 | claudecode 硬删除已完成；`src/internal/ai/claudecode/` 不存在，不能重新作为活跃 provider 规划。 | 该约束必须保留，避免旧 provider 路径被重新规划为活跃实现。`src/cli.rs` 对 `--provider claudecode` 返回移除错误。 | libra 当前实现 |
| Agent 迁移约束 | `diagnostics_redaction_test` 仍是 diagnostics 字段脱敏的回归测试。 | 该约束必须保留，避免旧 provider 路径被重新规划为活跃实现。 | libra 当前实现 |
| 命令面 | `--local-dev` / `--force` for `agent add/remove` | `list` / `add` / `remove` 已落地并保持 canonical `status` / `enable` / `disable`；`--local-dev` / `--force` 未公开，且不得出现在用户示例中。若未来实现，必须同时挂在 canonical 与 alias 上。 | entire `agent_group.go` / AG-17 deferred parity |
| 命令面 | 按 agent 动态注册的顶层 `libra hooks <agent> <verb>` | 当前可用面是隐藏 `libra agent hooks <provider> <verb>` 与 legacy `libra hooks <provider> <verb>`，已满足已安装 provider hook 调用；dynamic top-level `libra hooks <agent>` 不作为 Gate 8 public surface。 | entire `hook_registry.go` / deferred public-surface decision |
| 能力模型 | provider-specific `ProtectedFilesProvider`、`TranscriptCompactor`、`HookResponseWriter`、`RestoredSessionPathResolver` 等 optional parity traits | E1 `DeclaredAgentCaps`、capability-gated helper、TranscriptAnalyzer/PromptExtractor/TokenCalculator/ModelExtractor/SubagentAwareExtractor/SkillEventExtractor 已落地；剩余 optional traits 暂无 public behavior。 | entire `agent/agent.go`,`capabilities.go` / future parity |
| Transcript | provider-specific transcript compaction/reassemble trait | AG-20 writer 已按 manifest-relative chunks 支持大 transcript 分片，AG-21 已覆盖 Claude/Codex/OpenCode fixture、token/model/skill/subagent 提取；provider-specific compaction/reassemble trait 仍是后续 parity。 | entire `agent/chunking.go` / future parity |
| Checkpoint | condensation / shadow branch / entire per-session sidecar writer | E4-libra writer/export、metadata-first list + safe-summary show、legacy-v1 reader、doctor repair、prune/rewrite、push force-with-lease 已落地；writer 不输出 entire `context.md` / `prompt.txt` / `full.jsonl` sidecar 形态，按 E4-libra manifest 设计保留差异。 | entire `checkpoint/`,`strategy/` / deliberate difference + future parity |
| 外部插件 | external RPC 扩展 method family beyond current v2 info/capability gate | AG-18 `info`/protocol version/settings gate/provenance/`env_clear`+allowlist/stderr capture/redaction/内置 slug 防护已落地；未声明能力继续 fail-closed。 | entire `agent/external/` / future external protocol extension |
| 多 Agent | findings-driven mutating fix | DF-09/DF-04 已让 `review --fix` 与 `investigate fix` 通过 active Code control session 进入同一串行 AgentRuntime：各自固定请求均不转发 external findings，用户决定逐项经过既有 plan/approval/sandbox/network/ACL gate，patch/repair 结局按 runtime projection 如实返回。无 session/无授权仍为 `LBR-AGENT-010`，untrusted seed 为 `LBR-AGENT-011`。未来若允许 findings 驱动 mutation，必须另立安全设计。 | `runtime::fix_bridge` + `runtime::fix_execution` / DF-09 / DF-04 |
| Skill | 物化 `ai_index_skill_event` 表（可选升级） | **A0-07 已落地** searchable projection + registry：`SkillEventProjection`（`observed_agents/skill_projection.rs`，ingest/dedup/search by skill/provider/session/RFC3339 time，`SKILL_PROJECTION_SCHEMA_VERSION=1`）、公开 `skill_registry_for(kind)` + `discover_skills(kind)`（SkillDiscoverer 面）、`libra agent skill search/list/registry` 命令（读时投影 over checkpoint metadata，keyset 分页 JSON）。**有意保留 deferred**：读时投影而非物化 `ai_index_skill_event` 表（skill events 已存于不可变 checkpoint metadata blob；schema 已版本化，busy repo 可后续无损升级）。 | future: `ai_index_skill_event` 物化 |
| Agent 覆盖 | 非首批 supported roster 扩展 | 第一批 `claude-code` / `codex` / `opencode` 已 supported + hook-installable + launchable read-only review/investigate；`grok`/`hermes`/`pi` 为第一批之外的 supported + hook-installable（本地采集，非 review/investigate 启动器）；Gemini/Cursor/Copilot/FactoryAI 仍 unsupported/not launchable。 | 本文第一批支持项目 / future roster expansion |
| 架构测试 | 新 provider 增量守卫 | `compat_agent_architecture_guard` / `compat_agent_capability_matrix_pin` 已落地；新增 provider 时继续同步 SQL CHECK、registry、docs 和 tests/INDEX。 | entire `agent/architecture_test.go` / ongoing guard |
| 测试装配 | 无当前 AG target 孤儿 | `tests/command/agent_checkpoint_test.rs` 已接入 `command_test`，AG-19/20/22/23/24a top-level targets 已在 `tests/INDEX.md` 登记。 | 漂移修正 / AG-20 |
| 数据模型 | cloud mirror tombstone propagation for agent capture data | D1/R2 agent capture mirror **已实现并默认生效**：`libra cloud sync` 每次把 `agent_session`/`agent_checkpoint` upsert 到 D1，`libra cloud restore` 经 `restore_agent_capture_from_d1` 读回；普通 checkpoint retention 传播 D1 prune tombstone 并删除远端 capture catalog 行。**session erasure tombstone 传播已随 plan-20260714 PD-03 落地**：`erase_session_local` 写的 `agent_import_tombstone` 由 `libra cloud sync` 经 `sync_agent_import_tombstones_batch` 发布到 D1（generation fence 门控 UPSERT，`erased_at` 取 MAX 幂等）并在同 fence 内级联删除该 session 的 mirror 行（claim→revision→link→checkpoint→session）；`libra cloud restore` tombstone 优先——擦除的 session 绝不回灌，且经 `persist_local_import_tombstones` 把 fence 落回本机；旧远端无 tombstone 表时 restore 保持只读容忍。**仍 deferred 的仅剩 R2 物理删除**（payload 在 durable tier 物理存在）。**A0-10 守卫已随实现翻转**：`compat_agent_docs_contract::agent_doc_declares_cloud_tombstone_deferred` 钉住「session tombstone 传播已生效 + R2 物理删除 deferred」新事实；`command_test::agent_erasure_local_tombstone` 断言本地 tombstone 携带传播所需字段且幂等；L3 `agent_cloud_tombstone_test` 在真实 D1 上证明发布后 mirror 行被移除、restore 目录携带 tombstone 且重复发布幂等。 | AG-24a / M4 local barrier + PD-03 cloud tombstone |
| 多 Agent | `review/investigate --checkpoint <id>` scoped review（review 目标物化） | **A0-06 已实现** findings 对象化 + manual attach：`findings_oid` 在 finalize 写入内容寻址 blob（`agent_findings` object_index tag，doctor 可修复），`review/investigate attach <run_id> <file>` 命令面把外部文件脱敏后对象化并记入 `manual_attach`。**scoped review 已实现（plan-20260714 PD-02）**：`review --checkpoint <id>` / `investigate start --checkpoint <id>` 把 checkpoint 的整个 inner tree（metadata/manifest/transcript）以只读文件物化到 `<run_dir>/checkpoint-input/`（`internal::ai::checkpoint_input`，单文件 64 MiB / 总量 256 MiB、路径消毒），并把该目录作为 reviewer/investigator 的**全部** workspace——不物化任何 worktree 快照、不伪装 worktree diff；scoped prompt 声明内容为捕获 transcript（不可信数据）。命令层 `resolve_checkpoint_input_spec` 在创建任何 run 之前 fail-closed 验证（id 不存在/树非法/blob 不在本地对象库 → 无 run 残留）；investigate 把 spec 持久化进 `state.json`（`checkpoint_input`），`continue` 恢复只会重物化同一 checkpoint；物化产物位于 run 目录内，与 run 共享 retention（`clean` 一并移除）与 orphan release（`workspace_root`），doctor 无新增孤儿类别。守卫：`agent_review_workflow_test::review_checkpoint_scoped`、`agent_investigate_workflow_test::investigate_checkpoint_scoped`。 | E8-libra / A0-06 + PD-02 scoped-review materialization |
| 外部插件安全 | （已实现）未来可选：per-agent env 透传粒度 | **A0-08 已实现**：`agent.external_agents.trusted_dirs`（默认 `["~/.libra/agents"]`，JSON 数组存 config_kv）+ `libra agent rpc trust --dir <path>`（canonicalize + 目录本身非 world-writable + 追加 allowlist）；`record_trust`/`revalidate_trust` 强制二进制 canonical path 必须在受信目录下（否则 `LBR-AGENT-005`）。`agent.external_agents.env_allowlist_extra`：额外 exact-name env 透传，`env_name_is_forbidden` 硬拒绝 wildcard 及 `*_API_KEY`/`*_TOKEN`/`*_SECRET`/`*_PASSWORD`/`LIBRA_STORAGE_*`/`LIBRA_D1_*`（spawn 处二次校验）。 | 落地执行补充规格 §2 |
| 合规实现 | 仓库级 object GC（可达性分析后回收对象化 findings blob） | **A0-09 已实现** findings-GC run-state 部分：`clean --gc` 现同时处理 transcript / stderr / findings 三窗口。`gc_expired_findings_runs`（clean.rs）按 `agent.retention.findings_days`（默认 90）删除**过期 terminal** review/investigate run 目录（`.libra/sessions/agent-runs/<run_id>/`，含 findings.md/manifest/state/reviewer 日志）；non-terminal / 未到期 / 时间戳不可解析 fail-safe 跳过；`agent_audit_log` 绝不纳入。新增 `--dry-run` 预览。**有意 deferred**：对象化 findings blob 与其 `object_index` 行是内容寻址、可能与 branch/index/reflog 可达对象共享，per-run retention 不删除；安全回收须仓库级可达性分析（future `libra gc`）。 | AG-24a / A0-09 |

## 合规、保留期、删除权与审计策略详细规格

> 本节把「强制补强项 #7」中的合规要求转化为可执行规格，供 AG-24a 实现与 AG-24 用户文档引用。

### 保留期与 GC

| 数据类别 | 默认保留期 | 可配置 | GC 触发条件 | 清理动作 |
|---|---|---|---|---|
| stopped-session checkpoint transcript/prompt/context | 90 天 | settings 可覆盖（`agent.retention.transcript_days`） | 每日 GC 或 `libra agent clean --gc` | 删除对象 + `object_index` + DB 行 + 重写 `refs/libra/traces` |
| active-session 事件 JSONL | 至 session end + 90 天 | — | session 显式 stop/timeout | 同上 |
| review/investigate findings 与 run state | 90 天 | settings 可覆盖（`agent.retention.findings_days`） | GC（`clean --gc` 或 review/investigate clean） | 删除 run 目录 `.libra/sessions/agent-runs/<run_id>/`（含 findings.md/manifest/state/reviewer 日志）。对象化 findings blob 与 `object_index` 行是**内容寻址**、可能与 branch/index/reflog 可达对象共享，per-run retention **不删除**；安全回收须仓库级可达性分析（future `libra gc`） |
| stderr / redaction report | 30 天 | settings 可覆盖（`agent.retention.stderr_days`） | GC | 删除诊断 blob，保留聚合计数 |
| audit log（raw 读取/export） | 1 年 | 运维设置 | 到期归档/删除（走「Audit log 规格」的合规审批整表流转，**非** AG-24a 常规 GC 交付项） | 按合规策略处理；与 append-only 约束不冲突——常规 GC/`clean --all` 永不触碰 |

### 删除权（erasure）一致性矩阵

| 操作 | 本地 | `object_index` | D1 | R2 / cloud | 注意 |
|---|---|---|---|---|---|
| 普通 retention/prune 删除单个 checkpoint | 重写 `refs/libra/traces` 剔除该 checkpoint | 删除该 checkpoint 的本地 `object_index` 行 | **已实现**：同步耐久 prune tombstone，并删除远端 checkpoint/revision/link/claim leaf；旧 clone 不能重建该 identity | **deferred**：D1 全局 object-index 行与 R2 payload 的物理删除 | 完成新 generation 后 restore 不会复活该 checkpoint；远端内容寻址 payload 仍等待仓库级安全 GC |
| 删除整个 session | 同上 + 删 `agent_session` + 删 session 目录 | 删相关 OIDs | **已实现（PD-03）**：`cloud sync` 发布 `agent_import_tombstone` 到 D1 并在同 generation fence 内级联删除该 session 的 mirror 行（claim→revision→link→checkpoint→session）；usage 行仍无 mirror | **deferred**：R2 payload 物理删除 | 本地 erasure 立即一致；D1 mirror 行随下一次 sync 删除，`cloud restore` tombstone 优先且把 fence 落回本机——擦除的 session 不再回灌；R2 payload 物理存在直至 R2 删除落地 |
| raw export（`--allow-raw`） | 写出到用户指定路径 | 不改动 | 写 audit 记录 | 不改动 | 必须记录 who/when/which checkpoint/scope |
| **audit log 删除** | **不允许单行删除** | — | — | — | **追加写、不可逆**：audit log 是 append-only，删除整表/整文件须走合规审批流程 |

### Audit log 规格

| 字段 | 类型 | 说明 |
|---|---|---|
| `audit_id` | UUID | 主键，生成时分配 |
| `timestamp` | UTC ISO 8601 | 记录时间 |
| `user_id` / `user_name` | TEXT | 执行用户标识。**实现现状（2026-07-08）**：仅从 `GIT_COMMITTER_*` / `GIT_AUTHOR_*` / `EMAIL` / `LIBRA_COMMITTER_*` 环境变量解析（`command/agent/checkpoint.rs`），**当前不回退 repo config `user.name`/`user.email`**；无相关 env 时记为 NULL。仅靠 `libra config` 配置身份、未导出 committer env 的仓库会记录空 actor（后续可补 config 回退切片）。 |
| `action` | TEXT | `raw_export` 或等价枚举值 |
| `checkpoint_id` | TEXT | 被读取的 checkpoint |
| `scope` | TEXT | 读取范围（`transcript`, `prompt`, `context`, `stderr`, `full`） |
| `export_path` | TEXT | 写出路径（若有） |
| `justification` | TEXT | 授权理由（由用户或审批者填写） |

- audit 表（暂定名 `agent_audit_log`）必须是 append-only：不允许 `UPDATE` 或 `DELETE`，仅允许 `INSERT` 和 `SELECT`。删除整表（`DROP TABLE` / `DELETE FROM`）须走合规审批流程，非常规 GC。
- 保留期 1 年（见保留期表），到期前不允许 truncate 或 single-row delete。到期归档后可选择迁移到合规存储或删除。
- `agent_audit_log` 不受 `libra agent clean --all` 或 GC 影响。

### Redaction report 字段（schema 化）

```json
{
  "schema_version": 1,
  "checkpoint_id": "...",
  "session_id": "...",
  "rules_hit": {"email": 2, "path": 5, "token": 1},
  "size_cap_triggered": false,
  "fail_closed": false,
  "provenance": "hook|rpc|extractor",
  "generated_at": "2026-06-17T08:23:16Z"
}
```

**注意**：report 不得包含任何原文或反推原文的信息。

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](../commands/_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。
- entireio/cli 对齐的具体执行步骤、wire 契约（E1–E10）、任务卡（AG-16~AG-24a）与验收命令以本文作为 `libra agent` public surface 的事实源；[`docs/development/internal/code-agent-runtime.md`](../internal/code-agent-runtime.md) 只保留内部 AgentRuntime/Web-only 迁移、MCP/control-plane 边界与 Gate 8 总览追踪。本文与该计划任一处变更，另一处的边界说明与差距映射都要同步刷新。
- **跨文档同步**：修改涉及 "subagent" 语义、checkpoint scope 或 schema 时，同步检查/更新 `Cargo.toml` `subagent-scaffold` 特性注释（该注释引用本文档 "Step 2 audit closure"）。内部 CEX-S2-10 scaffold（`internal/ai/agent/*` 等）与本文档的外部捕获 subagent lifecycle 事件是不同层；混淆会导致特性 gate 与实现边界错位。

## 术语表与缩略语

| 术语 | 含义 |
|---|---|
| `libra agent` | Libra 的外部 Agent 捕获命令面（本文主体）。它负责管理外部 Agent 集成、hook 安装、session/checkpoint 捕获、诊断、清理和导出，不负责直接执行会修改工作区的 AI 任务。 |
| `libra code` | Libra 内部受控 AgentRuntime / Web Code UI 主线。涉及 tool approval、sandbox、serialized mutating queue 和内部运行时状态；与 `libra agent` 捕获外部 Agent 产物是两条边界不同的系统。 |
| observed external agent / 外部 Agent | 被 Libra 观测和捕获的外部工具进程，例如 Claude Code、Codex、OpenCode。它们可以提供 transcript、hook event、findings 或 provenance，但不能直接绕过 `libra code` 的审批和沙箱去修改工作区。 |
| internal AgentRuntime / 内部运行时 | `libra code` 使用的受控执行框架，负责模型调用、工具调用、权限、沙箱、队列、验证和 mutating fix/action。本文中的外部捕获只能在需要修改工作区时桥接回该运行时。 |
| checkpoint | 外部 Agent 运行过程中的“捕获保存点”。它把某个 session/turn/subagent 边界上的 transcript 摘要、prompt/context 指针、usage、provenance、redaction report 等元数据持久化到 `agent_checkpoint`、对象存储和 `refs/libra/traces`。它不是普通 Git commit，也不等于 `libra code` 内部任务 checkpoint；主要用于 `checkpoint list/show/export/rewind`、审计、恢复和 cloud sync。 |
| checkpoint scope | checkpoint 的范围标签，例如 session、turn、subagent 等。`scope = 'subagent'` 在本文只指外部 Agent transcript/hook 中观测到的子代理生命周期，不等于 Cargo feature `subagent-scaffold` 的内部 AgentRuntime 子代理 schema。 |
| session | 一次外部 Agent 会话的捕获单元，通常从 `SessionStart` 到 `SessionEnd`。`agent_session` 记录 agent kind、owner、cwd、transcript path、模型等元数据；一个 session 可以包含多个 turn 和 checkpoint。 |
| turn | session 内的一次用户请求到 Agent 回复/停止的交互边界，通常由 `TurnStart` / `TurnEnd` 表示。turn 边界可触发 checkpoint 写入或 transcript 增量读取。 |
| transcript | 外部 Agent 自己生成的会话记录文件或事件流，例如 JSONL 或 provider 原生 transcript。它可能很大且包含敏感信息，因此默认只读取 metadata/content hash；redacted 完整正文必须走显式 detail/transcript 路径（受 chunking、size cap、redaction 约束），未脱敏 raw 仅经 `--allow-raw` + audit。 |
| hook | 安装到外部 Agent 配置中的 Libra-managed command，例如 `libra hooks claude session-start`。外部 Agent 在生命周期事件发生时调用 hook，把事件 JSON 交给 Libra；hook parser 只能产出归一化 lifecycle event，不能直接写 checkpoint。 |
| HookProvider | 某个 observed external agent 的 hook 安装/卸载/状态实现。只有存在 `HookProvider` 且处于 supported roster 的 agent 才能标记为 `hook_installable=true`。 |
| LifecycleEvent / `LifecycleEventKind` | hook、RPC 或 transcript extractor 输入归一化后的生命周期事件模型。事件包括 `SessionStart`、`TurnStart`、`TurnEnd`、`Compaction`、`SessionEnd`、`SubagentStart`、`SubagentEnd`、`ModelUpdate`、`ToolUse` 等。 |
| `SubagentStart` / `SubagentEnd` | 从外部 Agent transcript 或 hook 中捕获到的子代理开始/结束事件。本文只把它们当作外部捕获事件，不能与内部 AgentRuntime 的子代理调度、`subagent-scaffold` feature 或 `SubAgentDispatcher` 混用。 |
| capability / 能力声明 | agent 对自身可选能力的声明，例如是否支持 hooks、native transcript、token 统计、skill event、subagent 提取等。实现必须按 capability gate 调用，未声明的能力 fail-closed。 |
| `DeclaredAgentCaps` / E1 | external binary 声明能力的 8-bool wire 结构，是 capability matrix 和 RPC v2 `info` 协议的稳定字段集合。 |
| capability matrix | `libra agent list/status --json` 的 agent 能力事实源。它把 `supported`、`registered`、`transcript_readable`、`hook_installable`、`installed`、`launchable_review`、`launchable_investigate`、`external_binary` 等状态拆开，避免把“已注册”误报成“可安装”或“可启动”。 |
| registered | agent 在 registry/capability matrix 中存在可识别条目。registered 只表示 Libra 知道这个 agent，不表示 hook 已安装、可启动 reviewer、或属于第一批 supported roster。 |
| installed | Libra-managed hook entries 已写入对应外部 Agent 配置并验证成功。installed 为 true 只表示捕获 hook 可用，不表示 Libra 会启动或控制该外部 Agent。 |
| hook-installable | 该 agent 在当前支持范围内有可用 `HookProvider`，可以执行 `libra agent enable/add` 安装 hook。Codex/OpenCode 在 HookProvider 未落地前可 `transcript_readable=true`，但不能标 `hook_installable=true`。 |
| launchable_review / launchable_investigate | 该 agent 可被 review/investigate 工作流启动为外部 reviewer/investigator 的能力标记。它独立于 registered、transcript_readable 和 hook_installable，不能互相推导。 |
| external binary / `libra-agent-<name>` | PATH 上的外部插件二进制，使用 Libra JSON-RPC 协议声明能力并提供可选服务。它不是 MCP stdio，也不是内部 AgentRuntime；必须有 protocol version、timeout、IO cap、settings gate、stderr redaction 和内置 slug 仿冒防护。 |
| RPC v2 `info` | 外部插件启动后返回身份、协议版本、capabilities、provenance 等信息的握手方法。Libra 通过它决定是否注册、是否启用能力、是否跳过不兼容或可疑 binary。 |
| fail-closed | 安全关键路径出错时拒绝继续并不写入状态，例如 hook 安装、redaction、path 校验、writer、rewind apply、external launch/fix。 |
| fail-open partial | 非关键 extractor 或可选字段缺失时允许继续，但结果必须标记为 `partial`，例如 transcript intelligence 缺少 token/model/skill 片段。 |
| redaction | 持久化或展示前的脱敏流程，用于移除 token、secret、PII、路径或 prompt 片段等敏感信息。写 checkpoint、stderr 诊断、raw hook 输入前必须先 redaction；redaction 失败属于 fail-closed。 |
| metadata-first | `session list/show`、`checkpoint list` 的默认读取策略：先展示 ID、时间、agent、scope、hash、大小、摘要等元数据，不默认加载完整 transcript/prompt/context/stderr。 |
| safe checkpoint show summary | `checkpoint show` 的默认读取策略：只输出固定白名单 `checkpoint_id`、受限 `scope`、Unix `created_at` 与 `parent_snapshot_recorded`；不读取或输出 `metadata.json`、session/source 详情、digest/redaction 详情或 catalog object OID。 |
| raw / detail 路径 | 用户显式读取完整正文的两级路径，均不能作为默认输出。detail/transcript（redacted）：显式 flag 触发，受 size cap、streaming/chunk、redaction 约束，无需授权门；raw（未脱敏）：仅经 `--allow-raw` 授权访问/导出，每次写 append-only audit 记录。 |
| owner filtering | 捕获写入时的归属过滤策略，防止不同用户、进程或并发 hook 抢写同一 session/checkpoint。除规定豁免外，重复或不匹配 owner 必须被拒绝或跳过。 |
| provenance | 数据来源证明，说明 checkpoint、finding、event 或 metadata 来自 hook、transcript、RPC、manual attach、reviewer 等哪条路径。用于审计、debug 和信任边界判断。 |
| `refs/libra/traces` | agent checkpoint 历史的 Libra ref 指针，指向由 checkpoint blob/tree/commit 组成的捕获历史。它是外部捕获对象被后续 show/export/cloud sync 找到的重要入口。本地分支名为 `traces`（常量 `TRACES_BRANCH`，`src/internal/branch.rs`），`libra agent push` 推送到远端 `refs/libra/traces`。 |
| `agent-traces`（旧名） | `refs/libra/traces` 的历史名称。早期仓库把捕获目录存放在 `agent-traces` 分支；`2026062301_rename_agent_traces_branch` 迁移在任何命令打开 `.libra/libra.db` 时由 schema 自动升级（`ensure_database_schema_is_current` / `MigrationRunner`）应用，把该 `reference` 行（及 reflog 历史）重命名为 `traces`，无需手动命令（`libra db` 子命令已于 2026-06-22 移除）。该旧名仍被 `is_locked_branch` / `is_ai_managed_branch`（常量 `LEGACY_TRACES_BRANCH`）当作锁定/AI 托管分支，确保尚未迁移的 ref 仍受破坏性操作保护。 |
| `CheckpointCommit.commit_hash` | `append_checkpoint_commit` 返回字段，对应 DB 列 `traces_commit`。它表示 checkpoint trace commit 的对象 ID，不应与普通代码提交或内部运行时任务 ID 混用。 |
| `object_index` | 对象索引 / cloud sync 可见性边界表。checkpoint 写入对象后，需要通过 `object_index` 和 DB 行让 doctor、cloud restore、prune 等流程知道这些对象仍然可达。 |
| `agent_session` / `agent_checkpoint` / `agent_usage_stats` | 外部 Agent 捕获的核心 SQLite 表：分别记录 session 元数据、checkpoint 元数据和 usage/token/cost 聚合。它们不是内部 AgentRuntime 的 SeaORM AI run/task 表。 |
| `agent_audit_log` | 规划中的 raw export / raw read 审计日志表，记录 who/when/which checkpoint/scope/justification。它应是 append-only，不受普通 GC 或 `clean --all` 影响。 |
| review / investigate workflow | 消费外部 Agent registry、checkpoint、transcript 和 findings 的相邻工作流。read-only 分析可以使用 observed external agent；涉及 fix/action 的 mutation 必须桥接回内部 AgentRuntime。 |
| manual attach | 用户手动把外部 transcript、findings 或上下文附加到 Libra 捕获/审计链上的路径。它提供 provenance，但不代表 Libra 控制了该外部 Agent。 |
| 第一批 supported roster | 执行本文档时唯一允许标为 supported/installable/launchable 的首批 agent 集合：`claude-code`、`codex`、`opencode`。首批之外的 agent 必须 quarantine/unsupported，除非另开 PR 同步文档、schema 和测试。 |
| `AgentKind` | 当前源码内置 observed external agent 枚举；不等于第一批 supported roster。历史 enum 或 SQL CHECK 中存在某 agent，不代表它可被公开标记为 supported。 |
| `STABLE_AGENT_SLUGS` | （历史）旧 CLI roster 常量（曾为 `claude-code`、`gemini`）；2026-07-04 AG-17 落地时删除，CLI roster 从 AG-16 registry `supported_slugs()` 派生。 |
| AG-16 ~ AG-24a | Gate 8 任务卡编号，覆盖 capability、CLI alias、RPC、安全、lifecycle、checkpoint/export、transcript intelligence、review/investigate、合规实现和 docs/compat closeout；AG-24a 是实现卡，AG-24 是收口卡。 |
| E1 ~ E10 | 与 entireio/cli 对齐的 wire 契约编号，覆盖 capability、external protocol、lifecycle、checkpoint/export、chunking、usage、skill event、review/investigate、roster 和稳定错误码。 |

## FIX-RG-SCOPED-04 confined checkpoint-input API

The scoped input helper pins a trusted runs-root handle and refuses symlink or reparse components while opening the run, `checkpoint-input`, and metadata leaves. Cleanup and metadata reads share one caller deadline and cancel check. Over-budget input is refused before permission changes or deletion. Detected identity changes return typed errors. On Unix, the final ancestry check and chmod/unlink are separate operations: a concurrent directory move can produce an outside effect before a later check reports the change. The API does not enforce a stable namespace or prove all writers have exited. That unresolved guarantee, its ownership protocol and reparent regressions are `DEFER-RG-SCOPED-04`, moved outside this plan by the user's 2026-10-10 decision; callers and final publication inherit this limitation.

The original combined `fix_rg_scoped_04_preflight_budget` fixture and its assertions remain ignored/UNRUN. Four active gates cover readonly cleanup, metadata boundaries, `fix_rg_scoped_04_preflight_limits`, and deadline/cancel owner completion. Limits retains every original budget assertion without invoking the deferred reparent cases. The Windows CI job checks all four active names as nonignored and the deferred original as ignored, then executes the four active gates against the actual main push SHA or verified PR merge/head. Default full-suite results retain the explicit ignored legacy gate; they do not qualify concurrent relocation. Windows readonly NTFS positive cases and static link/reparse checks remain mandatory; Linux operator acceptance stays UNRUN.

## FIX-RG-SCOPED-02 scoped resume caller

`materialize_validated_checkpoint_input` is the production entry for investigate start/continue and review scoped setup. It passes the absolute storage path, saved spec and actual caller budget to the shared checkpoint reader. The dedicated read-only catalog pool closes before a joined blocking owner validates the exact manifest/tree roles, loads typed ordinary blobs, invokes SCOPED-04 cleanup and writes ordinary files. Legacy full-list specs may name closed `reasoning/encrypted/<64 hex>` entries only as exact manifest/tree artifact tuples; those entries are excluded without opening their payload. Wrapped-v1 checkpoints without a manifest remain supported. Unknown, altered, duplicate or aliased entries, an id that is not a blob, and a blob content-hash mismatch are refused before cleanup. Ordinary files retain the 64 MiB per-file and 256 MiB total caps. The shared traversal separately bounds ordinary leaf trees to 16 MiB and ordinary child trees to a charged 16 MiB aggregate; the combined 32 MiB does not include wrapper, manifest or reasoning-tree proofs, which have their own bounded reads. The query phase uses the smaller of the caller's absolute deadline and its initial 200 ms phase budget, with awaited pool closure before filesystem handoff. Investigate samples its persisted remaining run budget once, before deriving its absolute deadline. Review setup starts immediately before validation and uses `phase_started + request.reviewer_timeout`; later reviewers retain their full original timeout. Both callers use their actual cancellation handle and existing run cancel marker. A paused continue with `CatalogUnavailable` returns the original store error before changing state or input; deterministic proof failures fail closed. The filesystem owner is cooperatively bounded and joined on cancel/deadline. SCOPED-04's documented concurrent namespace relocation limitation remains `DEFER-RG-SCOPED-04`; this card does not strengthen that guarantee. No schema, serialized field or stable error code changes.

## Reasoning type contract (RG-01)

**RG-01 reasoning 类型契约（仅元数据，未接存储）**：
`ReasoningAvailability` 五态为 `provider_visible`、`encrypted_unavailable`、
`opaque_archived`、`not_present`、`unsupported_shape`。
`encrypted_unavailable` 不是采集失败：它仅说明 provider 已声明密文但当前
没有获授权的 decryptor。未声明字段上的高熵/base64 内容不是密文证据，
仍返回 `not_present`；未知 reasoning-like 形状返回 `unsupported_shape` 并附
无 payload warning，后续 adapter 须把 turn 标为 partial。**被选入密文字段
校验器的 text/tool 块也返回 `unsupported_shape`**，即使带有未声明的
signature-like 键；adapter 必须先将普通内容分派到普通路径，不能在该校验器内
把选中的块静默记为 `not_present`。
`ReasoningRecord` 仅有受限枚举元数据；reasoning 模块只在既有来源授权之后，
核对 Claude assistant `thinking.signature` / `redacted_thinking.data` 的
记录/块类型和 JSON-string 字段类型，才构造内存 `OpaqueEncryptedBytes`。
原始转义 UTF-8 字节不经过 JSON 重序列化或 base64 解码；匹配 schema
并不证明来源身份。OpenCode 2.0.24 的 `reasoning.state` 是开放记录，
不能单独作为密文证据；Libra 尚未注册经过 OG-04/05 来源审计与接线的
provider-state 密文字段。opaque 类型不实现普通序列化/显示/
`RedactedBytes` 转换；此类型尚未归档任何 provider 密文：RG-04 才加入
可读内容的 typed redaction 投影，RG-02/03/05 才负责 artifact 写入、
授权读取、镜像和擦除。当前 traces 布局仍由上述既有捕获路径定义。

本类型校验器仅接受最小合成 envelope；真实会话记录及额外 metadata 须在对应 provider adapter 卡审查后接入，当前不声称真实 JSONL 已支持。

## Readable reasoning projection (RG-04)

RG-04 加入可读 reasoning 投影路径：`provider_visible` 的 reasoning 文本是
唯一能进入 coverage 投影的 reasoning 内容，且必先经过 typed redaction ——
reasoning 文本中的 canary 秘密会计入 redaction report 并在投影、checkpoint
持久化或任何 metadata/digest 写入前移除；可读 reasoning 以独立的
`reasoning` 记录类型投影，携带 `provider` 与 `source_kind` 元数据，
从不冒充 assistant 回答，也绝不写入未脱敏的 metadata 或日志。

`ProviderVisibleText` 的 serde 序列化/反序列化明确拒绝；调用者须经分类与 typed redaction 后使用 `canonical_turn_bytes` 或 `safe_turn_projection`。RG-04 不接入真实 provider adapter。

**COV2-01 编码边界：** 新增显式
[`coverage-v2.md`](coverage-v2.md) selector/codec：含 typed
`SemanticRecord::Reasoning` 的 turn 选择 coverage schema v2，其余仍选 v1；
未知版本与 v1+typed Reasoning 拒绝，digest 只取 typed redaction 后的规范
字节。RG-04 的 `safe_turn_projection` 与 `contract.snap` 保持 legacy-v1
冻结语义；Libra 0.30.50 的 COV2-11 实现将实际 live/export/import 一起接入版本化 gate，
稳定版本可用性与旧回执升级边界见本文末尾说明。
`agent graph`/`agent list` 的公开默认 schema 仍为 1，显式 list-v2 仍可用；
codec 本身不证明 OpenCode native 来源或放行 opaque artifact。

**COV2-02 claim 仲裁准备：** 既有 v1 reservation API 与
`ReservedTurnClaim`/`LiveClaimCommitPlan` struct literal 保持原样；新的
per-claim sidecar 显式携带 `(coverage_schema_version, logical_turn_key)`，
DB 仲裁按该组合键隔离 v1/v2，同版本等价内容幂等、incomplete→complete
推进 revision、complete digest 冲突不覆盖。未知版本或与 typed turn
selector 不符的版本在写 claim 前拒绝；COV2-03 已负责 marker，
COV2-04 只负责后续 pending-v2 纯 codec；COV2-24/22 分别负责 seal 与持久化，COV2-11 才切换生产 Session 路径。
本卡测试只用本地
DB/静态 literal，不启动 OpenCode Session，也不授予 native 来源。


**COV2-14 私有 identity map 载体：** `agent_reasoning_identity` 同一
Session 可同时持有 `identity-v1` 与 `identity-v2`。v1 编码和 MAC 不变；
v2 采用独立闭合 codec 与 descriptor/record/map MAC 域。读取先校验完整
key 集、TEXT 类型及两份持久 envelope 合计 4096 条/1 MiB，再逐份认证；
未知、损坏或超限 map 在 claim 写入前拒绝。既有 v1 companion 只更新
`identity-v1` 并保留 v2 原始字节。COV2-03 已接入版本化 v2
claim/ref 事务，COV2-11 才切换生产 Session；本卡本地 synthetic map
测试不构成真实 native 来源证明。旧版单 map 读端遇双 map Session 可能
fail closed，升级后可恢复读取，不作 v2→v1 降级。

**COV2-03 版本化 checkpoint marker/ref 围栏：** marker-bound writer 将
`(coverage_schema_version, logical_turn_key, coverage_digest, completeness,
next_revision, owner, fence_token, reservation_state)` 作为不可变 sidecar；
注册 marker 的同一事务逐条比对 claim 现态及 `next_revision - 1`，第二条
claim 失配也整笔拒绝，不留下成功 marker。checkpoint、live 已持久代次与
recovery 三种 constructor 保留完整 tuple；v2 写入请求须同时携带匹配的
versioned claim plan。重复 `(version,key)`、无效版本与失效 owner/fence/
revision 都 fail closed。含 v2 的 checkpoint 最多 4096 个 tuple；历史纯 v1
checkpoint 即使超过此数仍可按完整 revision 集重放。

对 marker-bound 的已提交 checkpoint，replay 包括空 expected set 都必须
比对完整持久 `agent_coverage_revision` 集；少、额外、digest 或 revision
失配不得回 `AlreadyExists`/`AlreadyCommitted`。coverage 两表均不存在的旧
v1 库，仅在无 coverage 或更晚迁移收据时允许
空 claim set 重放；非空期望、仅缺一张表或现代迁移后丢表都必须拒绝，同样约束
无写入结算与完成回执。completed terminal receipt
只要请求或持久事实含 v2，就须同 session/committed scope 的 checkpoint 和
精确 revision set；空或纯 v1 请求不能降级 ACK 已提交 v2。旧 v1 no-write/
prebound 无权威 expected set 的结算仍允许非空 v1 revision，但拒绝持久 v2；
旧 v1 无 action checkpoint 的 terminal receipt 仍可 ACK。失败 replay 保留
预先存在的可修复 cleanup marker 供 doctor/GC 查找。marker JSON
`schema_version=3` 与 claim 的 coverage version 独立，既有 v1 字节不变。
本卡不新增 DDL/公开命令、不启用生产 v2 identity writer、pending v2
持久化/重放、OpenCode Session 或 native 来源权限；后续 COV2-19/20/21/
04/22/08/11 与父计划 Source A 分别验收。

RG-02 归档 opaque 密文 artifact：manifest `reasoning_artifacts[]`（path/oid/sha256/
byte_len/locator/provider/source_kind/availability/decrypt_capability），对象存
`reasoning/encrypted/<sha256>`，sha256 去重、重复 locator 拒绝、512/256 KiB/
32 MiB 预算 fail-closed；`content_hash` 四角色不变。

仅新建 opaque artifact 使用标准 zlib stored blocks（level 0），canonical blob
字节与 Git OID 不变；高熵密文增加磁盘和镜像字节。普通对象保留默认压缩，
已有有效对象复用且不重写。

### 受控 opaque reasoning 导出

Libra 保存 provider 已加密 bytes，不拥有也不猜测解密密钥。可读 reasoning 先经过 typed redaction；signature 认证 provider 输出，redactedData 表示 provider 已遮蔽的 reasoning 块，reasoningEncryptedContent 是 opaque provider 密文。这四类边界不混用；字段名称本身不能证明 native 来源，原有来源证明门禁继续保留。

OG-25 在已授权、16 MiB 有界的 OpenCode export buffer 上执行同步分类，
然后才交给 Redactor。只在 assistant reasoning part 的封闭 `state` 路径识别
三个候选名称；普通副本从 assistant reasoning 仅保留可见的
`id`、`type`、`text`，并删除 `messages[].providerContext.messages`。
所有 role 的 part、message envelope、export document／session info 的
provider metadata 也在进入
Redactor 前剥离；已完成工具的 `state.metadata.files[].file` 字符串作为最小文件投影
保留，其余工具 metadata 删除；producer 写入的布尔型
`state.metadata.truncated` 被识别后删除且不改变完整度（包括普通成功工具的
`false`）。已完成工具 metadata 的错型 `truncated`、其它同级字段（包括输出被
截断时写入的 `outputPath`），以及 `files[]` 未知子字段或错型值均删除并标
partial；`files[].diff` 删除但不改变完整度，运行中／失败工具 metadata 删除
也不改变完整度，除非包含具名 opaque 提示；此类 partial export 无法写入
live checkpoint（`SourceRejected`）或执行 verified import
（`ImportError::SourceAuthorization`）；partial 并非仅是提示；
native 已完成／失败工具的 `state.content` 经过嵌套 metadata 清理后保留安全可见文本，
含具名 opaque 提示则转 partial；classic 工具没有该字段，遇到则省略并标 partial；
已知 classic 非 reasoning part 的 `sessionID`／`messageID`／`time`、step
字段、安全工具 `title`／`time`／文件附件保留；native model variant、
compaction model 与安全 error／retry 摘要保留。schema 形状的两种 export
fixture 验证 Ordinary 与原 coverage／extractor 投影等价。provider 响应
正文／头、classic format／summary／structured 和 session fork、permission、
revert／share metadata 即使是有效上游字段，也按设计丢弃并标 partial。
这包括 classic user 的 `info.summary` 对象与 assistant 的 summary 标志；
非空 native user `files`、native `skills[].text` 和 native location 的额外
workspace 标识同样丢弃并标 partial。
各 role 的 message／part envelope 采用封闭字段及类型投影；未知子字段或错型值
标记 partial，嵌套 provider metadata
和具名 opaque 提示不能经用户附件、classic `info.model`、assistant `model`／
error 等对象绕过；不安全的非 assistant part 整体删除，独立安全 prompt part
仍保留。native／classic 工具的 `state.input` 是自由形状的普通用户／工具内容；
classic `state.output` 仅在
String 类型时作为普通内容保留，object／array 删除并标记 partial。自由内容中
同名 JSON 键不构成 native 来源证明。native
`state.output`、`state.raw`、`state.title`、`state.attachments` 和
`state.time` 不属于 2.0.26 native schema，须剥离并标记 partial。
用户／工具 JSON 或 SDK 同名字段不构成 native 来源证明。没有候选、没有开放 state 的字符串 `text`（包括空字符串）
保留在普通副本中接受 Redactor 脱敏。含 reasoning 的 turn 在 coverage v1 下仍为
Incomplete，不产生新的 `SemanticRecord::Reasoning` 或 v1 digest claim；五类记录的协议扩展
留给 `DEFER-OG25-COVERAGE-V2` 进行全路径 schema bump。
候选、未知状态、reasoning 上的同名 SDK metadata、重复 JSON key／消息／part ID
或错误类型都保持 partial，
候选或不支持的 reasoning part 把字符串 `text` 和未证明的 `state`、`time`、`originProof` 写入普通副本，这些字段不是 native artifact；
只给出固定且无载荷的状态／诊断；错误或不支持的 export 封套生成无正文 partial，
使用现有通用 `SourceAuthorizationMismatch` 原因；`try_into_ordinary` 与 checkpoint consumer
均拒绝未证实候选。
OG-25 不保存候选字节，也不签发 opaque artifact；后续 OG-26 才可设计密封
候选载体，OG-05 的真实 Source A 正例仍未通过。复杂模型验收只在 macOS
本机手工执行，不进入 CI。
OG-26 的私有载体在同一次严格解析后、OG-25 普通副本清除前复制已解码的
`state.*` 原 UTF-8、原始 `originProof` JSON 字节与精确 session／message／part／field
坐标，不实现 issuer。解析树 materialize 前的词法结构预检限定 65,536 节点、
64 层深度，并记录 receipt 原字节区间；来源仍限 16 MiB，每条 receipt 8 KiB，
候选总数 512。checked 累计私有字节与有界序列化阻止候选数／普通输出扩张；
重复键交给严格 Canon parser 拒绝。预处理前遭拒的内存来源字节、分流后的
candidate raw source、保留的 carrier，以及解析树保留或移除的分支均显式清零；
Serde 在成功和失败的严格解析过程中产生的内部 scratch 与部分构造值均不能逐项清零；
这是当前内存残留边界，owned tree 的清零不覆盖 Serde scratch。
结构预算超限明确映射 `source_oversize`，不误报来源授权不匹配；长会话即使
未满 16 MiB 也可能触顶。一次冻结的历史真实工具 export 仅测得 5,362 字节、
150 个 JSON 值节点、最大深度 8、5 条 messages；它通过本限额，但不能代表
长会话可用性或 Source A 准入。
OpenCode CLI／hook／export→Session 的集成验收（包括 deterministic fake exporter）在
CI 中显式 ignored，仅由 macOS 本机运行；纯解析器和沙箱单元测试可进 CI。
deadline 的同步后复核只保证超时拒绝，不可抢占 CPU。候选从不变成
`OpaqueEncryptedBytes`／`NativeProvenReasoning`，未映射、超限或失败维持 partial，
不进入 ordinary sink 或完整 checkpoint；OG-27 的事务验证另行验收。
采集分类仅接受一个带 `messages` 数组的 JSON export object。flat／JSONL、
缺失或错型 `messages`、重复键或损坏 JSON 给出无正文 partial 和固定
`SourceAuthorizationMismatch`；独立 `extract_opencode` 的 best-effort
flat／JSONL 兼容不绕过采集门。可解析 export 的未知 root、message、
classic-info 字段被剥离并标 partial，同时保留独立的安全可见文本。

`checkpoint show` 保留固定的人工可读安全摘要。`checkpoint show --json` 仅在存在已声明 artifact 时增加 `reasoning_artifacts[]`，单条仅包含 `provider`、`source_kind`、`locator`、`byte_len`、`sha256`、`availability`、`decrypt_capability`；不返回路径、对象 id、任意 metadata 或正文。默认 show、普通 transcript export、scoped input 和 skill 读端不读取 artifact body。无效 checkpoint 布局或 manifest 拒绝且不回显其内容。 catalog 根 id 合法但对象尚未到位时保留旧安全摘要、省略可选 artifact 数组并发出固定无正文诊断；已存在但损坏的根仍拒绝。此兼容分支不授权导出。

```sh
libra agent checkpoint export <checkpoint-id> \
  --reasoning-artifact <lowercase-sha256> \
  --allow-raw --justification "operator recovery" -o <new-private-path>
```

导出要求 `--allow-raw`、非空白 `--justification`、`-o` 新路径及小写 SHA-256，不与 `--raw` 混用。独立 action `reasoning_artifact_export` 的授权/拒绝审计必须先于 checkpoint 查询、正文读取和文件创建；grant 记录已授权的尝试，后续失败不会撤销审计，审计写入失败则立即停止。

只允许导出选中 checkpoint 声明的 artifact；完整核验 manifest/tree 闭包、blob 类型/对象身份、SHA-256 与可选 byte_len。上限 32 MiB，截断前缀不导出。bytes 不经过脱敏、解码、stdout、模型上下文或解密。macOS/Unix 以目标旁的 0600 私有临时文件写完后 no-clobber 发布，已有文件/链接/目录不覆盖，不自动建父目录，失败清理临时文件。Windows 仅在已有父目录中创建新文件，使用受保护的 DACL，仅向导出账户授予访问权限。写入前会检查文件是单链接普通文件且不是重解析点，写入前后均核验 ACL。缺少私有文件权限支持的平台以 `LBR-AGENT-013` 拒绝导出并记录审计。默认元数据和普通 transcript 读端仍可用。

`ReasoningDecryptor` 对 Codex、Claude Code、OpenCode 均返回 `None`，`decrypt_capability=none`，密文保持 `encrypted_unavailable`。将来的 provider 官方显式授权 capability 必须核验 checkpoint/provider 范围；本卡不实现 decryptor，也不接触解密密钥。

RG-06 接入 artifact 树可达性；RG-03 接入受控读取和导出。

RG-06 保证 artifact 与所属 checkpoint 同 attempt 原子写入：artifact blob 作为
`reasoning/encrypted/<sha256>` 树条目，经 ref 可达，`agent clean --gc` 不会回收
仍被 manifest oid 引用的 artifact；中断/ref CAS 失败不留悬空 object_index 或
catalog 行，重试幂等。
append_checkpoint_commit 初次写入非空 artifact checkpoint，以及相同 payload、未变 parent 的重试，其 author/committer 使用已封存 metadata.created_at 的 Unix 秒和固定 UTC；该时间表示 checkpoint 创建/历史边界时间，不是重试时钟或 native 来源证明。创建时间限于 0..=17179869183 Unix 秒（Git commit-graph 的 34 位时间范围），同时必须能由当前平台 usize 表示；缺失、重复、错型、负值或越界时间在任何对象写入前拒绝。同一 payload 与未变 parent 跨秒、重开数据库及新 writer generation 重试会复用原 commit OID；空 artifact 保留既有提交时间策略。retention 重写仍使用既有提交时间策略。lease、deadline 和 generation fence 仍使用各自原有授权时钟。


## 共享 checkpoint 普通角色复验（FIX-RG-SCOPED-01）

内部 owner 为 `src/internal/ai/checkpoint_reader.rs`，命令层保留 raw 授权和独立审计，仅将普通角色闭包、typed header/OID 验证及有界读取交给共享模块。Fresh scoped 读取使用显式 resolved repository storage 的 `storage.join(util::DATABASE)`；专用 SQLx 连接只读且禁止创建缺库，不初始化或迁移 schema，不调用 cwd writer pool。open/acquire/query 共用 query phase 开始时确定的绝对 deadline（200 ms 与调用者真实 remaining deadline 的较小者）；close 始终实际 await 结束，不以丢弃 future 假装 join，超过 deadline 完成的 authority 仍拒绝。暂态 SQLite 写锁立即返回可重试拒绝，不另起 busy 等待预算。成功关闭 lease/pool 后才交给 filesystem owner；失败不授权 payload 或 cleanup。同步读取 scope 恢复原 thread-local HashKind，不能跨 await 持有。

旧保存 spec 在 normalization/map 分配前先保留总条数 4608、每路径 4096 UTF-8 bytes、总路径 8431616 bytes 的上界。named wrapped checkpoint 的完整 ordinary path→OID 集合必须精确相等；顺序可变，普通不同路径可复用同 OID。ordinary 自身仍受 4096 files/8 MiB paths 限制，既有 expanded entries/trees/depth/child-tree 预算不放宽。旧 full list 中最多 512 个 artifact 仅在 exact 84-byte canonical path、OID、manifest 与 tree 一致时排除；prefix/OID-alone 不作为排除授权。proof metadata 读取与 ordinary body 尝试分别计数，artifact body 尝试必须为零。

支持有证明的 wrapped-v1 无 manifest 和 wrapped canonical；direct-leaf 的既有 show/export 不变，scoped start/resume 不采用未经证明的形状。保存恢复的实际 production consumer 已由 FIX-RG-SCOPED-02 接入，no-follow/owned join 由 FIX-RG-SCOPED-04 承接。此接口设计和 synthetic 验证不能代替 native producer 来源证明、后续恢复验收或最终来源限定组合树的 full/C-D。

macOS本地内容门是`agent_local_capture_smoke_test`中的
`local_capture_smoke_opencode_macos`。必须显式打开local-agent开关，固定
OpenCode 2.0.26并选择`volcengine-agent-plan/glm-5.3-flash`，先核对临时项目，
再请求一次固定文件写入；断言prompt/model/tokens/files与源投影一致、文件元数据持久化、
会话停止、doctor及卸载后数据保留。预检失败或超时记为失败，付费模型尚未调用。
当前验收机的OpenCode私有server未报告readiness，真实内容验收延后为计划外遗留
`DEFER-OG-OPENCODE-BOOT-01`；harness与合成测试不证明真实内容或native reasoning来源。


### Private native-origin issuer registration (macOS)

The installation challenge runs with fresh, owner-only home, configuration, data, cache, state and temporary directories inside the owned private installation. Its initial environment is constructed explicitly; caller `TMPDIR`, runtime-loading overrides and host HOME/XDG settings are not inherited. The temporary directory must be canonical, owned by the current user, mode 0700 and empty before the producer starts. A failed precondition or cleanup refuses registration with the existing fixed challenge error.

Scratch is retained for the child lifetime and cleaned after normal exit, failure or timeout; cancellation cleanup is best effort. Inherited process-group descendants are terminated while the leader PID is still reserved. A parent crash or SIGKILL can leave an owner-only scratch directory, which later challenges never reuse. This isolation applies to the Libra-launched installation challenge. Separately launched OpenCode sessions retain their own runtime requirements, and the current `.3` SOURCE/Source A and real-field archive gates remain unproven.

Ordinary `agent rpc trust opencode` pins an exporter binary; it does not register an issuer or prove native reasoning. The historical native path requires a separately installed, reviewed macOS arm64 `2.0.26-libra-native.1` or `.2` producer and its exact frozen v1 observer recipe, rendered for the current canonical Libra executable path. Prepare that observer using the reviewed private bundle's instructions in an isolated owned setup. Global OpenCode remains independent.

The catalog also recognizes only one additional measured `2.0.26-libra-native.2` candidate (build `78c1f19e9249da8d0143a079f90aec9a`, binary SHA-256 `28174e893a2b63b75f58af4c77212747f6e1eebce5dd0252cfe64847b342615c`). Endpoint descriptor v2 is limited to the first-party `anthropic-messages` route at the exact URL `https://api.anthropic.com/v1/messages?beta=true`; receipt and attestation remain v1. A selected build is derived from measured bytes and the owned installation build identity before a key path is passed to the challenge child. Signed receipts require a protocol/digest pair from that same build and current active issuer permission. `.1` remains the frozen historical NPR-18 harness baseline; `.2` registration requires a new key and explicit trust, and does not prove real native field bytes or grant archival. Real account/model checks remain local manual gates outside CI; `reasoningEncryptedContent` is deferred.

The legacy v1 observer is distinct from the current ordinary v2 observer. It lacks per-directory filtering: never use it with a shared multi-project OpenCode server. Prefer current ordinary capture; any legacy use must isolate one repository per server. `agent doctor`/observer status reports this old v1 plugin as not installed because current detection requires the v2 header. `libra agent enable --agent opencode` replaces a managed v1 plugin with v2 and breaks the old private recipe match. Generic reinstall or `agent enable` is therefore not a repair for legacy issuer registration. This compatibility fix does not change the ordinary per-directory observer or add a legacy installer.

The following registration example assumes the exact reviewed historical observer is already in place; it deliberately omits `agent enable`. The published-binary compatibility gate uses a fresh owned repository, HOME, XDG directories and epoch-0 registry with the original `.2` public descriptor and issuer/key unchanged. Only the measured producer's registration challenge may access that key. It runs no Session, account/model request or OpenCode server, and revokes the fresh registry during cleanup. A successful gate proves registration compatibility only, not Source A, a current `.3` producer or real native-field archival.

```sh
libra agent rpc trust --dir /absolute/approved-private/bin
libra agent rpc trust opencode
libra agent rpc trust opencode \
  --native-origin-manifest /absolute/private-installation/installation.json \
  --native-origin-expected-epoch 0
```

The two native options must be supplied together and only with the literal `opencode` slug. Initial registration expects epoch 0; later registration requires the current repository registry epoch. Inspect `libra config --get agent.native_origin.opencode.v1` locally before an explicit retry. A conflict refuses without changing trust or registry. The registry includes local installation paths and should remain local.

The public descriptor must be a regular, non-symlink `installation.json`, owned by the current user with mode 0600 in a canonical owned 0700 directory, at most 64 KiB and in the private producer's closed minimal JSON format. Libra does not read the private key. Existing exporter trust, actual approved producer bytes, the current canonical Libra executable path and exact installed `.opencode/plugin/libra-hooks.js` bytes must match. A descriptor or export cannot authorize its own path, public key, endpoint or build.

The actual producer must successfully answer a new random, domain-separated Ed25519 challenge within 30 seconds, with at most 4096 stdout bytes and bounded captured stderr. Child output is withheld on failure. After the challenge, one write transaction rechecks current exporter trust and trusted directories, performs expected-epoch CAS, and writes one complete registry row. Duplicate rows, case aliases, encryption, malformed records and size overflow refuse without repair. Limits are 64 KiB and 128 issuer records; revoked history is never removed to make space.

A new independent installation key becomes active; earlier active keys become verify-only. Existing issuer keys cannot be reactivated by registration or ordinary binary re-trust. Historical records remain immutable. Successful registration proves installation key/binary association only. Receipt signature, current issuer permission, source coordinates and original native field checks remain required before any archive admission; unknown or unproven sessions stay partial. JSON registration output includes the transient current Libra executable SHA256 for local audit; this measurement is neither a signed policy field nor a pinned historical Libra version.

An unapproved row manually created against the unreleased development `cd53…` observer policy remains rejected. Preserve and back up the entire registry and repository, and suspend affected native registration/archive operations pending a separate reviewed repair. Do not delete rows, automatically migrate them or treat them as approved. The bounded compatibility checks do not establish that every user repository has been scanned; supported ordinary capture can be used in a fresh isolated workspace without claiming the affected repository is repaired.



### OpenCode native-origin rotation and revocation

To rotate an installation key, prepare a new independent private installation and explicitly register it with the current epoch. The earlier active issuer becomes verify-only. Verify-only and revoked issuers cannot authorize new native capture, import or pending replay. The current permission reader requires one transaction snapshot, fresh independently measured producer provenance, matching exporter trust and a trusted directory; it returns installation data, not a verified receipt or native artifact.

`libra agent rpc untrust opencode` now removes OpenCode exporter trust and revokes every remaining active or verify-only issuer in one bounded write transaction. It preserves all records and already stored artifacts. It remains available while external RPC is disabled. Malformed or duplicate registry rows, capacity/epoch failures and write faults refuse without a partial trust or registry update. Check and preserve the local registry before retrying; it is never automatically repaired. A repeated successful untrust is idempotent and does not advance an already revoked registry epoch.

JSON retains `slug` and `removed` (`removed` means an exporter trust row was removed). OpenCode additionally returns `native_revoked` (the number newly revoked) and `native_epoch` (the resulting epoch, or null when no registry exists). Other slugs retain their existing output and behavior.

If combined untrust refuses because the registry is damaged, suspend exporter access with `libra config unset agent.trust.opencode`. This removes binary trust only and preserves the registry, including all tombstones. A still-active issuer can regain permission after the same approved binary is explicitly retrusted. Repair the registry while preserving its records, then successfully run combined `libra agent rpc untrust opencode` for permanent native revocation.

Automatic provenance revalidation after an unreadable or changed binary or withdrawal of its trusted directory still removes only exporter trust. Native admission pauses while that trust is absent or mismatched; it leaves the issuer registry unchanged. Explicitly trusting the same reviewed build again can restore an active issuer that was never explicitly revoked. Ordinary binary trust never restores a verify-only or revoked issuer. Re-registering an old issuer is refused: rotation requires a fresh independent key. Registration/revocation do not rewrite historical receipts, private installation descriptors or immutable artifacts. Successful lifecycle operations do not prove native field origin; unproven content stays partial.


### Current private OpenCode acceptance baseline (NPR-18)

The unique macOS arm64 acceptance build is `2.0.26-libra-native.1`, build
`bac21cc4027896b8d1836133c347d20f`, SHA-256
`547c36eb928da163ef61d019bad669860d519f2da0b67737c9a3920e831c9196`
and 187635570 bytes. It is based on official OpenCode `2.0.26` commit
`9b4ec5714d481559990db0a816d5dec19541a814`. That commit identifies the official
base; the separate source, patch, lock and build-input digests identify the
patched build. The public `native-origin-build.json` descriptor contains those
reviewed identities and no installation policy, issuer or private key.

Set `LIBRA_OPENCODE_NATIVE_BINARY` to the absolute path of that independently
installed private `opencode` before macOS local capture acceptance. The harness
requires the reviewed version, build digest and size before login or any model
request, bounds the version and login probes to 30 seconds, and puts the same
private binary directory first in each capture/export child's PATH. Missing
opt-in or drift fails the gate; it never falls back to global OpenCode.
The official global installation and existing observer ABI remain separate.

NPR-12's SOURCE_READY_GO covers this reviewed darwin-arm64 build and the current
OpenAI Responses transport mechanism. The existing official source record,
event/export fixtures and synthetic receipt/signature vectors remain historical
and unchanged. Source A is UNPROVEN: deterministic tests, a version string,
registration and this descriptor do not prove real native provider fields or
permit reasoning archival. Failed readiness or quota gates stay partial; the
only authorized paid smoke model is `volcengine-agent-plan/glm-5.3-flash`, with
no alternate-model fallback. This card makes no new model calls. Linux local
functional acceptance remains with the operator.

### Scoped run cleanup consumers

FIX-RG-SCOPED-03 consumes the immutable checkpoint_input bounded metadata and cleanup APIs in both stores, at clean_run and direct clean_all. Type/schema/run-id/terminal proof happens before input mutation; parseable foreign, nonterminal or incomplete state vetoes manifest fallback. Only explicit corrupt/missing-state cleanup may use a valid own terminal manifest. Bulk skips corrupt/unknown/foreign/nonterminal candidates and counts actual removals. Investigate CLI retains its existing lock; library bulk acquires a per-run lock, while review makes no OS-lock claim. Each input cleanup uses one cooperative five-second deadline. Each of two fixed metadata snapshots is bounded to 64 MiB/file and 128 MiB/pair (at most 256 MiB read work); initial bodies are dropped before rereading, identities must match before deleting the run. Input/root metadata no-follow checks remain solely in the delivered helper. Preflight limits fail before chmod; I/O/deadline or changed metadata after cleanup can leave partial input, return an error and never count a removal. Whole-run filesystem deletion retains the existing remove_dir_all behavior; synchronous filesystem calls are not forcefully preempted. Namespace concurrency remains the user-deferred limitation, no new ownership guarantee. No schema, target, dependency or serial-lane changes.

A proved own-kind terminal state remains cleanable when its matching manifest has no terminal marker after an interrupted state-first finalization. Identity/schema/common-field conflicts and differing non-null terminal values remain refused. Bulk qualification I/O, link or size refusals return an error; already-removed earlier runs are not rolled back. A proved own-kind terminal state also remains cleanable when its manifest is missing. A terminal review infrastructure failure may have no reviewer outcome rows while its manifest retains the requested reviewers; that supported shape is cleanable. An unparseable manifest is still refused even beside a proved terminal state: preserve the run and repair its metadata before retrying.


### RG-05 密文 artifact 生命周期

`libra cloud sync` 在 begin generation 前校验 manifest role、规范树、`object_index`、解码 `byte_len` 与完整 SHA-256；沿用上传修复，并以 bounded artifact readback 证明原字节。完成前校验凭据中的 checkpoint 树和 artifact 索引必须匹配最终 fenced generation。registered object helper 只传安全元数据，复用调用方绝对 deadline。

会话擦除隐藏 artifact ref；`agent clean --gc` 与仓库 GC 回收不可达的本地对象。doctor 以只读 `inconsistent_reasoning_artifact` finding、规范 `checkpoint_id` 和 `manual_required=true` 标识不一致，不新增持久化 status 列。R2 物理 payload 删除仍延期；tombstone 清除云镜像目录行并阻止正常 restore 复活。非 quiet 的 `agent enable` 和 `agent import --yes` 披露 provider 已加密 reasoning 原字节可能不解密归档，并随 checkpoint 云镜像。合成 fixture 可见时为 `encrypted_unavailable`，擦除后无引用；不证明 native 来源、decryptor 或真实 provider 正例，OpenCode Source A 仍未获证明。


### 授权 reasoning 源载体（OG-16）

已选 registered adapter 的脱敏前预处理 capability 默认为 None。它只分流已授权、受限的内存源，不重开 provider 文件，不访问 checkpoint store。未启用或没有候选时，snapshot、live 和 store 的普通字节行为保持兼容。启用后，候选载荷在普通 Redactor 之前剥离；未证明来源或未映射候选保留不含载荷的 partial，即使零 artifact 也不能转换为普通 complete。

sealed native carrier 将原始 opaque 字节和来源绑定证明一起移入共享 checkpoint payload。在 object/index 写入前验证 issuer、provider、source session、message、part、field、wire SHA-256 与已授权 capture/turn 关联。metadata-only identity adapter 不暴露载荷、不签发 native 权限；Debug 不含 native 坐标或载荷。source、artifact 字节与条目数量上限保持。

认证的私有导入传输将已证明 native 来源的 typed 集合从授权 descriptor helper 交给父进程。单请求密钥把 helper 响应绑定到请求、授权源、仓库 scope 和集合；父进程验证绑定并保留完整 native proof，再将 owned item 分配给已 reserve 的 turn 与共享 checkpoint store。未认证或未证明来源的非空集合固定拒绝，不把 wire DTO 当作 native 权限，也不让候选字节回到普通 transcript。空集合 preparation 的旧响应和源投影字节保持不变。pending v1 仍在 envelope 写入前拒绝非 ordinary payload；pending v2 仅接受已验证借用的 native 载体及其预备 identity plan，并沿用既有 receipt、fence 和 lease 规则。已启用 Claude deadline-FD 路线时，在解析 source 前拒绝，不回退普通捕获。已有 Pending receipt 不尝试 wrapper failure 诊断；NotTracked 仅沿用既有有界诊断尝试，不推进 sync_revision。

生产 provider capability 仍未启用，生产 native issuer 仍未准入。合成正例只证明载体和导入传输机制；Source A 仍为 UNPROVEN，真实 native 字段接入已延期，未获证明的 OpenCode 字段不归档。durable reasoning replay 仍需通过后续门。本机制不增加解密能力或 public metadata enum 值。


### Pending reasoning v2 codec（OG-17）

私有 pending codec 已把封闭 inner payload v2 与 live SessionEnd writer 和认证 reader 接通。仅在已准入 producer 提供绑定的 native-proven 集合时，writer 才封存原来源记录和各 turn 显式的 `verified_nonempty`／`verified_empty` identity。普通 pending 仍逐字节编码为 v1；外层 header/envelope 保持 v1、原 MAC domain、64 MiB 总包、128 个 chunk 与每 chunk 512 KiB 上限。旧 reader 拒绝 v2 并保留证据。新版 reader 先验证原完整 envelope MAC、canonical 成员／claim 关联和当前 catalog、claim、marker 围栏，随后 lower reasoning issuer 才复核固定的 native 来源证明。恢复仅将本次 reserved turn 的 artifact 与原稳定 identity 同 checkpoint、claim、ref 事务提交。append 失败保留 pending 和 claims；每次重试重新认证原字节及当前围栏，不重开 provider 来源，也不补造私钥。缺失或损坏的私钥／来源证据需要 doctor 诊断与人工恢复。DTO 或 envelope MAC 本身不证明 provider native 来源；未证字段继续 partial、不归档。生产 native issuer 与真实 OpenCode Source A 证据仍未放行；合成测试只验证该传输机制，不代表真实 native 归档。

### 私有 reasoning identity 与垃圾回收

垃圾回收将保留的 `agent_reasoning_identity` scope 整体排除在通用 metadata 对象引用扫描之外。即使整个存储值损坏为 JSON 对象 ID，或包含嵌套对象 ID，也不会由这一路径触发对象加载。该隔离不需要私有 reasoning 密钥。其它 metadata 对象根、私有 capture 恢复 scope 的排除和 capture pending 父提交根继续遵守原有规则。前滚恢复中，停止或修复 reasoning identity writer 时必须同时保留私有记录与该隔离。这个护栏不创建 identity 记录、不签发 native 来源证明，也不启用 OpenCode reasoning 归档。

COV2-07 在现有 `capture/key.rs` 私钥 owner 内增设显式的 identity-v2 Descriptor、Record、SessionMap 三种独立 HMAC 前缀和消息域。既有 identity-v1 slot、descriptor、record、whole-map 的规范字节与 MAC 已用固定合成密钥逐项锁定，v1 map 仍沿用旧 Record 域；原私钥路径与 32-byte 内容不变。未知版本在借 key 前拒绝，缺 key 不补造，跨版本／跨用途替换可见前缀仍不能通过认证。本卡只准备密码学原语；COV2-14 负责将闭合的 v2 record/map 字节及共同容量绑定到签验流程，后续卡再接生产 writer。私有 MAC 不等于 provider native 来源证明。

COV2-19 将已持有 `NativeProven` 和现有 capture binding 的 payload 接到私有 version-keyed identity 生产提交。提交的 `(version,logical key,digest,completeness)` claim 集合必须与来源派生集合完全一致；具体 checkpoint store 先验相同 marker 围栏、注册 marker，再把仅由 store 构造的事务适配器交给 HistoryManager，在同一 ref-CAS 事务写 v1/v2 record/map、catalog、revision、claim 与 object index。重放时，版本化 revision 集相等还不够；store 必须逐条认证私有 map/record 与同一 native source 的 checkpoint、revision、fence、kind、descriptor，初始重放和注册竞态均不接受缺失 identity 的普通 v2 checkpoint。后续 checkpoint 若覆盖当前 session map 中相同 version/key slot，旧 native 重放因无法证明历史 identity 而返回不可继续重试的 replay-payload conflict；已提交数据保持完整，可用 `libra agent doctor` 检查。两版私有 map 共用 4096 条／1 MiB encoded 上限；失败没有成功 checkpoint ACK。原 v1 字节和 writer 维持冻结，OpenCode live/import 尚未启用这条路径，synthetic fixture 不是 Source A，未证明的 native 字段继续 partial、不归档。

COV2-20 在同一个调用方 SQLite connection／transaction 只读验领 sealed 的版本化 live reservation：逐个 `(version,key)` 查实际 claim 行，精确比较 digest、completeness、owner、fence、previous revision 与 `reserved_live`，仍归原持有人的过期 lease 可以通过。v1/v2 同 logical key 独立，任何 tuple 漂移均拒绝；此步不更新 lease，也不自行开启第二连接。COV2-21 负责 retain，COV2-22 才接真实 pending 持久化；本卡不放行 OpenCode Session 或 native 来源。

COV2-21 在调用方拥有的同一个 `DatabaseTransaction` 中逐版本 UPDATE sealed live reservation 的 lease，再次使用 digest、completeness、state、owner、fence 与 previous revision 围栏；单独过期的 lease 不剥夺仍属原持有人的合法保留。helper 不开第二连接、不自行 commit。第二行陈旧或 SQL 故障可能使第一行仅在未提交事务中已更新，调用方必须整笔 rollback，不得在 Err 后 commit 或发成功 ACK。COV2-04/24/22 才负责有界 codec、同源内存 seal、真实 pending 持久化与 artifact writer 故障验收；此能力不证明真实 Source A。

COV2-23 只从同一个已封闭 `NativeProven` payload 借用 pending batch：入口核当前 capture scope、source tag 和完整版本化 claim 集，按 `(version,logical key)` 的原有顺序取 identity，并拒绝缺失关联、空集或超限。当前 pending association 仍以裸 key 表示，因此 native 两版本共用裸 key 必须在这里 fail closed；纯 wire codec 表达该值不等于给 native writer 授权。此步不生成 MAC、不写 artifact/lease，也不注册 issuer；COV2-04/24/22 分别负责 codec、内存 seal 与真实持久化，真实 Source A 仍待父计划证明。

COV2-04 的纯 pending-v2 codec 让 claim 和有序 identity tuple 显式携带 coverage version：同一 logical key 可各有一条 v1/v2 wire tuple，同版本重复或未知 version 拒绝。producer 在收集 claim 前核 entry 数，并在分配 envelope 前限制编码字节；authenticated decoder 仅接受原始字节 MAC 验证产生的 `AuthenticatedPendingEnvelope`，先检查 raw entry/byte 上限，再核 binding、有序关联与规范字节。独立 outer-v2 编码不改变冻结 v1 envelope/MAC。它只给内存投影/claim plan，不产生 native 来源、pending seal、durable artifact、lease 或 replay 权限；COV2-24/22 分别负责内存 seal 与真实持久化/冻结旧读端，真实 OpenCode Source A 仍未证明。

COV2-24 的私有入口只接收同一个完整 redacted payload、由它派生的封闭 versioned companion、匹配的 capture binding 与 prepared alias，并在入口调用 COV2-23 已审同源借用门。versioned inner projection 按原顺序逐项配对 `(version,logical key)`、slot 与 descriptor MAC，错配即拒绝；随后只用 COV2-04 有界 codec 形成 outer-v2 精确字节，沿原 header-v1 和 pending MAC 域认证。成功只产生内存 artifact，失败与成功均不写 pending/alias/lease/marker/ref，也不发 checkpoint ACK；原 v1 sealer 与字节保持不变。COV2-22 负责同一事务的真实持久化和冻结旧读端，COV2-08 负责 replay；synthetic 验收不能替代 OpenCode Source A，OG-29 前 native 跨版本同裸 key 继续拒绝。

COV2-25 的私有 key-owner verifier 先以既有仓库 key、capture scope、storage 绑定、授权 root 和 deadline 认证原始完整 outer-v2 bytes/MAC，再调用 COV2-04 有界 authenticated decoder。caller 的 binding、`payload.redacted`、可选 source、ordered associations 和 coverage 必须逐字节对应原始 canonical member slice；有序 `(coverage_schema_version, logical_turn_key)` tuple 还须对应同一 decoder 结果。解析结束后再次核 deadline，才颁发本地 `PendingIntegrityToken`；缺 key 拒绝，不创建或替换 key；未知 envelope/payload 字段与重复 JSON key 均拒绝。省略 source 使用 `libra/pending-v2/no-reasoning-source\0` 的域分离摘要，显式 `null` 不算规范省略。生产 seal 的 source-present 合成测试与 codec/key-owner 的 absent-source 合成测试都只证明本地完整性机制。COV2-22 消费此原始成员入口实现独立 private durable loader，COV2-08 负责后续 replay；尚未接生产 Session。本 key-owner 入口不授 native proof、不持久化、不发 checkpoint ACK、不证明 OpenCode Source A。v1 成员入口、规范字节和 pending MAC 域不变。

### OpenCode 2.0.29 idle 错误投影

OpenCode 2.0.29 的 idle 消息可以带可选 `error`。普通投影只保留字符串 `type`、`message` 和可选的 100..599 整数 `status`；缺省 error 不改变 ordinary 状态。缺少必需字段、字段错型或非法 status 会删除整个 error 并保持 partial。`response` 与未知成员被剥离并保持 partial；具名 `signature`、`redactedData` 或 `reasoningEncryptedContent` hint 则删除整个 error。这个 idle 专用校验不改变 retry、compaction 或 tool 的既有 structured-error 处理。

本卡三个新回归均为 synthetic；真实模型 Session 的 idle.error 失败输出仍未证明，普通成功会话不替代该证据。此投影不认证 provider/native 来源，不授归档权限，也不增加 CI 的 Session 或模型调用。


### OpenCode 普通 partial live checkpoint

自动 live 采集可以保存已授权 OpenCode export 经安全擦除后的普通副本。
checkpoint 始终标为 `Unproven` / `Partial`；保存内容不代表 reasoning 完整
覆盖或 provider native 来源。至少要保留一个含实际可用内容的已知非 reasoning
text/message part；只有 metadata 或已擦除 reasoning 骨架的源仍拒绝。
该路径只支持当前 native `messages` export；旧 classic `info` / `parts` export 仍排除。

该 storage-only 路径要求严格单 JSON、exporter 授权、精确会话映射、有界脱敏及
repository-scoped source HMAC 绑定全部成功。源 `info.id` 必须等于所选 provider
session。owning carrier 在绑定时记录 `repo_id`、Libra session、provider session
及 agent kind，并与实际 checkpoint request 比较。HMAC 是 opaque string，格式
正确本身不验证 scope，也不证明 native 来源。generic ordinary consumer 继续拒绝
`Unproven`。

unsupported reasoning state（包括 `reasoningField`）与可读的关联 reasoning text/time
一并写入普通 transcript，包含 text、time 与 opaque state。opaque hints 包括 `signature`、`redactedData`、
`reasoningEncryptedContent`、`thoughtSignature`、`originProof`。原始解析树任意
位置出现 `originProof` key（包括错型或未知嵌套值）或 sealed candidate 都不能走
该 fallback。只有完成擦除和 Redactor 的结果可入库，metadata flag 不能授此权限。

在这个已验证的 storage-only 路径，`source_authorization_mismatch` 也表示删除了
reasoning 或 unrecognized data；exporter 授权已经成功。其它路径保留原拒绝含义。
该 marker 仍为 `Partial`，Source A 仍为 UNPROVEN。不创建 reasoning artifact、
私有 reasoning identity、Complete coverage claim 或 native ACK。

每份 snapshot 的 source 输入单独受上限约束（最多 16 MiB）。不同 idle action
可以在 content-addressed storage 内保存重复 whole-source snapshot。每个 Session
没有累计总量上限，保留内容可能随 idle 次数 × source 大小增长，另有脱敏及存储开销；
本路径不新增跨 idle deduplication 协议。已有 action、
generation、lease、scoped tombstone 和 ref-CAS 围栏保持。只有实际确认 durable
partial checkpoint 写入后才产生普通 lifecycle 成功收据；直接写入失败保持 dirty
或 content-free pending intent，不产生成功 ACK、不提前推进 generation。
当前不支持 durable partial payload replay。

此 unsupported-state 源的显式 import 仍以 `LBR-AGENT-020` 拒绝，live 修复不启用
import 或 native admission。普通 payload 仍为单个已脱敏 JSON document，无新增
public reason/metadata enum value；本构建的 checkpoint/export 读端读取普通 payload。
旧二进制兼容必须另外实测读回，不能仅由 source 形状推断。
V2 import 对 partial projection 的 zero bytes/zero redaction metrics 规则不放宽。

正式 0.30.49 已包含普通 live 修复：它可以按上述封闭规则保存安全的普通副本。
正式发布不证明 native 来源，也不完成后续 COV 家族门。含 unsupported reasoning state 的历史 OpenCode import
仍以 `LBR-AGENT-020` 拒绝，修复已延期。
OpenCode Session/账号/模型检查只在 macOS 本机运行，不进 CI；synthetic 不证明
native 来源。


### Current official OpenCode ordinary source baseline

The current official ordinary source reference is OpenCode **2.0.29** at
`042d0832f5f3a73eaa039a58a7d565776f6d4290`. It uses an explicitly measured
official binary and a server/exporter of that same version for local acceptance.
The frozen 2.0.26 source record, existing JSON fixtures and separate private
`.1` / `.2` identities retain their original meanings. The old private `.1`
acceptance helper still accepts only its exact version, binary and build ID.

Official version/source matching does not approve a native producer, register
an issuer or prove any opaque field. Ordinary exporter trust is never native
producer approval or Source A. The separate native.3 registration and real
field-source gates remain independent and do not block ordinary capture;
151 mechanical producer cases are not
whole-producer source/full acceptance.

The 2.0.29 idle header requires string type/message and optional integer HTTP
status from 100 to 599; malformed or sensitive error members stay partial.
Offline synthetic tests cover that adapter; real idle-error failure output
remains unproven.

This ordinary baseline is scoped to automatic capture, a durable checkpoint and the
ordinary redacted export of that checkpoint, with prompt, model and token
projections compared to the authorized source. Unsupported reasoning state is
retained with its text. The source/snapshot status pair is `Unproven` / `Partial`: `Unproven`
is the internal source classification, while `Partial` is the persisted
completeness value. Readable reasoning text is retained. Associated reasoning time is retained with the unproven fields. The model comparison uses `extraction.model` from the
native assistant record. The top-level `model` is hook metadata and can differ.
Token totals use distinct native assistant records without counting the session
summary twice. A no-tool sample proves only empty-files consistency, not a
write/edit/apply_patch positive.

For historical OpenCode imports, sessions containing unsupported reasoning state
remain rejected with `LBR-AGENT-020`; their repair is deferred. This automatic
capture baseline does not enable historical import, pending replay or native
admission. Ordinary exporter trust is never native producer approval or Source A.
Source A remains UNPROVEN.

Reuse earlier automatic-capture evidence only after checking the final source
and configuration and verifying readback with the actual new binary. Unverified
checks remain pending. A successful ordinary sample does not establish native
fields, complete reasoning, real idle.error failures, automatic terminal
completion or full-suite acceptance. Real OpenCode Session/account/model checks
run locally on macOS and stay outside CI. Metadata-only, empty output and skipped
checks do not count as content acceptance.


### coverage-v2 pending 事务与 deferred loader（COV2-22）

封闭 v2 artifact 的 persist 入口在首次 SQLite 动作前核原 canonical bytes、bounds、binding、完整有序 claim 集，重复拒绝 all-v1 计划以及 OG-29 前 native 跨版本同裸 key。随后在同一个 caller-owned writer transaction 内 verify 两版 reservation、retain 两版 lease，再写 bounded chunks、header 与 authenticated alias；任何错误都要求调用方回滚整个事务。幂等重投保留原 chunks、manual/quarantine 状态，artifact 持久化不产生 checkpoint ACK。

独立 loader 从同一已提交 artifact 读取原 bytes/MAC，经 whole-envelope 和 bounded decoder 后，调用 COV2-25 key-owner 验原 binding、nested redacted member、source、ordered associations 和 coverage；payload owner 再验该 nested member 的精确字节并重建、认证 sidecar。native pending loader 要求 source-present，pure codec 的 None-source sentinel 不能变成此入口的权限。最终重建及 deferred carrier 分配后再次检查 deadline。

非 Clone／非 Serde 的 typed deferred carrier 保留原 bounded bytes/MAC、source DTO、精确有序 version-key associations 与本地 integrity stamp；它不授 NativeProven。COV2-08 才在每次 replay 时重新核原 MAC、当前 catalog/receipt/workspace/claim fences 和 lower fixed proof，并保持 source 附着。此卡未接生产 Session/replay/ACK，v1 canonical wire、MAC 域与 frozen old oracle 不变。纯 Rust fixture/storage 验证与真实 OpenCode Source A 独立，账号/模型采集不进入 CI。


### COV2-08 同版本 pending 恢复边界

外层 v2 恢复保留同一已提交 artifact 的原有序 `(coverage_schema_version, logical_turn_key)`、原 bytes/MAC 和 typed deferred source；不按 discovery header、裸 turn key 或错误文本猜测版本。V1 loader 的临时错误或总 deadline 到期直接稍后重试，不降为其它版成功。早期 redacted payload 的认证关联在 sidecar 被丢弃时仍阻止普通落库；完整 sidecar 也只代表本地完整性，不能生成 native 来源。现有 ordinary versioned direct writer 与 verified ordinary partial 的 direct-only 规则保持，未获 native 证明的保留 payload 不降成 ordinary checkpoint。

catalog 在同一 writer transaction 复查 alias、scope/workspace、tombstone、receipt/source/marker 与每个版本的 owner/fence/revision；manual repair 的 one-shot/audit 失败仍全回滚。marker 登记后由原 closed checkpoint owner 重新认证原 bytes/MAC 及 COV2-25 原始成员，lower issuer 仍独立判定 native；各版本 identity 从本次 lower 结果重新计算并精确对拍，再用 store-owned permit 与原 versioned claims/refCAS 一起提交。已提交后的中断重试只在原 receipt、source、exact versioned revision 和新鲜 native identity 核对通过后做 no-write settlement；不能只看 checkpoint 存在或把 committed claims 重新要求为 reserved。失败/deadline/cleanup_pending 保留可修复原证据，不 ACK。

这是本地机制路径，不增加 OpenCode Session/model CI 或证明真实 Source A；同裸 key 跨 schema 的 native pending 在父 OG-29 正例与真实 Source A 前仍 fail closed。COV2-08 的正式验收/家族 C/D 以计划实际收据为准。


<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="versioned-prepared-ordinary-import-cov2-05-unreleased"></a>

### Versioned prepared ordinary import (COV2-05, Libra 0.30.50)

The library entry `import_prepared_with_coverage_versions` accepts prepared ordinary turns, an index-aligned coverage version sidecar, a nonzero budget of at most 300 seconds and an optional absolute path to a caller-trusted Libra binary. It checks input size/depth, chronology, privacy-v2 ownership, timestamps and redaction before any lease. The capture scope must use the connected database repository ID, and the absolute storage root must contain that same SQLite database; a mismatched database/storage pair rejects before object writes. Newly matched sensitive content is rejected. This explicit entry alone may choose v2 for the four ordinary record kinds. COV2-11 separately activates typed runtime selection: actual capture/import chooses v2 only when a turn contains supported typed Reasoning, and ordinary turns still choose v1. It neither constructs typed/native reasoning nor proves OpenCode Source A.

Sidecars travel with their turns through sorting. One request rejects unknown versions, length mismatches, repeated bare keys (including across versions), repeated ordinals and missing chronology before writing. Separate requests may explicitly commit independent v1/v2 claims for the same ordinary key once each. An authenticated native association in the other schema still rejects; a version sidecar never supplies native provenance.

Import reservation and binding retain the exact `(coverage_schema_version, logical_turn_key)` through the opaque typed checkpoint adapter. Its prebound versioned branch is private to that adapter; marker generation, scope/deadline, claim owner/fence/revision, import lifecycle/identity and ref CAS remain transaction fences. Failed binding constructs no imported object; stale markers cannot complete the cursor. Committed-source lookup uses batches of at most 64 requested tuples rather than loading session history. Every requested tuple for an ordinal must be committed before the contiguous cursor can pass it.

All-v1 source digest and import identity preimages retain frozen legacy bytes. A source containing v2 uses the explicit `libra-agent-import-source-coverage-v2\0` hash domain with per-turn versions. Privacy identity version is independent of coverage version; mutable privacy-v1 writes stay rejected. One source retains one import identity row whose committed digest/cursor describe its latest request; exact versioned claims, rather than that scalar digest, provide idempotence when requests alternate versions. The library API and its lower gate/store seams add no CLI flags or website command behavior. Pure normalized-turn/temp-DB tests run without an OpenCode Session/exporter/model; actual account capture remains local to macOS, outside CI.

The explicit binary selects only the existing checkpoint object-I/O helper within this import task. Selection checks availability and Unix containment before acquiring any identity lease, restores on return/error/cancellation, and cannot affect other tasks, source readers, discovery, preparation or index repair. `None` uses the existing `helper_program()` (main registration in production; the established private override in unit tests); no host executable, PATH or environment fallback is inferred. This is caller-authorized execution configuration, not binary attestation or Source A. The shared fixed helper argument also serves VerifyReasoningArtifacts in cloud/doctor; those operations are unreachable and forbidden within this ordinary-only scope. Production VerifySnapshot uses the caller-trusted helper response; write OIDs are compared to their expected content, while snapshot verification is not an independent binary/source proof.

macOS real DB acceptance builds the same-source Libra binary before the four exact tests and records its SHA256 before and after. Lib tests locate that binary only in cfg(test) code; the external direct DB test supplies compile-time CARGO_BIN_EXE_libra, including production VerifySnapshot. Existing Unix containment limits these object-helper DB paths to Unix; other platforms reject this opt-in before lease mutation. Pure legacy gold remains portable. Windows compilation/security and four-platform release checks remain required; Linux functional acceptance follows separately.

<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="versioned-graphdoctor-readers-cov2-09-unreleased"></a>

## Versioned graph/doctor readers (COV2-09, Libra 0.30.50)

The graph reader decodes each selected claim and revision through the existing
closed `CoverageSchemaVersion` enum before joining or skipping unmatched rows.
Both revision history and current claims use `(logical_turn_key, coverage_schema_version)`;
v1 and v2 rows sharing a key/checkpoint remain distinct. The public graph JSON
schema remains 1. Unknown stored versions return the existing
`LBR-AGENT-009` error with upgrade/doctor guidance, without an indexed-success
response or candidate content. No version coercion, catalog mutation or blob
read is added. An unmatched revision is still validated before it can be ignored.

Doctor already joins conflicts by both key and version; its production code is
unchanged. Each conflict remains a distinct content-free, manual-required finding
in JSON and human output, with or without `--repair`. Synthetic catalog fixtures
check version separation, envelope stability, unknown-version failure and raw
identity/content canaries. They do not run an OpenCode Session, exporter or model,
and confer no native-origin proof. These reader guarantees require Libra 0.30.50 or later; upgrading the installed
binary is necessary before relying on them.

<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="inert-opencode-visible-reasoning-classification-cov2-06-unreleased"></a>

## Inert OpenCode visible reasoning classification (COV2-06, Libra 0.30.50)

`classify_opencode_coverage_source` is a crate-private, pure in-memory parser
seam with no capture/live/import callers before COV2-11. The explicit COV2-10
pure-memory preview may consume it. It consumes the original
bounded export before state/proof erasure. Closed native/classic assistant
reasoning parts with nonempty visible text become gated typed Reasoning
records, retaining source message/part IDs and ordinals. Duplicate or missing
coordinates, contradictory session/message references, empty/whitespace text,
state/proof-bearing or unsupported parts remain partial without a typed record
for that part. Malformed/duplicate-key/unknown export structure and budget
failures return payload-free `Partial(error)` when parsing cannot continue.
Safely retained parts with unsupported siblings instead return
`Parsed(source)` with `source.partial = true`; neither case permits cursor
completion from unproved content. A separate valid visible part never clears
a partial flag.

The source/tree byte, node and depth budgets run before materialization; at
most 4096 visible parts are emitted. The existing reviewed preprocessor runs
as a second bounded pass to preserve its closed envelope classification and
owning candidate separation. Both parse passes are bounded; this is not a new
unbounded scan. IDs and the original parse tree wipe on drop. The carrier has
no Clone/Serialize/Debug, and ProviderVisibleText retains its serialization
barrier and content-free Debug. It grants neither native provenance, an issuer,
an opaque artifact, nor capture authority. COV2-10 performs typed redaction in
the explicit preview before COV2-11 connects any persistence path; the retained
ordinary projection is unredacted input until that bounded redaction stage.

Actual production normalization is unchanged: reasoning keeps the turn
incomplete, contains no typed Reasoning record and selects v1. The COV2-06
contract test uses a complete ordinary control to distinguish that decision
from unrelated malformed input, and pins the absence of the new parser/preview from
live/import and the actual authorized capture entry. The separate COV2-05 ordinary versioned library
API remains available. These tests use synthetic buffers only, with no Session,
exporter or model; no user-visible command or website behavior changes here.


<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="redacted-in-memory-coverage-preview-cov2-10-unreleased"></a>

## Redacted in-memory coverage preview (COV2-10, Libra 0.30.50)

`CaptureSnapshotService::preview_redacted_coverage_v2(agent_kind, bytes, policy)`
accepts caller-owned memory and returns `(RedactedBytes, serde_json::Value)`.
It opens no source, runs no exporter or model, and writes no checkpoint, claim,
artifact or cursor. The JSON envelope remains 1, with each turn's explicit
coverage version, digest and safe projection. This library data API grants no
source/capture authorization, native issuer or opaque-artifact capability.
Production live/import activation is a separate COV2-11 change; this preview
must not replace its authorized source boundary.

For OpenCode, classification precedes state/proof erasure. Original session,
message and part coordinates are checked before redaction; text equality only
confirms the located part. Ordinary bytes and decoded visible reasoning are
redacted before any v2 canonical encoding, digest or safe projection. Decoded
JSON strings are also redacted before reserialization, so JSON escape spellings
cannot reveal a secret during canonicalization. Additional matches outside the
visible reasoning field conservatively make the result partial. Readable parts
retain source order alongside text and tools; they do not settle a turn without
the normal supported completion event. Unsupported siblings keep it partial.
Unproved state/proof candidates supply no ordinary or typed plaintext: the
preview consumes the separated ordinary projection and destroys the owning
sealed candidate, native and partial-permit authority. Its only retained signal
is a boolean that makes the result partial. Candidate absence is checked using a non-secret-shaped
canary, independently of the redactor's matching rules.

Source bytes, parse depth/nodes and visible-part count remain bounded. Original
parse trees are dropped before the preprocessor's second bounded parse. The
redactor retains its output/working-buffer limits; those limits are not a claim
about total process RSS. Canonical/JSON output also has a checked byte budget,
and the optional absolute deadline is checked between stages and turns. Errors
are payload-free. COV2-10 initially retained an ordinary Rust String.
COV2-11 explicitly wipes `ProviderVisibleText` on drop and before redaction
replacement, and the prepared ordinary owner uses `Zeroizing<Vec<u8>>`.
This does not guarantee erasure of Serde scratch, allocator copies or all
process memory. Existing Claude Code/Codex
adapter preprocessing, ordinary bytes, v1 digest and safe projection are checked
against their established pure-memory path. All these checks run without an
OpenCode Session, exporter, account or model; account capture remains local to
macOS and outside CI. No command, flag or website command behavior changes.

<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="coverage-v2-capture-unreleased"></a>

## Coverage-v2 capture (Libra 0.30.50)

From the first stable release containing coverage-v2, OpenCode export capture
and historical import retain supported provider-visible reasoning as typed,
redacted turn content. Turns containing that content use coverage schema 2;
ordinary turns keep schema 1 and their existing canonical bytes. Redaction runs
before either digest or checkpoint projection. This does not authenticate
`signature`, `redactedData`, or `reasoningEncryptedContent`: unproven native
fields remain partial and cannot be archived as trusted artifacts.

After upgrading, an interrupted action whose checkpoint was already committed
with v1 (or an empty legacy revision set) first settles that existing receipt
without adding claims or rewriting its checkpoint. A subsequent **new action**
may capture the visible reasoning once under v2; repeated capture then deduplicates.
The old v1 objects, digests, and claims remain readable and unchanged.

If source classification is rejected after that session already has v2 claims,
the entire new capture/import attempt stops, including new ordinary turns.
Its pending receipt/export work stays retryable; no fallback claims or success
acknowledgment are created. An unchanged over-limit or unsupported source can
keep that session blocked. Keep the recorded data, inspect `libra agent doctor`,
and start a new OpenCode session to continue supported capture. A candidate or
unverified reasoning source cannot turn this failure into complete coverage.
These changes add no command flags and require Libra 0.30.50 or later. OpenCode Session/exporter/model acceptance runs locally on
macOS; it is not a CI integration test.

<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="macos-local-session-acceptance-cov2-12-unreleased"></a>

## macOS local Session acceptance (COV2-12, Libra 0.30.50)

Controlled-exporter Session acceptance is an operator-local, ignored gate under the existing `test-live-agent` target feature. The macOS harness uses the existing Required Seatbelt server/client protocol, a canonical isolated repository/store, and registered exporter provenance. A missing containment or store prerequisite fails the manual test; it must not return success before its assertions. The live and import gates compare persisted semantic canonical bytes and actual claim digests against the independently pinned COV2-11 gold, then check repeated-delivery idempotence. This does not expose the private runtime canonical buffer; the binding relies on digest collision resistance. Native idle closes the live turn, while the current import Session remains active: the fixture expects live Complete and import Incomplete without changing the canonical digest or claiming to fix deferred import-terminal handling. The failed-export gate checks its intended failure path and zero completed writes.

The scripted extraction fixture is named `opencode_extraction_no_consumer_keeps_pending_without_checkpoint`: both its original PARTIAL input and broken-input delivery must leave zero completed checkpoints and pending receipts in the real temporary database. The old `opencode_extraction_failure_continues_checkpoint` failure remains historical evidence; it does not authorize a consumer-policy change. COV2-12 covers its three new macOS Session cases and this repaired fixture. COV2-16/17 separately audit the other 21 inherited test bodies.

These controlled fixtures do not prove native Source A or the three native fields. They require neither an account nor a model call, and Session/Checkpoint integration is not selected by CI. Pure parser, cryptographic, sandbox-unit and static guards remain eligible for CI. The manual commands and exact-selector requirements are in `docs/development/integration/integration-test-plan.md`. No public command, flag, schema, release version or installed OpenCode changes in this card.


<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="candidate-live-session-acceptance-cov2-15-unreleased"></a>

## Candidate live Session acceptance (COV2-15, Libra 0.30.50)

Exporter trust authenticates the local executable and export identity; it does not establish native origin for an OpenCode reasoning part. A proof/state-bearing part remains a candidate until the producer proof is verified. The live path must classify that source as partial, keep candidate content out of ordinary and typed text, persisted checkpoint objects, logs and public errors, and mint neither a native issuer nor an opaque reasoning artifact. A source without a ready consumer can leave its receipt pending and return the existing content-free hook error; that refusal is not a successful empty checkpoint. Safe retained ordinary content, where permitted by the existing partial consumer, does not promote the removed candidate.

The operator-local macOS case is `cov2_macos_fake_exporter_candidate_live_partial_no_plaintext`. It uses the registered controlled exporter through the actual Required sandbox client and live hook, with explicit assertions for each sink. It requires `test-live-agent`, `--ignored --exact --nocapture --test-threads=1`; a missing prerequisite or zero selected tests is UNRUN. Its static companion is `cov2_candidate_live_session_case_is_ignored_and_non_skippable`. These gates use synthetic candidate content and grant no native/Source A evidence. Session capture cases stay out of CI; parser, crypto, sandbox unit and static guards can still run there. Historical import candidate acceptance belongs to COV2-18.


<!-- Compatibility anchor for earlier links; not a release-status assertion. -->
<a id="candidate-historical-import-acceptance-cov2-18-unreleased"></a>

## Candidate historical import acceptance (COV2-18, Libra 0.30.50)

Historical OpenCode import applies its own source, cursor and object-write boundaries. Exporter trust does not prove native origin for a proof/state-bearing reasoning part. Import must retain the partial classification, exclude candidate content from ordinary and typed text, persisted import/checkpoint objects, logs and public errors, and grant neither a native issuer nor an opaque reasoning artifact. The existing consumer decides whether safe ordinary partial content can be retained or the source must be refused; live capture acceptance does not establish import acceptance.

The operator-local macOS case is `cov2_macos_fake_exporter_candidate_import_partial_no_plaintext`, with `test-live-agent` and `--ignored --exact --nocapture --test-threads=1`. Its static companion is `cov2_candidate_import_session_case_is_ignored_and_non_skippable`. The case must execute the trusted controlled exporter through the actual historical import path and inspect the actual import outputs and stores independently. A missing prerequisite, early success return or zero selected tests is UNRUN. Synthetic candidates provide no native/Source A proof. Session capture remains operator-local; CI can run parser, crypto, sandbox unit and static guards. COV2-15 remains the separate live-path acceptance.

At the current import source gate, proof/state candidates are refused before a Session, cursor or checkpoint is published. The private preparation helper clears its environment and discards stderr. Its internal partial warning is therefore not a public import diagnostic. Local acceptance couples a successful ordinary import control and a same-input data-only partial comparison to the actual content-free source refusal, zero published content and a static check of the pre-projection rejection route; it does not claim direct observation of a private partial field.

## Codex parent/child usage snapshots (CX-26 development)

Unreleased source builds may add `usage_attribution` to checkpoint metadata
for Codex UUID sessions. Its `scope=session_snapshot` and `as_of=live_capture`
or `as_of=import_pass` describe the observed whole-session snapshot, not a billing
delta. Import checkpoints from one pass share the same observation. Do not add
these values across checkpoints. `parent_token_usage` and `child_token_usage`
retain known counts; missing usage stays null. Optional cached/reasoning/total
counters stay unknown unless every contributing operand supplies them.

The projection rechecks current scoped child claims, revisions, digests, links
and capture incarnations. It includes at most 16 source/revision/checkpoint
references. Each reference's `parent` is null for the current thread or the
parent source commitment for a nested descendant; original native identities
remain in the separately retained ordinary child source. Partial source counts
describe bounded observations, not an
exhaustive inventory. Unknown, busy, stale, damaged or missing sources never
become measured zero. Child thinking remains independently exportable when
usage is unknown. Legacy session labels and other providers omit this field.

An available, exhaustive descendant scan with current durable claims and complete
parent/child usage can produce `children_coverage=complete` and a checked
`aggregate_token_usage`. Otherwise `partial=true`, `aggregate_token_usage=null`
and `aggregate_includes_child_usage=false`; known subtotals remain available.
Import saves children before parent metadata and preserves independent durable
progress on either writer's failure. Replays do not refresh an old parent's
usage snapshot or create a checkpoint solely because a child grew.

`excluded_legacy_count` counts only older capture namespaces proved by the
bounded commit/tree/metadata role chain and their recorded source commitment.
Unprovable older records remain unknown. The scan examines at most 16 claims
plus one saturation witness, with 64 KiB per role object and 1 MiB total;
large historical catalogs, unavailable parent spawn evidence (including its
1 MiB cap), or an exhausted discovery window can keep coverage partial.
Existing checkpoints and sealed recovery artifacts are not rewritten. New
artifacts carrying this optional metadata need a build that recognizes it for
recovery; keep the original artifact when using an older build.

Credential redaction can hide records or nested usage fields. Such usage is
partial or unavailable even when the retained JSON remains valid. Ordinary
readable thinking and opaque values keep the existing retention/export
contract. All new Codex functional checks remain feature-gated, ignored, local
tests; they are not CI requirements.

## Codex ordinary thinking retention (CX-15 development)

Codex `response_item` reasoning is ordinary authorized source data. Preserve
`summary_text`, `reasoning_text`, `encrypted_content` and unknown associated JSON
values after decoded credential scanning; do not turn ordinary retention into
native proof. Unproven/Partial sidecars contain counts and explicit-turn token
snapshots, never text or ciphertext. Preserve missing/null/empty distinctions.

Historical import uses a closed, bounded `CodexRetentionDto` beside its existing
semantic/native handoff. The frozen V1 normalizer attributes source slices to
turns without including them in claim digests. Each import snapshot retains a
compaction record once in its first V1 slice and leaves it unattributed in
statistics. A later changed snapshot can append a replacement slice containing
earlier history; previous checkpoints remain immutable. The ordinary transcript contains the V1
projection line plus source JSONL; default export reads every line. Previously
covered turns can receive append-only supplement checkpoints when ordinary values
change. Supplement IDs derive from a repository-keyed content commitment, and
the current gate-issued committed claim is checked at marker bind and inside
the ref/catalog transaction. The same import lease, workspace/tombstone fences,
checkpoint writer and object-index barrier apply; no semantic revision advances.
V1 objects/digests/claims remain immutable. CX-05 owns V2 claim migration.

The data-only V2 preview includes provider-visible reasoning using the same
credential-scanned text that ordinary retention saves. It is not an activation
of Codex live V2 claims. Token statistics use the latest explicit turn snapshot,
not a sum of cumulative counters; resets or unknown association stay partial.
Unknown/opaque fields remain ordinary data, without native artifacts or issuers.
A large non-reasoning line cannot invalidate the whole snapshot. Malformed
string literals are masked locally while leaving structural partial evidence;
statistics exhaustion cannot reject otherwise available ordinary data.

Synthetic acceptance covers actual CLI import/store/default export, source
immutability, opaque-only updates, replay, unchanged semantic claims, transaction
failure and recovery, decoded credential escapes, numeric fidelity and bad tails.
This is not a live model acceptance. System Codex hooks, current rollout parser,
terminal handling and real TUI smoke retain their own later CX gates.


The stored sidecar is a snapshot of explicit Codex provider turns (`turn_ordinal_namespace=codex_explicit_turn`); its ordinals are separate from V1 checkpoint attribution. Metadata-only provider updates do not create a checkpoint. The full turn table lives in the shared `redaction_report.json` object; each checkpoint's metadata carries bounded aggregate counts. A statistics/retention preparation failure is reported as partial or `retention_unavailable` while existing V1 projections remain usable.

At most 16 retention supplements are written in one import pass before fresh turns proceed. A partial result reports durable progress and releases owned reservations; rerunning resumes the remaining copies. Fresh retained checkpoints and supplements use repository-keyed IDs bound to semantic digest, completeness and retained values. Identical replay remains a no-op after repack. Changed-data writes after a complete traces repack still hit the existing packed-parent writer limitation; preserve the source and repository for repair. The local packed-transcript case uses a valid mixed store and does not claim whole-traces packed-parent support.

Codex CX acceptance tests are operator-local, including synthetic cases; they
are not scheduled in CI. Run `cargo test --features test-live-agent --test
codex_capture_local_test -- --ignored --test-threads=1` and the companion
`cargo test --features test-live-agent --lib codex_summary_ -- --ignored
--test-threads=1` explicitly on the operator machine. Ignored/unrun cases
provide no acceptance evidence.

The revised legacy Codex boundary case is also operator-local:
`cargo test --features test-live-agent --test agent_ai_suite agent_checkpoint_redaction_test::capture_foundation_codex_reasoning_boundaries_live_and_import -- --ignored --exact --test-threads=1`.

Empty semantic turns omitted by the frozen V1 projection do not shift another turn's retained thinking. Surviving source slices follow their original turns when ordinals are renumbered. Thinking from an omitted turn is preserved once with the first ordinary checkpoint, with `turn_attribution_unproven=true` and `partial=true`; this does not claim that the text belongs to that checkpoint's semantic turn.

The sidecar statistics budget is 4096 distinct explicit turns or reasoning identities; duplicate replay does not consume another identity. Exceeding that budget marks statistics unavailable and partial; the ordinary source still preserves the thinking records.

当前源码采用 Codex 0.162.1 的十二事件契约，包括 `Interrupt`。重新运行 `libra agent enable --agent codex` 只刷新 Libra 自有 handler 与信任条目；`Interrupt` 和 `SessionEnd` 使用 3 秒宿主 timeout、2000ms 采集预算，其余默认 30 秒、29000ms。`Interrupt` 沿用安装的 `stop` 命令但保留 `turn_interrupted` 语义：保留会话当前 phase，不生成正常完成的 turn checkpoint。`PostCompact` 共用 `compaction` 命令但保留 `compaction_completed`。既有事件身份 ordinal、用户信任及配置不变。事件支持不证明已经获取 rollout thinking。

这套十二事件安装的最低 Codex CLI 版本为 **0.162.1**；旧客户端先升级 Codex，再重跑 enable。既有十一事件配置在刷新前报告未完整安装，但已批准条目不被误报为 trust gap。此次同时修复共用 `compaction` 命令对 `PostCompact` 的旧拒绝行为；迟到的中断保留已停止会话状态，不重新激活会话。

Codex hook 设置只读取普通文件：`hooks.json`、`config.toml` 各限 16 MiB，完整性恢复 journal 限 64 KiB。安装、移除和状态读取拒绝 symlink/特殊文件 leaf，Unix FIFO 打开不阻塞读取器。坏型或超限文件原样保留；先移走特殊文件或减少文件大小，再重试。生成的配置超过上限时，在两文件任一发布前拒绝。解析错误只说明文件，不回显配置正文；支持 `CODEX_HOME` 的父目录别名，但 Unix 信任键使用规范化的 `hooks.json` 路径，重跑 enable 时清理当前别名下的旧托管条目；不承诺严格 whole-process 文件系统 deadline。


`libra agent doctor` 的 Codex 安装诊断逐项列出全部 12 个 managed 事件。固定 `reason` 为 `configured`、`missing`、`drifted`、`untrusted` 或 `disabled`，JSON 位于 `data.provider_hooks[].events`；仅当每项均匹配当前 handler、enabled 且 trusted 时，汇总 `installed=true`。带 Libra statusMessage 的修改或过期重复项使对应事件未配置；没有该标记的用户 handler 不属于此诊断。显式 `enabled=false` 会显示 disabled；哈希仍正确时，不新增信任缺口横幅。这些只读设置检查不输出 hook 命令、哈希或配置正文，也不证明宿主已执行 hook。使用 Codex 0.162.1 或更新版本；缺失或未受信时可用 `libra agent enable --agent codex` 刷新 Libra handler；刷新前先确认用户主动禁用的意图。漂移时先检查 `hooks.json` 以及 `config.toml` 中对应的 `[hooks.state]` 条目：enable 会刷新归属仍可证明的 handler，但保留仅有 statusMessage、命令却已不符合规范的条目；此类条目需经检查后手动修正或移除，重复 enable 不一定清除诊断。


## Codex turn attribution (CX-05 development)

The first nonempty persisted record pins the typed coverage preview's codec for the entire source snapshot. A `session_meta` header recording `cli_version: 0.162.1` selects the current structured codec; other or missing headers keep the legacy codec. Appending current markers to an older resumed session cannot reinterpret its prefix. Supply the complete source snapshot; an isolated tail is not an equivalent coverage source. The owning header remains in the ordinary source. Future automatic writer activation must persist this codec choice with the session rather than infer a new choice on retry.

The current codec groups inputs by validated `turn_id` from `turn_context`, lifecycle markers or accepted input metadata. Steering inputs in one turn share a group. Scoped responses and late input mirrors do not rewind the active stream context. An unscoped or matching-turn terminal marker closes it. A malformed terminal scope leaves the stream open and qualifies the projection. An id-less optional turn context preserves a lifecycle-established scope while qualifying the projection; without lifecycle proof it clears the context. An explicit null or invalid turn ID clears it. Fresh raw input scoped to an older turn stays in that group and qualifies ordering, while following unscoped output keeps the active turn. Missing or invalid turn IDs use incomplete ordinal compatibility keys based on group creation order, separately from dense projection ordinals; earlier empty groups becoming visible do not shift those keys.

Producer `content_item_kinds` and accepted-input events distinguish human requests from injected context. Developer/system messages, inherited history and foreign-thread records do not create human turns. Genuine text resembling a context wrapper is preserved. Repeated input on one surface remains repeated. Per-turn occurrence pairing collapses matching event/raw/completed surfaces; raw, client and completed-item IDs use independent namespaces; missing or unequal IDs leave a pair partial, so ordinary current sessions are normally partial. Non-text content, conflicts and unpaired event inputs also remain partial. Only annotated raw or scoped completed input can establish a user record; unscoped legacy accepted-input events corroborate matching inputs and never independently establish human turns; mismatched mirror text cannot add inferred user records beside the more direct source. Legacy role-only projections may include injected context and do not prove human origin. All source values remain available to the existing ordinary retention path under credential scanning.

This data-only path reuses the existing response codec and V1/V2 selector: typed readable reasoning selects V2; ordinary records still select V1. Historical V1 normalization, ordinary-retention writes and existing claims keep their prior keys and digests. Automatic Codex writer activation remains later work. Current-codec ordinary preview rows labelled V1 must not be persisted against legacy V1 claims: activation must explicitly use the existing ordinary V2 domain or keep sessions with V1 claims on the legacy codec, alongside a persisted codec choice. Explicit prepared ordinary V2 imports already use the shared replay gate. The reasoning sidecar keeps its separate `codex_explicit_turn` ordinal namespace; its counters must not be joined to coverage ordinals by position.

The existing snapshot hard cap is 16 MiB. The current codec also caps grouped bytes at 16 MiB, each JSONL record at 1 MiB and turn, input-occurrence and identity collections at 4096 entries. A large patch, tool output or inline image data URL can make this pure preview unavailable. Exact-version compatibility and large-record availability must be reviewed before automatic writer activation. Exhaustion or an expired deadline fails the preview; empty or unattributed partial groups retain a partial signal. Damage within an attributable group qualifies that group, while unassigned damage qualifies the snapshot. Ordinary retention follows its existing path. Source and synthetic checks do not establish live model capture or native provenance.

## Codex rollout metadata and capabilities (CX-04/CX-14 development)

Current source builds project envelope rollouts using the Codex 0.162.1 record schema; unknown records from other versions remain partial. Exact `token_usage_record` response usage is counted once, including a repeated compaction snapshot. Legacy cumulative token observations are differenced across turns; an unexplained decrease remains partial, and a reset at an explicit context boundary is qualified. Matching legacy observations are not added to exact response totals. Cached tokens aggregate cache reads and writes. Missing or invalid usage remains unknown in the parser, rather than a measured zero.

Envelope prompt projection uses event-side accepted input and producer `content_item_kinds`, preserving real user text that resembles a context wrapper. Unannotated or mismatched user-role response content is retained in ordinary source data but is not asserted to be a user prompt. Shared item identity is paired first, with completed input preferred; otherwise identical projected text is paired by turn and occurrence across surfaces. Repeated text on the same surface remains repeated. Pairing without a shared identity is a partial lower bound. The first `session_meta` binds the owning thread. Foreign headers make the projection partial; foreign records are not added to its usage, and all unscoped records after a foreign header remain unattributed until the owning header reappears; explicitly scoped owning-thread records can still be projected. The model is the latest explicit `turn_context` model. Modified paths require a nonempty call/item identity and a successful, completed structured patch record; proposed patch text and failed or partial attempts are not evidence of a file modification. Paths are lexical and relative to the recorded working directory, which may be a repository subdirectory.

The parser reads at most 16 MiB, caps full JSONL decoding at 1 MiB per record, and bounds retained metadata and identity state. For an oversized known record, capability projections may read only a bounded type/role/scope skeleton while ignoring the body; a large image or tool output therefore does not suppress unrelated exact usage or completed files. Affected or unclassifiable projections still fail the record limit, and the underlying parser marks skipped bodies partial. Whitespace-only lines do not contain records. The hook helper applies its existing tighter limits. Unknown variants, duplicate keys, damaged tails, unsupported old patch statuses and exhausted budgets yield partial metadata and content-free warnings. Flat historical exports retain a compatibility reader with bounded metadata; oversized, invalid or unclassifiable rows are skipped and qualified without erasing other usable flat rows. Flat role-only user projections may include host-injected context and are not evidence of a human request. Mixed formats are partial, and flat rows inside an envelope file are not projected. These rules do not grant raw storage permission, change coverage claims, or prove live thinking capture. The Codex adapter now exposes the transcript analyzer and reports completed structured file changes through `libra agent list --json` capabilities. Its token calculator returns an actionable error when usage is unavailable or usage-specific consistency checks prove a gap, rather than manufacturing zero or returning a known incomplete total. A qualified explicit reset may still yield a lower bound. For nonzero offsets in a legacy-first source, subsequent windows keep cumulative-counter deltas even when exact records appear later; absent newer cumulative observations remain unknown, which prevents late exact mirrors from being counted again. Prompt, skill, file and usage offset reads retain earlier context and cumulative baselines while emitting newly completed records; previously seen item/response mirrors and an added newline alone do not replay old data. Pass the complete append-only byte snapshot together with its previous byte length, rather than only a sliced tail; a truncated or replaced source requires restarting at offset zero. If exact records exist only before the offset, a later cumulative observation cannot establish new exact usage. These are bounded best-effort projections; the analyzer position is the supplied snapshot length, not proof that every byte produced complete metadata. Prefix prompt payloads are hashed under the record cap; earlier text does not consume new-output string or retained-text limits. Current scope and output context remain bounded. Skill projection hashes supported prompt text for pairing and retains only recognized slash commands and their context. Prompt projection does not retain skill events. Skill event IDs use source identity (or a qualified occurrence fallback), and flat compatibility reads retain physical record ordinals across offsets. Each capability projects only its own metadata: a prompt budget failure does not suppress otherwise valid tokens or completed files, and response/patch identity limits do not suppress prompts. Shared input and record limits still apply to every projection. Budget errors name the affected capability and limit and state that the session cannot be projected by that capability; waiting or restarting the same oversized snapshot will not repair it. The underlying parser still offers partial metadata. Missing usage gets the ordinary waiting diagnostic unless usage-specific counters, response identity or reset observations are unproven; an unrelated partial prompt does not make usage malformed. An offset-zero total replaces earlier totals and must not be added as another delta. Capture treats calculator errors as partial metadata and continues the shared checkpoint path. Other adapters retain their existing contracts.



## Legacy Codex thinking reads (CX-16 development)

In this development source, `libra agent checkpoint show <id> --json` returns
credential-scanned ordinary Codex thinking in `data.reasoning.readable`, and
nonempty retained opaque values in `data.reasoning.encrypted_content`.
`availability` is `unproven`, or `partial` for truncated, malformed or unsupported
records; `readable_obtained` reports whether this view contains readable text.
These values do not prove native origin or decryption. The checkpoint metadata
must belong to its ordinary tree and agree with the session's provider when it
contains `agent_kind`; older metadata may omit that field. Failed binding or
transcript reads return a content-free `unavailable` facet, never the raw blob.
An empty transcript also returns `unavailable` with `reason=no_transcript` and
`readable_obtained=false`; metadata alone is not acquired thinking.

Default `agent checkpoint export <id>` also scans decoded JSON string tokens
in old stored transcripts, including escaped credentials, while preserving
unknown associated values, precise numeric tokens and duplicate keys. It keeps
the configured `agent.max_transcript_read_bytes` limit (256 MiB by default);
the new-capture 16 MiB admission limit does not shorten existing exports.
`redacted=true` signals a credential mask or a locally replaced undecodable
string token in the JSON view.
JSON show is a bounded view of at most 16 MiB and parses records up to 1 MiB;
use default export to retrieve ordinary data beyond that view. A truncated view
is partial and never establishes that no later thinking exists. The configured export
limit still bounds the source prefix. Complete legacy strings containing lone
surrogates or invalid UTF-8 use a tolerant decoded view only for credential
scanning: tokens without matches keep their exact original bytes. JSON show
keeps this source partial even if masking makes its output parseable. Tokens that
still cannot be decoded, including strings cut inside an escape or UTF-8
sequence, are replaced locally with `?`, leaving structural partial evidence. Increase
the configured read limit when retrieving a larger checkpoint in full. Only
JSON string tokens are decoded; arbitrary escapes outside a string or in an
unsupported malformed envelope do not acquire a second interpretation.

Human show, checkpoint/session lists, graph and doctor do not expand these
bodies. Reads do not rewrite objects, traces or coverage claims. Raw export
still requires `--raw --allow-raw` and records granted or denied access; default
export creates no raw-access audit. Run the synthetic reader cases locally with
`cargo test --features test-live-agent --test codex_capture_local_test codex_legacy_ -- --ignored --test-threads=1`.
They do not prove live model capture, and are excluded from CI.


## Codex terminal budget (CX-02 development)

Managed Codex `SessionEnd` hooks have a 3 s host window and a 2000 ms primary
capture budget. Capture carries the same monotonic/absolute deadline through
ingress, database waits, lifecycle reservation, source acquisition and writing.
The existing terminal finalizer has a 250 ms content-free settlement slice,
derived from that original deadline and never restarted within a callback.
A later authorized callback has its own bounded I/O window; recovery preserves
the original receipt's finalizer deadline and retry accounting.
An asynchronous source exporter is now cancelled at the primary deadline even
if it ignores the deadline it receives; the content-free log reason is
`export_deadline_elapsed`. Cancellation takes effect when the future yields;
blocking work inside a poll is not preempted. This cancels only source acquisition:
runner settlement and already-dispatched SQL/ref commit acknowledgements are
still awaited. A terminal receipt stays pending when the checkpoint cannot
become durable, and must not publish `stopped` prematurely.

A callback that ends before a trusted session/scope frame exists keeps Codex's
advisory no-evidence exit behavior; it creates no invented receipt or completed
session. After scope validation, failure to retain required terminal evidence
is a fatal capture failure. If the host kills the process before any receipt
exists, no ledger can reconstruct that unseen callback. Retain the rollout and
use the existing owner-expiry/doctor paths when evidence exists, or an explicitly
authorized `agent import --path <rollout.jsonl> --agent codex --yes` to recover
available source data. Successful metadata-only lifecycle capture is not
thinking acquisition. Receipt completion and a durable checkpoint determine
terminal completion; the retained finalizer object records pending/quarantine
recovery evidence and has no separate `complete` status.

These changes reuse the existing finalizer and ledger; they do not activate a
Codex live source locator, exporter or model capture. Operator-local cases cover
CLI database contention, a 2 s stdin wait, host termination, native replay,
post-marker cancellation and owner-expiry recovery, and the real pipeline's
slow-source deadline using a
scripted test capability. Build the current binary first, then run:

```bash
cargo build --features test-live-agent --bin libra
cargo test --features test-live-agent --test codex_capture_local_test codex_terminal_ -- --ignored --test-threads=1
cargo test --features test-live-agent --lib codex_terminal_ -- --ignored --test-threads=1
```

Every new Codex case requires `test-live-agent` and is ignored by default. These
are local synthetic lifecycle/budget checks, not proof of real thinking data;
they are not scheduled in CI. Existing CI tests retain their original scope.

## Codex terminal diagnostics (CX-17 development)

`libra agent session show <session-id> --json` adds a `terminal_capture` object for Codex. Human output shows the same status and owner. It reads the existing catalog and writer marker; viewing a session never advances lifecycle state, consumes a retry, or repairs a checkpoint.

- `status` is `pending`, `completed`, or `unavailable` for the latest stored terminal receipt. `completed` describes receipt completion, not readable thinking, transcript availability, or an object integrity check. Inspect checkpoint show/export for content.
- `owner` is `live`, `expired`, `absent`, `cleanup_pending`, or `unavailable`. It uses the original marker generation and absolute expiry. A session being active for over 24 hours never overrides a live owner.
- `pending_receipts` and `completed_receipts` count terminal receipts in the bounded ledger. `superseded` compares the existing revision fence for pending receipts, and the stored stop phase/time for completed receipts. Counts may include older receipts. Distinct operations with the same stored stop timestamp may be indistinguishable; replay completions may also be marked superseded when they retain an earlier stop time. This diagnostic grants no recovery authority.
- `reason` is a fixed, content-free diagnostic. Missing, malformed, oversized, ambiguous or inaccessible evidence is explicitly unavailable. Released or changed workspace leases cannot authorize recovery of pending work. A completed receipt remains visible after workspace release or lease expiry; its historical fact does not require live repair authority. The diagnostic includes no source path, transcript, marker payload or replay credential.

`libra agent doctor --json` remains detection-only and reports existing pending-finalizer findings and live-marker counts. Session show is a repository-wide view of the selected session, including sessions in sibling worktrees. Pending/owner fields describe that stored session; they do not promise that this worktree can repair it. Only `libra agent doctor --repair` from the original worktree/workspace attempts the existing fenced finalizer recovery. A live owner is left alone; a missing durable checkpoint/artifact requires provider redelivery or explicit import. Repair does not reopen arbitrary provider sources, bypass a changed workspace lease, or create another checkpoint for an already durable terminal action. Repeated repair is idempotent.

The session diagnostic is additive; session list and other providers keep their existing output. Non-text or over-1-MiB Codex metadata omits the legacy capture_status/error fields and explicitly reports terminal_capture as unavailable; there is no raw fallback. This is a local development feature, with synthetic fixtures rather than a real Codex model result. Build the current binary and run the feature-gated, ignored cases locally:

```sh
cargo build --locked --features test-live-agent --bin libra
source .env.test
cargo test --locked --features test-live-agent --test codex_capture_local_test codex_finalize_ -- --ignored --test-threads=1
```

These new Codex cases do not run in CI.


## Codex hook observation journal (CX-03 development)

Both `libra hooks codex` and the compatibility `libra agent hooks codex` entry record the same fixed result after validated ingress and repository binding. Their existing host exit policies remain intact. Unknown or rejected ingress has no trusted journal scope and creates no journal; its existing fixed diagnostics remain available. Other providers are unchanged.

The journal contains only schema version, local sequence number, the fixed provider name `codex`, a fixed hook command in `event`, one of `runtime_ok`, `runtime_failed`, or `terminal_failed`, and `count=1`. It stores no session identity, transcript, model, source/repository path, credentials, or rendered error. `runtime_ok` means that the runtime returned without error; it does not establish that thinking or a checkpoint was saved. Consult the session/checkpoint catalog for capture facts and terminal recovery.

Journal IO belongs to the shared capture owner. Under `.libra/private/capture-diagnostics/`, two fixed slots (`0.jsonl`, `1.jsonl`) hold at most 5 MiB each, plus an empty `lock` file. Rotation discards only the older slot. Unix directories/files require the current owner and mode 0700/0600; files must be regular and single-link. Windows uses the existing protected owner ACL and handle-relative no-reparse primitives. Unsafe, oversized, or damaged artifacts are left in place and reported as unavailable. No Windows runtime result is claimed by the macOS tests.

`libra agent status --json` and `libra agent doctor --json` add `data.capture_diagnostics`; human output shows the same retained-window counts. `state` is `absent`, `available`, or `unavailable`; `window=retained_records` and `may_have_gaps=true` apply throughout. Counts and optional `first_sequence`/`last_sequence` describe only valid retained records, never lifetime attempts or capture success. Readers never create directories or locks, repair artifacts, or return journal contents. Partial initialization, lock contention, invalid records, and unsafe files yield unavailable with no partial counts.

Logging is best-effort and nonrecursive. Its nonblocking lock and bounded tail reads use the earlier of the original capture deadline and a 20 ms soft IO window. These checks do not reset or extend the capture budget. A blocked filesystem call itself cannot be preempted by these checks. Lock contention, exhausted budgets, process death, and IO failure may omit observations; none changes the original runtime result, pending receipt, or host exit policy. The 10 MiB cap applies to this journal, independently of the existing global tracing logger.

If diagnostics remain unavailable after contention clears, first stop hook callbacks and check the directory itself for unsafe links or permissions. Move the journal directory aside without following links, then let the next admitted hook recreate it; keep the moved bytes if needed for inspection. This resets only the observation window. Do not remove the parent private directory, catalog, or pending capture receipts.

On Unix, the parent `.libra/private` must also belong to the current user with mode 0700. After confirming it is the intended directory and checking its ownership and contents, restore its owner-only permissions in place; do not delete it. The journal reader does not correct that parent. The existing capture-key writer has its own policy: it refuses foreign owners/group-or-other writes and normalizes permitted owner directories to 0700 before capture.

Synthetic regressions run only on the operator's machine, with no CI registration:

```sh
cargo test --locked --features test-live-agent --test codex_capture_local_test capture_diagnostic_ -- --ignored --test-threads=1
```


## Codex session summary (CX-07 development)

`libra agent session show <session-id> --json` adds `data.summary` for Codex. It contains `status`, `source_status=unproven`, `as_of_checkpoint`, `model`, `title`, `prompt_count`, `token_usage`, and `modified_file_count`. Human output includes the same source status and counts, including cached, reasoning and total tokens when known. Display text removes terminal controls and the common bidirectional, zero-width, tag and interlinear controls covered by the display filter; it does not perform full Unicode normalization. Session list and other providers keep their existing output.

The summary belongs to one stored checkpoint snapshot. Selection uses the existing committed-checkpoint order (`created_at` descending, then checkpoint ID descending); `as_of_checkpoint` identifies its source. These are source-reported snapshot facts, not live usage, lifetime aggregates, native provenance, or proof that every observed turn was captured. The session lifecycle, pending probe and checkpoint identity are pinned in one database read snapshot before the object read. The metadata reader proves the ordinary metadata role, type and content hash under its work budget; it never reads the provider source, transcript bodies or reasoning artifact bodies to fill missing fields.

`status` is `available`, `partial`, `pending`, `unknown`, or `unavailable`. Fields without established values are JSON null and display as unknown. A pending receipt or an active import masks token usage as unknown even if an earlier checkpoint has measured tokens. Zero is displayed only when stored metadata actually measured zero. Missing legacy extraction metadata stays unknown; a damaged role/object, malformed catalog or exhausted read budget is unavailable. Title stays unknown unless the stored typed extraction supplies it; it is not inferred from a prompt. Model/title strings are bounded, credential-redacted and stripped of terminal control characters before display.

Live metadata already has an extraction slot. Historical Codex imports now carry bounded optional facts from the same redacted source snapshot through the existing private retention response into that slot. Invalid optional helper facts are omitted while the ordinary retained transcript survives. Replay and append keep completed checkpoint objects and normalized V1 records/digests intact; no summary cache, table, source reread or fallback path is added.

Managed Codex hooks now locate the session rollout under the absolute `CODEX_HOME` directory, or the configured home’s `.codex` directory, within the original capture budget. The held source must begin with a `session_meta` whose ID and working directory match the verified hook scope. Readable ordinary thinking and optional summary facts are retained together in the checkpoint, with `source_status=unproven`. Deleting the provider source does not remove the stored export or make the summary reader reopen it. The local synthetic hook/store/export cases establish this path; a real Codex model and Windows runtime remain unverified. A hook-supplied arbitrary path cannot authorize a fallback, and a hook without a capture deadline does not read a Codex source.

Pending includes the current `capture_status=retryable` value and legacy `retryable_error`. CX-22 shares this receipt predicate with the CX-07 summary, so a retryable receipt masks summary usage even without a ledger row. A crashed import remains pending until a subsequent import recovers its persisted lease state; lease expiry alone does not prove data capture completed. `partial` also covers sanitized display fields. Pending views may contain partial snapshot counts; pending is not evidence that those counts are complete.

Summary regressions stay operator-local and are never registered in CI:

```sh
cargo test --locked --features test-live-agent --test codex_capture_local_test codex_session_summary_ -- --ignored --test-threads=1
cargo build --locked --features test-live-agent --bin libra
cargo test --locked --features test-live-agent --lib codex_session_summary_ -- --ignored --test-threads=1
```


## Codex source acquisition (CX-08 development)

Use the managed hooks installed by `libra agent enable --agent codex`; they already supply the capture budget. Keep `CODEX_HOME` absolute if overriding the default home. Discovery is bounded and searches newest rollout directories first. Scope mismatch, unsafe links, oversized sources and an exhausted budget produce a partial/unavailable capture, never proof of completed thinking capture. The first header must match the same working directory, including a worktree subdirectory; known macOS system-directory aliases compare equivalently.

The ordinary checkpoint retains the redacted rollout, including readable `reasoning.summary[].text`. Decoded credential values are scanned before persistence. Opaque encrypted content stays opaque, and this path adds no native provenance. Existing V1 coverage records and completed checkpoint objects keep their identities.

The internal index reader accepts only an explicitly supplied, already closed and consistent single-file backup with no hard links. It does not automatically read a live `state_5.sqlite` or copy its WAL. Sidecars, changed/truncated data, failed or unsupported migrations, virtual-table schemas and exceeded limits mean unavailable, never zero sessions. CX-08 introduced this internal reader. CX-22 adds the explicit doctor backup option documented below.

New Codex regressions remain operator-local, feature-gated and ignored:

```sh
cargo test --locked --features test-live-agent --test codex_capture_local_test codex_index_ -- --ignored --test-threads=1
cargo build --locked --features test-live-agent --bin libra
cargo test --locked --features test-live-agent --lib codex_index_ -- --ignored --test-threads=1
```

The index IO owner pins the explicit backup and its parent, checks sidecars and the bounded SQLite header before and after the worker, and retains an owner-only functional scratch directory until helper reaping. The worker creates one fixed owner-only copy (0600 on Unix), opens only that static copy read-only/immutable with query-only and trusted-schema disabled, and validates integrity plus migration checksums/schema/rows in one read transaction. It loads no extensions and takes no SQL input. Source files are never changed. Normal cancellation retains the scratch in the reaper; forcibly killing the parent or tearing down its runtime may leave private scratch behind. No sweeper is added. Windows uses the existing handle/ACL primitives, but its runtime and Job teardown/cleanup race still need Windows verification.



### Codex 历史 rollout 发现（CX-10）

`agent import --all/--since` 遍历当前 Codex home 的 date-partitioned `sessions` 与
平铺 `archived_sessions`，active/archive 各有 20,000-entry 扫描预算并共享绝对 deadline。Unix 逐层使用
descriptor-relative no-follow 打开；Windows 的 header 读取用 pinned parent 的
reparse-safe `open_live_source_at`，允许 Codex 并发写入及归档。仅 `--since` 读取首条 `session_meta`，单条上限 1 MiB、
累计 256 MiB，最多记录 4096 项坏 header；`--all` 在发现阶段不读 header。header id 必须匹配文件名，已给出的
`cli_version` 必须为有界文本。`--since` 依据 payload 或 outer `session_meta`
RFC3339 会话开始时间，不依据归档移动后的 mtime；续跑时间不改变过滤结果，Claude
仍使用 mtime。单项无时间/坏 header/已打开来源读取失败以哈希 id 和分别对应的封闭 `reason_key` 进入批次 `skipped`；Unix/Windows 的非 NotFound 打开失败均令发现整体失败，
其它项继续，跳过会进入 warning tracker；child-content discovery 若再次遇到坏文件（含未选中的归档副本），仍可能使父导入以 `LBR-AGENT-018` partial 结束。累计 header、坏记录或目录预算失败以 `LBR-AGENT-018` 停止发现。
`--since` 不能用未证明的文件系统日期预先裁剪，因此大历史库须用封闭索引备份分页导入缺失 session，或以 `--path` 指向特定/已有 session。归档 `--session` 最多先扫描 10,000 个 active rollout 文件，归档单目录上限 20,000 项；live hook 保留原每目录 4096 上限。重复 id 优先 active，其次同根目录
文件名时间较新的 rollout。交互同意发生在读取 header 之前；完整源继续由原
authorized reader 重新打开并执行 repo/session/source 检查。普通 transcript 可保留
授权的可读 summary 与附带字段，metadata、错误与日志不回显正文。新回归仅本机
`test-live-agent` + `ignored` 运行，不接入 CI。

### Repository session–commit 关联存储（CX-11）

Repository role 的 `2026102201_agent_session_commit` 迁移建立本地关联表，
`(session_id, hash_kind, commit_oid)` 为幂等主键，`session_id` 以外键随 session
删除，OID 仅接受按 SHA-1（40 hex）、SHA-256/BLAKE3（64 hex）声明的规范小写值。
Global、System、Derived 不应用此迁移。DAO 的一批最多 64 个 session 在同一 SQLite
事务提交；中途外键失败则整批零行。迁移 forward-only，即使有数据也没有自动 down；
旧 binary 见新 receipt 必须在写入前拒绝。CX-11 提供 schema 和 DAO；CX-23 仅在 `agent.commit_trailer=true` 时
将当前 repo/worktree 中有 committed checkpoint 且仍活跃或锚定当前父提交的会话
关联到普通 commit 与 amend，最多 64 个；跨提交的活跃会话须已关联当前父提交。commit-msg hook 结束后、签名前注入去重 `Libra-Agent-Session` trailer；
`--no-agent-trailer` 仅省略自动 trailer，本地关联继续。默认 false 时不写表。
配置不可读时关联保持关闭并告警；可读取的无效值拒绝提交。
关联发生于 ref 更新后，同一 SQLite 事务内重验会话作用域与 lease，失败为警告；
amend 从被替换提交继承仍授权的链接；dry-run 不写关联、不预览自动 trailer。
CX-27 在无 trailer 提交移动 ref 前，持 writer transaction 先核 tombstone/
scope/lease 并将 prepared intent 写入 `.libra/agent-commit-links.v1`，
`write_all`、`sync_data` 和首次目录项持久化（Unix fsync 目录、Windows
write-through 原子移动）均成功才移动 ref；DAO 成功后追加
linked stage。10 MiB 上限、checksum framing、0600/拒绝 symlink 保持本地
恢复证据可验证；ref 失败可能留 prepared，不代表可达。erase 先持久化 tombstone，
后持同一写锁压缩 journal，清理失败为 partial 且可重试。CX-20 的 `doctor`
只读 `--commit-link-page` 从当前 worktree HEAD 分页核验可达性，显式 `--repair` 持同一写锁重验当前作用域、lease、
tombstone 和 committed checkpoint 后幂等补关联；损坏或无法回收的满日志
只有显式 `--reset-commit-link-journal` 才原子清空，剩余无 trailer 恢复证据
会丢失；可读取且有容量的日志拒绝重置。可读取的满日志仅在当前页修复/清理成功、lease 有效且无未完成 64 关联批次时允许重置；其他页或 worktree 有证据、历史扫描不完整时须先检查，再额外传 `--acknowledge-commit-link-loss`。修复后清理失败设置
`commit_links.cleanup_incomplete`，保留已提交的 catalog 修复收据。`session show --commit-page`
有界反查，空证据也标 unknown，均不改签名 commit。Cloud refs-only metadata
不含关联表或 journal。

### Codex 索引对账的只读观察（CX-22）

`agent doctor --codex-index-backup PATH [--codex-index-page N]` 不新增
trace span、事件账本或持久采集状态。JSON 的 `data.codex_reconciliation`
和 human 输出只给安全 ID、状态与页计数，不渲染 source 正文。跨 helper 的失败原因使用
固定 enum，禁止把 SQLite 错误、路径、标题或 provider edge 文本作为日志。
CHECK 执行在私有副本中禁用，任何 schema 生成列在 quick_check 前拒绝；
仅验证所需结构/字段，不宣称证明整个 provider DB 的业务约束。

source、catalog、metadata、stream 使用同一绝对 deadline；tree/manifest 解压证明字节
与 metadata 共用一次 8 MiB allowance，证明失败不退回已经读取的字节；退出前 join worker 和关闭事务。
内存/对象预算不足为 unknown 或 unavailable，partial/pending/erased 不折算为缺失。
无需修改 CI：新增用例均 `test-live-agent` + `--ignored`。
用法、分页/窗口、作用域和资源边界见[命令文档](../../commands/zh-CN/agent.md#从已关闭的-codex-索引备份对账cx-22-开发中)。

CX-22 本机非 SHA-1 回归暴露的 checkpoint helper 格式错误仍按既有写入失败类别
处理；格式通过同一 private request 显式传递，不增加 span、正文或路径日志。
修复后需重试实际采集/import；只读对账不会推进先前 pending 的写入。

AliasAmbiguous 的纯词法候选键使用 NFC/大小写与 macOS Data 前缀归一，
只影响 unknown 候选计数；Proven 仍须原严格 root 前缀和 no-follow 目录证明。
无法识别的 root 外 symlink 拼写不属于此报告的可证明范围。

CX-22 的 reason 是固定 snake_case key（含 scope_root_unproven/response_inconsistent/
row_invalid/budget_exhausted），不输出 Display/底层错误正文。Libra catalog 坏行单独
unknown；provider index 坏行/形状令整个 section unavailable。实际 retryable 与旧
retryable_error 字面值均只作为 pending 证据；quarantined 和无 session 的 committed
identity 为 unknown。ordinary stream 按已证明的 manifest OID 列表，不按文件名猜角色。

Schema, migration and integrity refusals use `schema_unsupported`,
`migration_unsupported` and `integrity_failed`. Invocation scope, worker and
transaction failures use `scope_unavailable`, `worker_unavailable` and
`catalog_unavailable`; other catalog/scope failures use
`scope_or_catalog_unavailable`. Catalog deadlines and typed work-budget errors
use `budget_exhausted`. Unclassified backup IO errors use `backup_unreadable`.


### Codex 完整索引补导的观察边界（CX-19）

用户面见[命令合同](../../commands/agent.md#codex-full-history-index-backfill-cx-19-development)。
只记录安全结果与固定reason_key：whole失败018；erased019 skip；无scope/坏source020；
catalog pending/unknown/预算018。existing为catalog事实，不作完整source或thinking声明，
partial仍保留真实durable进度。源路径和SQL错误不跨helper作日志，不输出thinking正文。

Index路径shape门在任何reader派发前执行；合格rollout叶仍需原descriptor/header/cwd及
当前权限。root pin的重验使用原120s command预算，index阶段2s不重锚整条导入期限。
Libra catalog同snapshot结束后才进入现有import链；不添加第二导入器、持久cursor或表。
完整历史不应用Recent七天过滤；thread/edge读取前合计文本1MiB，响应4MiB失败不报零缺失。

索引的edge只在helper/parent投影验证两端当前scope Proven，command不消费为关联，也不
据此继承parent同意或读取child；child独立导入与既有显式session路径同义，后继CX09处理
内容物化与去重。新增测试均feature+ignored本机only，不增加CI入口或日志文件。

CX19 root proof在逐项阶段失效时，停止后续源读取并保留当前批次已完成结果，
未尝试slot可在018 failures中追溯，details携带固定reason_key。catalog begin/tombstone
查询故障也不得丢掉已提交slot。scope目录4096项或memo1024项耗尽可能逐项020，
不将其误称foreign；完整备份制作与live sidecar限制见命令指南的Python SQLite只读源backup API示例。

pre-loop catalog snapshot错误与mid-loop tombstone错误分开报告：前者无成功批次，
后者保留此前进度。备份示例在source打开前不创建目标，并清理自己新建的失败目标。

### Codex 子源提示的临时传输边界（CX-31）

入口的 `SessionHookEnvelope.extra` 只在解析期间保留原字段。
`CaptureEventContext` 继续只携带已绑定的 session、cwd 和 runtime scope；
`narrow_envelope_from_capture_context` 继续清空 transcript_path 与 extra。
不能用这个窄 envelope 重新推导原始子源提示。

runtime 从同一次选择的 `LiveCaptureBinding` 取得窄
`ChildSourceHintPolicy`，在读取 stdin 前核对 provider name/kind。
ingress 在 scope 绑定成功、原 envelope 丢弃前调用纯提取方法，将
`UntrustedChildSourceHints` 作为 command/Parts 的独立字段移动。
提示及其 payload 不实现 Clone、Copy、Debug 或 Serialize；它们不进入
生命周期 metadata、catalog、traces、诊断 journal 或日志，也不改变原事件
identity/dedup 的输入（原 turn_id 的 HMAC 规则保持）。

Codex SubagentStop 的 agent_id/agent_transcript_path 分别是必需的 child
ID/候选路径，原 transcript_path 是可选 parent locator；不能互相替代，也不能
把 root session_id 当 child ID。turn_id 可缺失，缺少它不证明轮次。
Stop/SessionEnd 只提取可选的 current-thread transcript_path，忽略 child
extra；current thread 不一定是 root。其它事件或 provider 默认 Absent。
extra 字段只接受 JSON string，显式 JSON null 也视为非法；非法或超限的相关字段产生 Unavailable，
回调仍可按既有规则保存普通父内容/边界。ID 最多 64 bytes 的 ASCII
字母、数字、下划线或连字符；每个路径最多 4096 UTF-8 bytes、无 NUL，
总提示最多 8320 bytes。空路径或仅空白路径也无效。这里只做有界复制，不做文件读取、stat 或路径归一。
候选值即使与 root ID/parent 路径相同也不在此认证或排除；CX09 必须独立证明 lineage。

pipeline 将提示借给 `LiveSubagentDiscovery::discover_with_hint`；其默认实现
委托原 discover，保持既有 provider 的发现行为。CX31 **没有启用 Codex
subagent_discovery**：本机 recording wrapper 证明 Stop/SessionEnd 的
lowering→Parts→discovery helper 传输；SubagentStop 目前只证明 Parts
保留候选，真实 boundary consumer 属于 CX09。提示不是读取授权或 lineage
证明，也不等于已经采集 child thinking。import、doctor 和终态恢复没有原
回调的临时提示，后续仍需从各自的 scope/session 事实有界发现。

仅本机测试（feature + 显式 ignored，永不纳入 CI）：

```sh
cargo test --locked --features test-live-agent --lib codex_child_hint_ -- --ignored --test-threads=1
cargo test --locked --features test-live-agent --test codex_capture_local_test codex_child_hint_ -- --ignored --test-threads=1
```

CLI canary 使用当前编译的 Libra 和真实 stdin hook，开启 trace 并通过现有
`/dev/fd/2` 在内存收集输出，检查 catalog、解压后的 traces 对象、边界
metadata 和运行时 journal。它不创建日志文件，不调用模型或证明真实模型采集。

## Codex child projection metadata (CX-09 development)

CX09 的 helper-owned 子内容投影保留经凭据扫描的原 JSONL thinking、opaque
及未知字段；目前 discovery/live/import/精确 link 接线仍在开发，不能把此
投影解析器视为已经取得真实 child checkpoint。Codex child discovery
capability 仍未开启。

固定 Codex 0.162.1 源码在 response completed 后、Stop hook 前持久化
`token_usage_record`。该记录必须匹配已验证的 child `thread_id`、root
`session_id` 和正文已经出现的最后一个 `turn_context.turn_id`；它不能建立
或重绑 turn，`root_turn_id` 也不能拿来替代 child turn。合法 usage 不会令
完整子正文误报 partial。`world_state`、`security_risk_score` 是另外两个
已知 snapshot kind，如有显式 thread/root/turn 字段同样核对；原始字段和
计数照常保留，不在此重新计算 usage 或汇入父会话。

闭合集合以外的 kind（包括 `compacted`、`retained_context`、
`inter_agent_communication` 及其 metadata、`realtime_item`）继续保留为
ordinary partial，缺失/矛盾身份、坏尾和未知 kind 都不能提供关联证明。
只含这三个 metadata kind、没有内容的文件也不能冒充 thinking checkpoint。
这是同一授权快照的观察条件，不是 native 认证或轮次完成证明。

本机回归覆盖 Stop 前 usage、根与子 turn 不同、snapshot 原字节、身份冲突、
缺字段/坏型/超长、metadata-only、无 context 及未知/context-bearing kind：

```sh
cargo test --locked --features test-live-agent --lib codex_child_content_local_tests -- --ignored
```

这些合成测试全部 feature-gated 且 ignored，永不加入 CI；真实系统宿主的
flush、子 checkpoint、default export 和关联率仍须单独验证。

CX09 的子内容独立持久化后，Root 暂不允许 Codex source 进入旧父会话聚合。
普通路径返回 None，期限路径仅计算可聚合 source；两者都不把未消费的
Codex child 广告为父 usage/source/partial warning。Claude 原 snapshot 和
usage 路径保持。此隔离不删除独立 child checkpoint；Codex 父子 usage/coverage
归属留给 CX26。对应本机 feature+ignored 回归命令：

```sh
cargo test --locked --features test-live-agent --lib codex_child_parent_extraction_ -- --ignored
```

CX09 discovery 的私有 query 使用 Boundary、Parent、Import、Recovery 四种闭合
selection，复用原 killable helper 和 configured provider roots。原 Claude None
request/reply 无新字段；Codex 才携带绑定、协议 echo 和全部额外读取费用。
回包的 raw bytes 加所有 header、parent、被拒候选、重复版本和 header recheck
读费，必须等于总 provider IO，并受同一总预算约束。无 query 仍严格要求
raw 等于总读费，不能借新格式绕过旧约束。

读取先以完整有界 header 检查 cwd，再检查 thread/root/parent、目录布局和
rollout 文件叶，之后才读正文；明确属于其它 cwd 的旧 header 被排除，
own-scope 未知格式保留 incomplete 诊断。raw header 最多 1 MiB，容纳合法
base_instructions；IPC control header 仍最多 64 KiB。每次 body 读取预留
header recheck 费用，同一 descriptor 的 header/length/mtime 变化拒绝或
标 partial；文件/目录链接和非普通文件不授予正文读取。

Boundary 先处理直接 child 提示，扫描时按请求 child ID 过滤文件叶；父文件
只读取并复核 header 身份，不要求父正文完整、无并发追加或小于 1 MiB。
Parent/Import 将已验证 spawn 候选前置，仍保留结构 fallback；目录日期按
新到旧访问，active 先于 archive，所有退出路径均保持排序。目录最多
4096 entries、depth 4、accepted source 最多 16、总实读最多 16 MiB，
parent 的正文候选扫描最多 1 MiB。达到 source 上限后仍允许已知逻辑 child
的 archive 版本合并。有效 prefix 取较长快照；已观察到的非 prefix 冲突
在本批次内保持 partial/no turn，第三份 prefix 不能抹掉冲突，原文件不改。

显式 child locator 不在授权 root 或最终没有找到该 child，必须 incomplete。
缺 parent 文件仍可保存自身 scope 与 requested selection 成立的 ordinary
partial；已证明 parent 的 root 与 child 矛盾时，不读取并归属其正文。
Recovery 的 complete 仅描述所读 bytes；它没有 live turn/hint，不能生成
boundary association 或 native 认证。

Codex 的工作期限在 spawn 后采样，并从原窗口预留输出传输和父端解码时间。
optional absolute Unix 上界覆盖冷启动/解码的相对计时偏移，wall 时钟先于
monotonic 采样，调度停顿只缩短工作窗口；原父端 monotonic kill deadline
仍是硬上限。旧 helper 未回显 Codex 协议时，不能空成功。

```sh
cargo test --locked --features test-live-agent --lib codex_child_discovery_local_tests -- --ignored --test-threads=1
```

这些本机测试含 owned functional roots 和合成 private helper，不是系统
Codex、模型或 checkpoint/default export 验收。Windows no-follow 实现复用
现有 pinned helper；Windows 路径 casing/verbatim aliases 和真实宿主仍待
平台验证。当前 provider capability 仍未启用，后续 writer、claim/link、
receipt gate、live/import 和恢复接线仍须完成。

已验证的 parent hint/fallback 路径在同一有界扫描内标记 visited；它不再
重复占用 child source quota，同 child 的独立 archive 候选仍可比较 prefix。
没有 helper 的 Codex query 必须 unavailable/incomplete、零 provider IO；
Parent/Import 的 parent 扫描 partial 时，即使未返回 child 也不能宣称 complete。
未知而未读的其它候选在 source 上限时仍可保守地令结果 incomplete。

CX09 writer 在原Root保留完整projection的已验证binding，不经旧五tuple丢弃。
Codex content 的通用 subagent_session_id 在metadata/catalog均为NULL，
source_identity单独保留root/parent/child及raw_byte_count，不是边界授权。
新写与 unchanged replay 均不按 child ID 猜配既有边界。Root 仅从本次 live
投影的 observed turn 和当前 idle claim/revision/digest/CP 铸造私有、不可序列化
的关联证明；导入、partial、reserved（包括已过期）及无本次 turn 都不产生证明。
同一 SubagentEnd 的 typed hint/context 进一步绑定 event UUID 派生的 boundary。
边界写者先运行原 checkpoint companion，再在同一事务复查 scope、capture
incarnation、当前 revision/digest 及 boundary 的 traces/tree/metadata OID，
只更新尚未关联的精确 content link，不覆盖另一边界。scope/epoch、数据库或
deadline 错误会回滚这次边界事务，先前已耐久的子正文保持；revision race 则
保持 unresolved。失败批次保留已写计数但清除关联证明。组件测试使用真实 owned
对象库和合成 boundary ctx，不能替代完整 traces CAS 或真实宿主验证。

纯 provider selector 将 SubagentEnd 分派为 Boundary、SessionEnd 分派为
RequiredTerminal，其余使用 ParentOnly；默认 provider 保持 ParentOnly。
Codex discovery capability 目前仍关闭。既有 boundary 的晚到数据重放已接通到
实际 pipeline；RequiredTerminal gate、恢复/stored import 入口及完整宿主验收
仍待完成，不能宣称公开支持已完成。

晚到重放只使用当前 SubagentEnd receipt 的私有 catalog fence：scope、session、
action、capture incarnation 必须匹配，receipt 的 reserved_revision 还必须等于
当前 session sync_revision。SessionStart 可能保留 namespace，不能只凭
incarnation 接受旧回调。已完成 receipt 的 AlreadyApplied 分支会重新发现/保存
合格子源；pending receipt 对应的 checkpoint 已存在时也会消费 fresh proof。
没有当前资格的旧已完成回调不启动 provider IO。采集期间若新 action 抢先提交，
最后关联事务拒绝旧 fence，但已经保存的子正文不被删除。

Root 在短 preflight txn 结束后进行发现与对象检查；在原 host/local 八秒取 min
的同一 deadline 内验证旧 boundary 的对象、traces reachability，再于 writer txn
重查 receipt/revision/epoch、ref head 与精确 OID，复用 unresolved-only 更新及
最终 paired deadline authorization。不会重新打开 receipt、重复追加 boundary，
也不会修改原 boundary 的 transcript/metadata/tree/traces。其 metadata 描述原
采集时刻，后续关联以 link 表为准；新增子正文 revision 可保存并关联同一边界。
旧 boundary 对象损坏时拒绝关联，已取得的新正文仍独立保留。

此前发现的同步 publication guard 等待缺口已由 CX32 的 opt-in async
shared_until 及 CX09 的消费接线前滚：eligible Boundary/RequiredTerminal 和
其晚到重放共用原 host/local paired deadline；legacy ParentOnly 仍使用原策略。
六项本机维护竞争测试覆盖初始/重放/终态等待、释放后的真实正文出版、原提交
期限，以及 child cap 耗尽后仅使用原 host 剩余窗口保存 partial boundary。
原 shared API 不借此重写。本机通过只证明这些场景，不承诺任意嵌入式调用有界。

固定 0.162.1 将新轮次开始持久化为 task_started（兼容 turn_started）。新的
开始记录会使上一 turn_context 失效；开始记录自身不能建立关联轮次，须等后续
turn_context。正常 start→context 可关联，坏型/缺失 turn 保留 ordinary partial；
这些情况都不会删除已取得的 thinking。root_turn_id 不能替代 child turn_id。
旧Claude codec/metadata及CID行为保持。仅本机回归：

```sh
cargo test --locked --features test-live-agent --lib codex_child_writer_ -- --ignored --test-threads=1
cargo test --locked --features test-live-agent --lib codex_child_association_ -- --ignored --test-threads=1
# Replay acceptance uses the current CLI's real object/projection helper processes.
cargo build --locked --features test-live-agent --bin libra
cargo test --locked --features test-live-agent --lib codex_child_replay_ -- --ignored --test-threads=1
```

这五个 replay 用例使用 scripted authorized child source、真实 ingress lowering、
pipeline、owned SQLite/objects、traces CAS 与当前 CLI helper，覆盖晚到正文、
内容增长的新 revision、幂等、已有 CP 的 pending receipt、SessionStart/并发 action
抢先及损坏旧 boundary；不是系统 Codex 事件、原生 discovery 或 default export
证明。仅本机 feature+ignored，不能据此提前勾选整卡验收。


## Capture maintenance shared acquisition (CX-32 development)

`MaintenanceLock::shared_until(storage, deadline)` 是 crate 内 opt-in async API，
要求启用 timer 的 Tokio runtime，传入 std::time::Instant 绝对获取截止。过期/竞争超时返回 None，IO 或身份冲突
返回现有 Err；None 不能作为出版许可。已过期调用在 open 前返回，不新增文件
或 process depth。成功 guard 保持原 RAII 生命周期，不是自动到期解锁的 lease；
消费者仍须在最终事务核原 paired deadline。

等待只使用 try_lock_shared 和 min(10ms, saturating remaining) 的 Tokio sleep。
每轮重核 named/opened LockKey 后再尝试 join process hold，避免等待期间出现的
旧 inode 缓存绕过 pathname 检查；OS try 成功后也重新核身份。并发登记沿用原
atomic insert-or-join：短 LOCKS guard 内只查改 map/depth，已有 entry 不覆盖，
多余 fd 丢弃；FS/metadata/try 与所有 await 均在 registry mutex 外。取消等待
释放尚未登记 fd，不产生 detached task 或 debug publication-barrier markers。

原 shared/try_exclusive/exclusive_or_refuse 与旧九个 unit case 字节不改。此 API
复用原 open_lock_file/lock_key/replacement 规则，保留 symlink aliases，不宣称
no-follow。Unix 的 inode 检查有本机证据；其它平台继承原 canonical-path fallback，
本轮没有 Windows runtime 证明。锁等待有界不等于任意 FS open/metadata 的绝对
实时保证。exclusive join 仍是原process级重入，不是task级排他；调用者不能在同进程中并行删除与出版。实际CLI runtime启用全部driver（cli.rs），capture/recovery与gc/obliterate/agent clean是各自单命令进程；不为库嵌入并行删除新增保证。CX32已通过源码审查、八专项、严格lint及本次完整回归取得本机source-qualified。CX09现在仅在原pipeline消费：eligible Boundary/RequiredTerminal publication与AlreadyApplied边界重放使用shared_until；legacy ParentOnly保留原策略。锁等待与后续子采集共用同一host/local八秒min的paired deadline；获取锁超时不取得guard、不进行source IO、不发布当前checkpoint，原终态pending finalizer保留。独立boundary提交优先使用原host pair：local child cap耗尽但host仍有窗口时，允许耐久partial/unresolved边界；无host则仍用原local pair，不借None或新预算延长。晚到replay仍受同一child pair约束；所有最终事务核其被选定的原pair。此consumer及其本机回归当前验证中，不能先称整卡锁缺口已验收；child gate/recovery/stored和真实宿主/export仍待。

本机八项实锁专项使用 owned raw-exclusive fd、current-thread ticker、独立线程
watchdog（先释放 blocker 再回收）、取消、过期、重入、替换和双线程八轮计数。
双线程八轮验证的是计数与锁存活，不强制OS try成功后的特定race分支。替换相关两项仅 Unix；不将这些用例作为跨平台运行证明。全部 feature+ignored，
不新增 serial/registry/CI/target。

```sh
source .env.test && cargo test --locked --features test-live-agent --lib capture_maintenance_ -- --ignored --list
source .env.test && cargo test --locked --features test-live-agent --lib capture_maintenance_ -- --ignored --test-threads=1
source .env.test && cargo test --locked --lib internal::maintenance_lock::tests:: -- --test-threads=1
```

源码审查、严格 lint 与共享 helper 的新完整门仍须独立通过；局部绿不能代替
CX09 的 child gate、恢复/stored import、真实宿主及默认 export 验收。


## Child checkpoint completion gate (CX-09 development)

子内容 gate 位于原 capture_catalog_receipts_v1 ledger 内。带 gate 的 pending
terminal receipt 使用 version 2；无 gate 的收据保持 V1 字节兼容。只有该收据
要求已结算并完成后才移除 gate、canonical 回 V1；其它 pending/quarantined
gate 不清。旧 deny-unknown reader 拒绝整条 V2，不会忽略 gate 后继续完成。

记录仅保留 Preparing 和最多16个排序唯一的 source/subagent-hmac-v2/ commitment
及正 minimum_revision；gate ≤4 KiB、带 gate 的 metadata ≤1 MiB，原128收据
上限不变。没有路径/native ID/正文。ChildGateCapacity 不允许裁掉未结算要求。它只表示当前编码/入场容量不足；
持久行的格式、控制上限或总字节界损坏统一为 MalformedReceiptLedger。
带 gate 的 closed import/cloud metadata 也检查原始 JSON 的 1MiB 上限，
未知 ledger version 不能由 canonical encoder 悄悄降为 V1。
既有 quarantine/manual guidance 与 scope/action/revision 冲突优先于 child pending；
重新入场仅更新持久行本来的 metadata，不带入本次 ingress 的临时装饰字段。
本机测试另用仓库完整迁移 schema 验证 leaf SQL，仍不代表物理对象或 native 正文证明。

main/expired terminal 都只为 RequiredTerminal 且 discovery port 可用的 binding
标记 request；真实 Codex port 仍关闭。catalog 在原 reserve 事务写 Preparing，
pending/adopt 返回前安装或重新设 Preparing，保留原 action/reserved_revision
和全部旧下限。with_effective_action 保留 gate 意图；ParentOnly 不解除 gate。
Snapshot NotStarted 可以保存 provisional pending，不能取得完成许可。

complete/finalize/durable proof/直接 durable recovery 的实际完成路径，在原
scope/action/revision fence 后复核 Preparing 和每条要求：V2 claim idle、
无owner/lease/attempt、current revision达到floor，current CP/revision/digest
一致且属于同parent的subagent row。新revision可满足旧floor，不是boundary
exact turn/revision关联证明。过期reserved和SQLite TEXT revision均不放行。
最终writer中只做有界SELECT，不执行provider IO、不写claim。未满足返回固定
ChildCheckpointsPending，不能由Durable/expired policy变成Complete/quarantine。
SQL关系检查不证明对象存在；Root仍负责对象/ref实际耐久。

codec/SQL/admission slice已通过本机门；补充修正后的当前源码须由新收据覆盖。
live_checkpoint 的 child_checkpoint_wait_error 只按类型识别两个 child wait 错误，
沿标准 source 链并额外检查 coordinator 的四个非 source cause/finalizer 字段。
入场、no-checkpoint/covered settlement 与实际 checkpoint 错误保留 typed cause，
terminal election/durable replay/coordinator 的 wait 直接留下 lease 过期，
不做失败记账或 abandon；错误仍返回调用方，不报告 checkpoint 成功。
pipeline 在通用失败记账前识别同一错误。 Root 的预算分类还沿完整 typed error chain 识别 catalog DeadlineExceeded，覆盖 enrollment/finish 的截止边缘；scope、数据库和 child pending 不冒充超时。partial child revision 允许满足数据下限，
这不证明 native 完成；quarantine 的 fake completion 同样拒绝推进。

Root 已在原 live checkpoint 入口接入 opaque preparation fence（scope/action/reserved revision），
容量/floor enrollment、Preparing 收尾及最终内容/失败清理复核，当前为未验收源码。
required 调用必须携 caller 已建立的 paired deadline，缺失不另造窗口。
先在同 writer 预留控制容量，再 reserve claim；同 key 合并 max floor，容量满仅移除
同事务普通 leaf query 已证明结算的旧要求，未结算项不截断。reserved 的下一尝试
下限为 revision_cursor + 1，因为 cursor 只在提交时推进；旧 current 不能满足它。
Inflight、Unchanged 和 stale-proof probe 也保留已登记控制，而非随只读 probe 回滚；同 floor/key 重投不重复 UPDATE metadata。
已观察的新尝试即使后来过期且正文未变，也写一个新 revision 满足原 floor。
完整有界 pass 才清 Preparing，失败和 ProgressError 保留已触及的要求/已耐久数据。
新 SessionStart 推进 revision 后，旧 fence 不能 reserve、清理 claim 或提交 child；其精确 owner/fence 的旧 reservation 留待原 lease 到期。相同 action/revision 若被同伴完成 Preparing，则返回 typed child pending，不能误作 scope 变化丢父 ordinary checkpoint。
Root 关系证明继续有界，physical 对象/ref 耐久仍由原内容 writer/unchanged proof 拥有。

stored discovery 现有独立的 typed selection：ImportCurrent 携可选当前 parent
locator，TerminalRecoveryRoot 仅选择原 root；显式携 caller 的 byte/source 限额和
原 deadline。默认实现零 I/O、固定 unavailable/incomplete，不委托会丢限额的
legacy discover；Claude override 仍调用原 bounded discovery，wire 无 Codex 字段。
Codex override 复用同 Root/helper，但注册的发现 capability 继续关闭。

两条 import ingress 改按同一 registered binding 选择 stored port；最终内容写者
按 Root 已验证 source 集合执行，不再有 Claude-only 写入门。command 仍先预留
整个 allowance，成功按实读退款，失败不退未证明的 I/O，Codex 失败携固定 partial
诊断及已收费 allowance（该值不是成功实读测量）；library 保持原 16 MiB/16-source
上限。zero-source incomplete 保持 durable import identity partial。Codex import
遇活跃 child owner 时保留其 lease，计入 skipped_inflight 并继续其他来源，及时把
identity 记为 partial，不沿 live 等待循环耗尽整个命令预算；live 原等待及 terminal
gate 不变，Claude 原规则不变。历史来源永不请求 boundary association。
通用架构守卫只允许两个 import ingress 与同一 Root recovery driver 调用
for_stored，不另建 provider registry。Root 从原 Recovery token 核对 action、
reserved revision 和当前 scope/epoch。恢复 mint 只读 fence：已经结束准备的
gate 不会重新设置 Preparing；新 floor 仍在 child reservation 之前同 writer
原子登记，未结算项单调保留，不重置 finalizer policy、attempt 或 revision。
live 严格 fence 的 Preparing 要求不变。legacy 和已结算集合不选 provider。
恢复仍用当前授权 roots、原调用预算与 16 MiB/16-source 上限，没有新增后台开关。

共享恢复 driver 已接入原 recovery/doctor，以及自动 worker 的预算隔离判断之前，
当前修正待本机验证。availability 与 incomplete 分开：可用环境的有界部分结果
（含目录、字节或来源上限）仍保存正文并结束准备；没有 observed claim 的部分
结果不凭空创建要求。缺 helper/root/port 时保留调用前的 Preparing 值，不能让
原来只等待 floor 的 receipt 多出全扫描条件。recovery 遇 busy owner 只登记
相应 floor、跳过并继续，既不强抢 lease，也不耗尽预算等待；过期 owner 仍走原
takeover/content revision。结束成功的有界 pass 后复核已登记 leaf/floor，
不是要求完整扫描所有历史。原 Preparing=true 的不可用环境仍可保持 pending；即使该次返回非空、已验证的正文，也只保存正文和 floor，不清 Preparing。live 与 recovery 都以 typed availability 控制结束准备，不能用 sources 是否为空替代。 live consumer 的发现错误和无剩余deadline回退同样必须标为Unavailable，不能经Default误作Available。
恢复不携 hook turn 或 boundary hint，不制造历史 association。

recovery 的内部结果在 RetryLater 之外保留 waiting_for_children 原因；
doctor 对此显示 repaired=false、manual_required=false 与固定原环境重试提示。
这不是完成或修复证明，也不承诺后台必达。doctor 前置 child pass 与后续 artifact
replay 复用同一 paired deadline，不通过手动 replay 再开一个窗口。
stored 接口八项本机证据为 run30396（8/8、2.70s）；这是此前 stored 切片，不代表当前整卡验收。当前十一项CLI覆盖live/import/partial/default-export/doctor/replay、晚到边界精确关联、nested/archive和无效候选旁有效sibling；系统宿主结果见本节末尾。child 等待不替换原 artifact 修复类别；原 Manual 的调用至多准备子数据，结算后保持 manual_required=true 并要求刷新诊断，不能因此新增 replay/quarantine 权限。
Codex 私有 reply 只增加可选 typed availability；Claude 原 wire 不带此字段，
保持逐字兼容。旧 Codex reply 的未知空 partial 保守视为 unavailable，
已有已验证正文仍可保留为部分数据。availability 本身不是读取或关联授权。
同 writer 的 artifact 隔离再次检查 child gate；重新 pending 的候选不被隔离、
不伪造进度。源码审查核出的固定五项窗口问题已按设计PASS在原 queue owner 改为同scope最多16项快照，原最多五次实际artifact尝试与paired deadline保留；本机真实worker单调用已验证32 catalog/16 admitted headers中，14条实际reserved claim/floor等待保持不变、1条可用child正控制和第16条legacy artifact都保存/结算；仍使用原2秒paired batch/至多5次artifact尝试。此有限fixture不承诺一般后台必达。已记录 floor 的原 source 被删除/不再能
发现时，即使 owner 过期也可能持续 pending；重试不会重建已删除输入，旧正文
仍保留，需要找回原源或另行检查。
当前Codex发现能力已在原registration启用，属于未提交的本机候选；不能称整卡或真实模型数据目标完成。fake无child叶数据库，
只允许空的已准备集合，不能合成child结算证明。所有新增验证feature+ignored，仅本机。

当前provider纯completion policy按固定SDK ThreadId的UUID解析形状选择必要终态门，
旧label raw callbacks保留原ParentOnly live路径，不发起新增child discovery；
stored port不受该live谓词限制，公开selector仍执行原有校验；UUID形状不是native/source认证。
完整import正例使用当前SessionMeta的显式session_id=root和观测spawn边；
缺parent/边的已验证child内容仍保存并标partial，CLI继续按原LBR-AGENT-018返回部分进度。
provider环境不可用时保留旧Preparing；仅恢复空root且父源仍缺时可部分结算，不额外要求恢复父file。
Codex managed父checkpoint即使零child也会保留不完整发现的固定partial提示；
此行为通过原discovery port的纯opt-in资格启用，默认false、仅Codex为true，
Claude旧managed metadata保持。deadline路径只传coarse bool，保留原固定
deadline-bound extraction omitted child source aggregation提示；
该提示现在也包括零源的不完整发现，不等于发生timeout。
非deadline路径仍用既有安全warning列表，不把provider路径/原错误放进helper。

根header兼容固定SDK SessionMetaLine的legacy missing-only session_id=id规则，
只在没有parent_thread_id的已验证根上回退；显式null/错型/空值仍拒，
child缺root不从调用hint或自身id猜测。descriptor/cwd/作用域验证不变。
本机已覆盖两次持续缺root失败→仅空root恢复的同action结算负/正对照，
以及Stop和SessionEnd的完整零child无partial/无omission提示。

Codex child正文digest不再随live/import/recovery的role partial判断变化；原字节、
malformed-line计数、实际partial metadata与当次observed-turn proof仍各自保留，Claude旧hash不变。
真实checkpoint失败/冲突不会被finalizer附带的child wait替代；
Retryable/PendingCleanup可记录非完成进度，Durable/CommitTerminal/Quarantine仍检查leaf。
因此达到原attempt/window隔离边界且child未结算时，隔离本身仍会被阻挡并保持pending，
不能将这一情形概括为所有错误进度都已耐久记录。

```sh
source .env.test && cargo test --locked --features test-live-agent --test codex_capture_local_test codex_child_content_ -- --ignored --list
source .env.test && cargo test --locked --features test-live-agent --test codex_capture_local_test codex_child_content_ -- --ignored --test-threads=1
source .env.test && cargo test --locked --features test-live-agent --test codex_capture_local_test codex_child_recover_worker_reaches_sixteenth_ -- --ignored --test-threads=1
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_error_progress_ -- --ignored --test-threads=1
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_gate_ -- --ignored --list
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_gate_ -- --ignored --test-threads=1
source .env.test && cargo build --locked --features test-live-agent --bin libra
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_prepare_ -- --ignored --list
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_prepare_ -- --ignored --test-threads=1
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_recover_ -- --ignored --list
source .env.test && cargo test --locked --features test-live-agent --lib codex_child_recover_ -- --ignored --test-threads=1
source .env.test && cargo test --locked --features test-live-agent --lib codex_stored_ -- --ignored --list
source .env.test && cargo test --locked --features test-live-agent --lib codex_stored_ -- --ignored --test-threads=1
```

### CX09 macOS native smoke and current local checks

系统安装的 codex-cli 0.162.1 在独立临时 HOME/CODEX_HOME/仓库中实际运行
gpt-6.1-sol/medium，并创建一个真实 child。当前编译 Libra 的 agent enable
生成十二事件及十二信任项，未绕过 hook trust，也未修改系统 Codex 配置。

默认摘要设置首次只得到 opaque。显式在临时 config.toml 配置
model_reasoning_summary = "detailed" 和 model_supports_reasoning_summaries = true
后，R3 实际 child 返回可读 summary 376 字符及 encrypted_content 2444 字符；
默认 checkpoint export 解码 JSON 后，两者都逐字符串相等。模型 exec exit0，
父会话 stopped；1 content claim、2 content revisions、6 checkpoint（2 committed、
4 subagent）已写入。两版来自会话增长，不是相同字节跨角色重放。真实 child
仍 partial/unresolved，resolved link 数为零；此结果证明普通数据取得和保留，
不证明 native 来源、全部结构完整或真实宿主边界关联。

第一次对可读摘要的原始文本搜索失败没有证明产品丢数据：JSON 中的换行转义
必须先解码再比较。所有临时源及认证副本随功能夹具清理；系统 config/hooks
和生产输入摘要前后相同，没有额外保存报告/日志。摘要配置请求不保证每条
reasoning 都返回正文；返回 opaque 时继续保留它。

当前本机 127 child 私有用例、11 CLI child用例、8 stored用例已通过，
默认九target原219项、旧pipeline48项、架构65项和docs34项也通过；
fmt及default/all-feature严格Clippy已通过。这些是本机结果，不代替当前整卡
完整回归、六文档/网站最终审查或发布门。新增/修订Codex用例仍feature+ignored，
绝不加入CI。官方选项见
[Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference)。

### Legacy live compatibility after the first CX09 full run

The first final full run failed only the original default metadata oracle:
a non-UUID legacy callback gained an auxiliary child-discovery warning.
The Codex provider now uses one pure UUID predicate for both completion
selection and live child discovery. A legacy live label returns the same
empty Available result as the pre-registration path; it performs no new
child dispatch. Root descriptor/header authorization and all UUID native
calls remain unchanged. Stored Import-current and Recovery-root do not
use this live predicate; this does not broaden public selector support.
In particular, public --path import still requires a UUID filename, while the
stored port keeps its existing bounded identifier/query validation.

The shared pipeline can still emit a fixed omission warning when its
discovery window has already expired before consulting the provider,
including for a legacy callback, and its managed incomplete-extraction flag.
This known deadline diagnostic difference
is retained rather than hidden. It does not grant a source or association.

Two new feature-gated, ignored local cases verify provider dispatch and
the actual legacy CLI metadata and unchanged invalid-filename rejection,
followed by import of supported UUID child readable, opaque and unknown fields. Earlier versions of these cases failed against the pre-fix source; the
revised assertions were not re-executed against that old source.
Post-fix focused/source/full validation is pending; the earlier 127/11/8
counts above belong to that earlier source snapshot. The old CI oracle
and its golden fixture are unchanged.

The post-fix 128-case lib family passed, and the original default metadata
oracle passed unchanged. The first 12-case CLI run passed eleven and failed
its new legacy import leg: the existing public --path selector rejects a
non-UUID filename before discovery. This was a test-premise error; selector
validation was not weakened. The local case now pins that existing rejection,
then imports a supported UUID parent/child to verify ordinary retention.
The stored-port unit covers both ImportCurrent and TerminalRecoveryRoot
without imposing a new ID predicate at that port. Current focused validation
has passed; the final full regression remains pending.

### Real TUI Snake smoke on the current source candidate

The R5 system Codex 0.162.1 smoke used current Libra binary
914df1db0077b015e90987f88bd05f922f6d187c1967657736b151dd1e0f3063
and temporary HOME/CODEX_HOME/repository. The installer created twelve events
and twelve persisted trust entries; hook trust was not bypassed. The
gpt-6.1-sol/medium model used explicit detailed summaries and summary support.
A real child implemented Python curses Snake. Compilation and --self-test
succeeded; a real PTY rendered score/control sequences and accepted pause,
restart, movement and q, then exited 0 without Traceback. This is a runtime
smoke, not exhaustive gameplay validation.

Child source contained three readable summary segments: 620, 533 and 445
UTF-8 bytes (1598 total), plus 8764 characters of encrypted_content.
All three full reasoning JSON objects, including unknown attached fields,
matched decoded default child checkpoint exports exactly. Three readable
strings and three opaque values also matched individually. One claim and two
content revisions were saved as the real source grew; the parent stopped.
doctor/status both returned successful structured output. Content remains
partial/unresolved with zero resolved boundary links; native provenance and
native association are not claimed. Global config/hooks and four production
input hashes matched before/after, and the temporary functional tree was
cleaned without saving reports or logs. Final full-card regression is pending.

The new provider contract fixture now lives in the Root-owned local test
module: the provider-port guard correctly rejected importing Root's test
override from observed_agents/live_capture.rs, even inside test code.
No allowlist or guard was relaxed, and production code did not change.
The common parent checkpoint path still calls Root with an empty child set
and validates its parent/workspace scope; these checks can propagate an
error even without a child claim. ParentOnly does not create a preparation
fence. This is not a guarantee that every legacy callback bypasses all Root
work, and no special case was added to hide those errors.

The production snapshot passed 128 distinct child cases, 12 child CLI cases,
the trace canary, the real recovery worker, 65 architecture guards, 34 docs
guards and the production unwrap guard. Strict default and all-features
Clippy both completed successfully. The unchanged original default metadata
oracle also passed after the production fix. R14's limited source/test/doc
closure review passed; it does not certify the final full regression.

The subsequent full default regression passed all 10,333 tests (23 skipped),
with all 2,081 input files unchanged during the run. A final VER-2 audit then
added three local-only CLI negatives: effective Unix permission denial and
import after restoration, a 17-child source set capped at 16 with partial
parent metadata, and busy-owner preservation followed by expired-lease
terminal replay. The expanded 15-case CLI family passed; the extra cases
were added after the full run and were not part of its test count. They
remain feature-gated and ignored. Production, the original default oracle,
CI configuration and public documentation were unchanged by this addition.
The limited test-delta review passed; final lint verification is recorded
in plan-20260904.md.

R5 production equivalence was checked in memory: undoing only the later
test insertion in subagent_content reproduced its R5 whole-file SHA
ea206151f2123932441cb03bf6422525a87b1d43089b5a15ab86f955d9358ddd;
undoing only test relocation/strengthening in live_capture reproduced
dea8248740e0e4ed60cdb379c31c7dff31caececab7bab35e0bc893ba496856a.
The pipeline and checkpoint files still matched their R5 hashes directly.
The feature set remains test-live-agent for the local helper, so the real
TUI smoke is not being reused across a production change. The default
full-suite build independently exercises the normal production feature set.

### CX-06 / CX-25 Codex ordinary attached data and legacy revision (2026-10-22)

The system Codex 0.163.0 local Snake run produced two committed automatic
checkpoints. Both default exports retained two source-equal nonempty
`encrypted_content` values and one readable summary (527 UTF-8 bytes); the
opaque values totalled 6192 bytes. The CLI used `gpt-6.1-sol` with medium
reasoning and detailed summaries. The source rollout, exported records and
checkpoint JSON were compared by decoded JSON value; this is ordinary
retention, not a claim of lexical ciphertext or native origin. The 10 Snake
unit tests passed. Doctor found two ref-reachable checkpoint rows and no
repair finding; the runtime diagnostics reported `may_have_gaps=true` despite
18 successful and zero failed runtime events, so that diagnostic remains
explicitly partial.

The Codex source projection requires a rollout leaf, matching `session_meta`
with supported writer version, current thread, valid turn and record ordinal.
Compacted `replacement_history` is indexed with no current-turn attribution;
source record IDs deduplicate replay. The caller supplies credential-scanned
ordinary bytes. Malformed, duplicate, foreign or unsupported records cannot
create an attached-field entry, while previously retained ordinary source
bytes remain. These new tests are feature-gated, ignored and run only locally.

For an old committed checkpoint, doctor scans the current scope and
ref-reachable catalog/tree pair. A strict normalized Codex turn plus
ordinary reasoning source record is required before planning a metadata-only
`codex_legacy_reasoning_revision`. Repair checks provider, current scope and
import tombstone in its transaction, keys the revision by checkpoint/content
SHA-256, and never rewrites old objects or mints a native artifact. The scan
is bounded to 64 candidates and 128 MiB of scan reads per page, with a 16 MiB
per-checkpoint cap. Repair may re-read under a separate 128 MiB page budget.
The operator passes the note's `--codex-legacy-after <checkpoint-id>`
cursor to continue; skipped or unreadable rows are not certified. No database
schema changed.
