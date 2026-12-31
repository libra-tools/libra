# Pi 1.12.0 捕获契约复审

- 复审时间：2026-12-31（UTC）。
- 复审对象：本机受管安装 `pi --version` = `1.12.0`；包版本也见 `package.json:2-4`。
- 证据根目录（下文所有 Pi 相对路径均以此开头）：
  `/Users/eli/.pi/agent/install/releases/1.12.0/node_modules/@earendil-works/pi-coding-agent/`。
- 方法：只读检查上述安装的文档、声明文件和 `dist` 实现，并与同机 1.10.0 安装逐项 `diff`/`cmp`。没有调用模型、修改 Pi 会话或改动 Libra 解析器。

## 总结

Pi 1.10.0 → 1.12.0 **没有改变 Libra 所依赖的会话格式、七个事件的相关 payload、会话 ID/目录规则或项目信任规则**，因此可以把 doctor 的版本基线升到 1.12.0。`docs/session-format.md`、`docs/message-types.md`、`docs/sessions.md` 与 `dist/core/extensions/runner.js` 在两版间逐字节相同；声明文件和实现的差异是工具 loadout、provider 默认值、会话名缓存及凭据收尾等无关改动。

复审另外确认了两个 **1.10.0 已存在、不是 1.12.0 新增** 的边界问题，列在文末；本次没有顺手修改解析或 live-source 代码。按任务约束，`observed_agents/pi_live.rs`、`authorized_read.rs`、`observed_agents/builtin/pi.rs` 均未改；最后一个文件头的 1.10.0 审计标注留给正在修改该文件的同事同步。

## 1. 会话 JSONL：假设仍成立

- **版本和 entry 集合不变。** 当前版本仍为 3（`dist/core/session-manager.d.ts:4`，实现 `dist/core/session-manager.js:11`）。`SessionEntry` union 仍恰好包含 `message`、`thinking_level_change`、`model_change`、`usage`、`compaction`、`branch_summary`、`custom`、`custom_message`、`context_edit`、`label`、`session_info`（`dist/core/session-manager.d.ts:17-128`）。这正对应 Libra `PiEntryKind` 的封闭表（`crates/libra-ai/src/observed_agents/builtin/pi.rs:503-558`），没有新增需要标 partial 的上游类型。
- **首行 header 与树链不变。** header 是首行 `type:"session"`，带 `version:3`、会话 `id`、`timestamp`、`cwd`，不属于 entry 树（`docs/session-format.md:49-75`）；构造实现见 `dist/core/session-manager.js:715-738`。普通 entry 继续使用 `id`/`parentId`，`parentId:null` 表示根（`docs/session-format.md:49-60,209-216`）。Pi 的 `_buildIndex` 仍跳过 header、按文件顺序覆盖 `byId` 并把最后一个 entry 设为 leaf（`dist/core/session-manager.js:756-765`），与 Libra normalizer 的索引及 disk-leaf 假设一致。
- **消息内容块不变。** assistant content 仍为 `TextContent | ThinkingContent | ToolCall`（`docs/message-types.md:119-140`）；thinking 的字段仍为 `thinking`、可选 `thinkingSignature`、可选 `redacted`（`:39-50`），tool call 仍为 `id`、`name`、`arguments`、可选 `thoughtSignature`/`namespace`（`:52-65`）。`toolResult` 仍带 `toolCallId`、`toolName`、text/image content、可选 `details`/`usage`/`nestedCalls`、`isError`（`:161-190`）。这些形状支持 Libra 将 thinking 独立保留、保留完整 tool call、按 `toolCallId` 配对及有界保留 `nestedCalls` 的现有投影。
- **原始历史与 context projection 的区别不变。** `context_edit` 只改变后续模型上下文，不重写目标 entry 的原始内容（`docs/session-format.md:139-147,224-248`），所以 Libra 不应用该 edit、保留原文仍是有意的原始历史投影，而不是漏解析。
- 两版 `docs/session-format.md` 和 `docs/message-types.md` 完全相同；`session-manager` 的实现差异仅为 `getSessionName()` 缓存及其失败回滚失效处理，不涉及上述格式。

## 2. 七个扩展事件：相关契约未变；一个既有 wire 边界

`ExtensionAPI.on` 仍公开全部七个订阅点：`session_start`、`session_shutdown`、`before_agent_start`、`agent_settled`、`turn_end`、`tool_call`、`tool_result`（`dist/core/extensions/types.d.ts:1262-1298`）。与 Libra schema 3 使用的字段逐项对照如下。本节简称 `types.d.ts` 指 `dist/core/extensions/types.d.ts`，`agent-session.js`/`agent-session-runtime.js` 均位于 `dist/core/`。

| 事件 | Pi 1.12.0 证据 | 与 Libra envelope 的关系 |
| --- | --- | --- |
| `session_start` | `reason` 为 `startup/reload/new/resume/fork`，`previousSessionFile?`（`types.d.ts:622-629`） | 字段名相同；缺省由模板转成 `null`。 |
| `session_shutdown` | `reason` 为 `quit/reload/new/resume/fork`，`targetSessionFile?`（`:684-690`）；实际 teardown 在 `agent-session-runtime.js:123-131,339-344` | 字段名相同；缺省转成 `null`。 |
| `before_agent_start` | `messageType` 为 `user` 或 `custom`（`types.d.ts:771-793`），实际在 `agent-session.js:1621-1650` 发出 | 与 Libra 仅把 `user` 当 TurnStart、跳过其他类型的规则一致。 |
| `turn_end` | `turnIndex:number`、`messageEntryId:string`、`toolResultEntryIds:string[]`，并经 `BoundaryState` 提供 `outcome`（`types.d.ts:837-842,878-886`）；实际 ID 收集和发出在 `agent-session.js:589-615` | 四个 Libra 字段都存在；`entries/continue/context` 是 Libra 不转发的额外上游字段，不影响封闭 envelope。 |
| `tool_call` / `tool_result` | `toolCallId`、可选 `parentToolCallId`、各具体事件的 `toolName`（`types.d.ts:982-1052`）；实际发出在 `agent-session.js:427-464` | 与模板字段一致；可选 parent 转成 `null`。嵌套 ID 仍为 `<parent id>/<n>`，且只留在父结果的 `nestedCalls`（`types.d.ts:982-991`），与 receiver 校验一致。 |
| `agent_settled` | `aborted:boolean`（`types.d.ts:851-856`），实际在 `agent-session.js:785-792` 发出 | 与模板一致；`outcome` 是 Libra 自己从本轮 `turn_end` 跟踪后添加的可空字段，不是上游字段。 |

**既有边界（不是版本漂移）：** Pi 的 `AgentActivityOutcome` 是 `completed | aborted | error`（`types.d.ts:803`），实现也会在 aborted turn 上发出该值（`agent-session.js:589-615`）。Libra 模板原样转发 `turn_end.outcome`，而 schema 3 receiver 只接受 `completed/error/null`（`crates/libra-ai/src/hooks/providers/pi/libra-hooks.ts:97-104`；`parser.rs:167-185`），所以 aborted 的 `turn_end` 帧会被拒收。该定义和行为在 1.10.0 已相同；`turn_end` 本来就只在线上使用、不直接 ingest（`parser.rs:93-100`），最终 aborted 仍由 `agent_settled.aborted` 映射为 interruption，因此这不是 1.12.0 引入的 checkpoint 捕获回归。完整接受线上事件的改进仍应单独立项，见文末。

## 3. 会话 ID 与目录编码：普通路径一致；UNC 有既有边界

- 默认 ID 由 `uuidv7()` 生成，自定义 ID 仍必须通过 `^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$`（`dist/core/session-manager.js:12-19,715-719`），与 Libra `is_pi_session_id` 完全一致。
- 默认目录仍是 `<agent-dir>/sessions/--<encoded-cwd>--`；实现先 resolve cwd，再去掉首个路径分隔符，把 `/`、`\\`、`:` 全部替换为 `-`（`dist/core/session-manager.js:289-298`），文件名仍是 `<timestamp>_<session-id>.jsonl`（`:715-738`）。`agent-dir` 默认 `~/.pi/agent`，也可由 `PI_CODING_AGENT_DIR` 改写（`dist/config.js:494-529`）。这些规则与 Libra 对普通 POSIX 路径和 Windows drive 路径的实现一致。
- **既有 UNC 边界：** 上游只移除一个前导分隔符。对 `\\server\share\repo`，1.12.0 的表达式产生 `---server-share-repo--`（三个前导连字符）；Libra `trim_start_matches(['/', '\\'])` 会移除两个前导反斜杠，产生 `--server-share-repo--`（两个）。因此 UNC 默认目录的推导并不一致；这不是 1.12.0 的变化，本次也没有修改同事正在处理的 `pi_live.rs`。

## 4. 信任、扩展根目录与 SessionManager：假设仍成立

- `ExtensionContext` 仍提供 `cwd`、只读 `sessionManager`、`isProjectTrusted(): boolean`（`dist/core/extensions/types.d.ts:239-264`）。runner 将信任调用转发给宿主（`dist/core/extensions/runner.js:669-676`），宿主返回 settings manager 的布尔信任状态（`dist/core/agent-session.js:3008-3013`；`settings-manager.js:351-358`）。模板要求方法存在且严格返回 `true` 才观察，仍正确。
- 自动发现的项目扩展仅来自当前项目根的 `<cwd>/.pi/extensions`，且只在 trusted 时加入（`dist/core/package-manager.js:763-780,2162-2216`）；没有向祖先目录查找 `.pi/extensions`。文档也明确项目扩展在信任后加载（`docs/extensions.md:123-136,429-444`）。所以 Libra 的“从子目录启动会漏载项目扩展”诊断仍成立。
- `ReadonlySessionManager` 仍暴露 `getSessionId()/getSessionFile()`，返回类型分别是 `string` 与 `string | undefined`（`dist/core/session-manager.d.ts:178,257-265`）；实现直接返回当前 ID，以及持久会话的文件名或 ephemeral 会话的 `undefined`（`dist/core/session-manager.js:792-815`）。新会话先分配 ID 和预期文件名，但只有出现 user/assistant 消息后才首次写盘（`:715-739,816-840`），所以模板把 `getSessionFile()` 当可空元数据、而绝不把它当 transcript 来源，仍与上游行为一致。

## 后续 issue（均为本次复审确认的既有问题，未改解析器）

1. **aborted `turn_end` 的线上覆盖缺口。** 单独决定是否让 schema 3 接受或规范化上游 `outcome:"aborted"`，并补真实事件域测试；不要把它误记为 1.12.0 新破坏，也不要改变 `agent_settled.aborted` 的终态规则。
2. **UNC cwd 的默认会话目录编码不一致。** 单独让 Libra 与上游“只去掉一个前导分隔符”的规则对齐，并增加 `\\server\share\repo` 的源码/路径回归测试；该文件目前由另一项工作修改，本次仅记录。

除上述两项外，没有发现需要阻塞 1.12.0 版本基线升级的后续 issue。

## 验证记录

- `cargo +nightly fmt --all -- --check`：通过。
- `LIBRA_SKIP_WEB_BUILD=1 cargo test --test agent_ai_suite pi_ -- --test-threads=1`：143 passed、2 failed、2 ignored。所有 `agent_lifecycle_event_test::pi_*`（含版本漂移和 hooks）及 `agent_import_test::pi_*` 均通过。两个失败均在 `agent_transcript_intelligence_test`：一个生产源码哈希 pin 仍期望旧值，另一个预算断言期望 24 MiB 而当前同事修改中的实现为 1536 MiB；本次没有触碰这些被 pin 的文件或上限。两个 ignored 是需要签名旧二进制的 oracle，未伪记为通过。
- `LIBRA_SKIP_WEB_BUILD=1 cargo test --test agent_ai_suite agent_lifecycle_event_test::pi_asset_doctor_reports_a_pi_version_drift -- --exact`：1 passed。
- `LIBRA_SKIP_WEB_BUILD=1 cargo test --test compat_suite agent_docs_contract`：37 passed。
