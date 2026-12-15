# `libra name-rev` 开发设计

## 命令实现目标

`libra name-rev`（`R261209-03` / `#1052` 10 TC + `#686` `TC-1038`/`TC-1039`，关闭 `DEFER-I1052-02`）实现只读提交反向符号命名，为任意提交、全部可达提交（`--all`）或 stdin 文本（`--stdin`）找出距规范引用（`tags/`、`heads/`、`remotes/` 等）最近的相对名称（`<ref>~N^M`），同时正确处理非单调提交时间戳与 `CGPH` v1 single/split commit-graph 加速（支持普通仓库与 `--separate-git-dir` 指针布局）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`--[no-]name-only`、`--[no-]tags`、`--[no-]refs`、`--[no-]exclude`（可重复 wildmatch、4096 字节上限、`--exclude` 覆盖 `--refs`）、`--[no-]all`、`--[no-]stdin` / `--[no-]annotate-stdin`（16 MiB 上限）、`--[no-]undefined`、`--[no-]always`、`--[no-]peel-tag`、`[COMMIT_ISH]...`、`core.commitGraph`（单图与 split 链）、`core.abbrev`、`.libra/shallow`、非单调提交时间戳拓扑遍历（`TC-1038`）、以及 `--json`/`--machine`。
- 差异与限制：`tests/compat/matrix_alignment.rs` 中的“未注册命令行为探针”已从 `name-rev` 切换为已确认不支持的 `fetch-pack`；BLAKE3 仓库或启用 `refs/replace/*` 时自动跳过 `CGPH` v1 commit-graph 改走对象库遍历。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::NameRev(command::name_rev::NameRevArgs)`，由 `src/command/mod.rs` 导出 `pub mod name_rev;`。
- 源码分层：主模块 `src/command/name_rev.rs`（`NameRevArgs`、`NAME_REV_EXAMPLES`、`NameRevEntry`、`NameRevJsonOutput`、`execute`、`execute_safe`）。
- 执行路径：收集并按 `--tags`/`--refs`/`--exclude` 过滤仓库引用，剥离附注标签（上限 `64` 跳）并按前缀优先级排序种子提交；加载可选 `CGPH` v1 commit-graph（`O_NOFOLLOW` 有界读、`256 MiB` 单图、`1 MiB` 链、`255` 层）获取代际号与父关系；以拓扑优先级队列/BFS（合并边权重 `65_535`）传播最优名称，最后解析并渲染 `[COMMIT_ISH]...`、`--all` 或 `--stdin` 文本。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::NameRev"] --> B["CLI 解析与互斥校验<br/>src/command/name_rev.rs"]
    B --> C["枚举与过滤 refs + 剥离附注标签"]
    C --> D["加载可选 CGPH v1 commit-graph<br/>+ .libra/shallow"]
    D --> E["拓扑距离 BFS 命名<br/>(免疫非单调时间戳)"]
    E --> F["[COMMIT_ISH] / --all / --stdin 渲染<br/>NameRevJsonOutput"]
```

- 底层操作对象：`Branch` / `Tag` / `generic_reference`（SQLite/Redb 双后端枚举）、`ClientStorage`、`ConfigKv`（`core.commitGraph` / `core.abbrev`）、`.libra/shallow` 与 `.libra/objects/info/commit-graph*`。
- 输出与错误契约：通过 `OutputConfig` / `emit_json_data` 输出 `NameRevJsonOutput { mode, name_only, tags_only, entries, annotated_text? }`；参数互斥与无效引用返回退出 `129`，命名缺失（`--no-undefined`）与仓库/读取错误返回 `128`。
- 副作用边界：严格只读，不创建或改写任何对象、引用、索引或工作树文件。

## 实现历史

- 2026-12-09 `R261209-03`（`#1052` + `#686`）：新增顶层 `libra name-rev` 命令、用户中英文档与 `tests/command/name_rev_test.rs`，更新 `matrix_alignment.rs` 未注册命令探针为 `fetch-pack`，关闭 `DEFER-I1052-02`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/name-rev.md`、`docs/commands/zh-CN/name-rev.md`。
- Synopsis：`libra name-rev [OPTIONS] [COMMIT_ISH]...`。
- 公开参数：`--[no-]name-only`、`--[no-]tags`、`--[no-]refs <PATTERN>`、`--[no-]exclude <PATTERN>`、`--[no-]all`、`--[no-]stdin`/`--[no-]annotate-stdin`、`-q, --quiet`、`--[no-]undefined`、`--[no-]always`、`--[no-]peel-tag`、`[COMMIT_ISH]...` 及全局 `--json`/`--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 任意自定义伪引用前缀（`HEAD` 以外工作树私有 ref）直接作为命名源 | 保持 `partial` tier；其余 Git `t6120` 与 `TC-1038`/`TC-1039` 核心契约均已交付。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md) 与 [docs/development/commands/_compatibility.md](_compatibility.md)。
- 任何行为或标志变化都要同步 `src/command/name_rev.rs`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}name-rev.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/name_rev_test.rs`。
