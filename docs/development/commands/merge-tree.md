# `libra merge-tree` 开发设计

## 命令实现目标

`libra merge-tree`（`R261209-05` / `#1052`，同时关闭 `plan-20260903.md` `DEFER-01` 与 `DEFER-I1052-12`）实现不触碰工作树、`.libra/index`、`HEAD` 与引用的纯内存三方树合并，默认支持写树（`--write-tree`），并兼容传统 3 参数只读检查（`--trivial-merge`）与 `--stdin` 批处理协议。自 Wave AF `CFP-07` 起，指针布局已放行全量读写命令。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`--write-tree`（默认）、`--trivial-merge`、`--merge-base <TREE_ISH>` / `--no-merge-base`、`--messages` / `--no-messages`、`--name-only`、`--allow-unrelated-histories`、`-z`、`--stdin`（`[<base> -- ]<branch1> <branch2>`，NUL 分隔 `1\0`/`0\0` 流式输出，16 MiB / 1,024 条记录与 `--json` 32 MiB 批处理结果留存上限）、`-q`/`--quiet`、`-X`/`--strategy-option`（`ours`/`theirs`/空白忽略/`[no-]renormalize`）、`--no-strategy-option`、重命名与目录重命名检测、`merge.*`/`diff.renames`/`core.quotePath` 配置、以及 `--json`/`--machine`。
- 差异与限制：`--trivial-merge` 保持只读不写出树对象；单次 `--write-tree` 冲突时返回退出码 `1`，而 `--stdin` 批处理在单条冲突记录标记 `0\0` 后整体退出 `0`（对齐 Git 2.38+ 契约）。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::MergeTree(command::merge_tree::MergeTreeArgs)`，由 `src/command/mod.rs` 导出 `pub mod merge_tree;`。
- 源码分层：主模块 `src/command/merge_tree.rs`（`MergeTreeArgs`、`MERGE_TREE_EXAMPLES`、`StageEntry`、`MergeMessageRecord`、`WriteTreeOutcome`、`MergeTreeJsonOutput`、`execute`、`execute_safe`）。
- 执行路径：通过共同祖先计算（支持 criss-cross / recursive 虚拟合并基树）或显式 `--merge-base` 解析三方树，在内存中结合内容三方合并、重命名与目录重命名检测构造结果树；非 quiet `--write-tree` 将新增冲突/合并 blob 与 tree 写入对象库并返回顶层 tree OID；`--trivial-merge` 仅执行只读三方比较与传统输出。
- Quiet 零写入口径：单次与 `--stdin` 都在执行合并前把 effective quiet 转成 `MergeRunParams.persist=false`，合成 blob 仅进入 `virtual_blobs`。最终条目装入不落盘的临时 `Index`，复用 `tree_plumbing::compute_tree_id_from_index` 计算相同嵌套树 OID；该 API 不打开对象存储、不写 tree，也不保存临时 index。因此普通 clean/conflict 人类输出保持零 stdout/stderr，退出码仍为 0/1，结构化结果仍可报告确定性的虚拟 tree OID。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::MergeTree"] --> B["CLI 参数与策略解析<br/>src/command/merge_tree.rs"]
    B --> C["解析基树与双分支树<br/>--merge-base / 递归 LCA"]
    C --> D["纯内存三方合并引擎<br/>重命名 / 冲突消息 / -X 策略"]
    D --> E["非 quiet --write-tree: 持久化对象并返回 OID<br/>quiet: 只计算 OID，不写对象<br/>--trivial-merge: 只读差异输出"]
    E --> F["人类 / -z --stdin / MergeTreeJsonOutput"]
```

- 底层操作对象：`ClientStorage`（SHA-1/SHA-256/BLAKE3 树与 blob 读写，支持 SQLite/Redb）、`internal::merge_base`、`ConfigKv`（`merge.*` / `diff.renames` / `core.quotePath`）。
- 输出与错误契约：通过 `OutputConfig` / `emit_json_data` 输出 `MergeTreeJsonOutput`；单次 `--write-tree` 冲突退出 `1`，无关历史未传 `--allow-unrelated-histories` 或无效目标退出 `128`，CLI 用法错误映射 `LBR-CLI-002`（`129`）。
- 副作用边界：`--trivial-merge` 与 effective quiet `--write-tree` 严格不写对象；非 quiet `--write-tree` 仅向对象库写入合并生成的 blob/tree 对象。所有模式都绝不修改工作树、`.libra/index`、`HEAD` 或任何 ref。

## 实现历史

- 2026-12-09 `R261209-05`（`#1052`）：新增顶层 `libra merge-tree` 命令、用户中英文档与 `tests/command/merge_tree_test.rs`，同时关闭 `DEFER-01`（`plan-20260903.md`）与 `DEFER-I1052-12`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/merge-tree.md`、`docs/commands/zh-CN/merge-tree.md`。
- Synopsis：`libra merge-tree [OPTIONS] [TREE_ISH]...`。
- 公开参数：`--write-tree`、`--trivial-merge`、`--merge-base`、`--no-merge-base`、`--messages`、`--no-messages`、`--name-only`、`--allow-unrelated-histories`、`-z`、`--stdin`、`-q, --quiet`、`-X, --strategy-option`、`--no-strategy-option`、`[TREE_ISH]...` 及全局 `--json`/`--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 外部自定义合并驱动（`.gitattributes` custom merge driver）与 `merge-tree` 交互式扩展 | 保持 `partial` tier；其余核心三方合并、重命名与 `--stdin` 协议均已交付。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md) 与 [docs/development/commands/_compatibility.md](_compatibility.md)。
- 任何行为变化都要同步 `src/command/merge_tree.rs`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}merge-tree.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/merge_tree_test.rs`。
