# `libra mktree` 开发设计

## 命令实现目标

`libra mktree`（Wave AD `DFP-07` / `#809`）提供与 `git mktree` 对齐的底层树构建 plumbing 命令，作为 `ls-tree` 的配对入口从 stdin 读取单层树条目、按 Git 规范顺序排序并写入对象库，支撑多树对比（含 `t4038#7-#9` 的 4 树 / 40 树 `diff --cc --raw` 场景）与脚本化树构造。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`-z`（NUL 分隔且保留字面路径）、`--missing`（允许缺失对象但仍校验已存在对象的类型）、`--batch`（空行或 `-z` 空记录分隔多棵树）、`ls-tree` 3 列与 `ls-tree -l` 4 列记录解析、C 风格引号路径反解码（`unquote_c_style_bytes`）、单层条目校验与重名拒绝、Git 规范子树尾随 `/` 排序（`compare_git_tree_items`）、`160000` gitlink 跳过本地存在性校验、空输入产出规范空树、活动哈希格式保持（SHA-1 / SHA-256 / BLAKE3），以及 Libra 扩展的 `--json` / `--machine` 结构化输出（`{ tree?, trees }`）。
- 有界资源约束：单记录上限 `1 MiB`、总输入上限 `128 MiB`、单树条目上限 `500,000`，越界统一 fail-closed 返回 `LBR-IO-001`（退出 128）。

## 设计方案

- 入口与分发：已公开注册在 `src/cli.rs::Commands::Mktree`（归入 `ROOT_AFTER_HELP` 的 `Maintenance And Plumbing` 分组），并由 `src/command/mod.rs` 导出 `pub mod mktree;`。
- 源码分层：
  - 主入口：`src/command/mktree.rs`（`MKTREE_EXAMPLES`、`MktreeArgs`、`MktreeOutput`、`execute`、`execute_safe`）。
  - 有界流式读取与解析：`read_record_bounded` 增量消费 `BufRead`，同时执行每记录/总字节上限；`parse_mktree_record` 验证模式、类型、当前哈希长度的 OID 与单层 UTF-8 名称并按需调用 `unquote_c_style_bytes`。
  - 对象校验与排序落盘：`validate_mktree_object` 校验 `ClientStorage::get_object_type`（`160000` gitlink 放行，`--missing` 放行 `ObjectNotFound`）；`build_and_store_tree` 按 `compare_git_tree_items` 排序并通过 `storage.put` 落盘。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::Mktree"] --> B["有界读取<br/>read_record_bounded (1 MiB / 128 MiB)"]
    B --> C["条目解析与校验<br/>parse_mktree_record + validate_mktree_object"]
    C --> D["规范排序与落盘<br/>compare_git_tree_items + ClientStorage::put"]
    D --> E["输出与错误<br/>stdout OID(s) / emit_json_data + exit 0/128"]
```

- 底层操作对象：仓库 `ClientStorage` 对象库（仅写树对象，不修改索引、refs、reflog 或工作树）。
- 输出与错误契约：非 JSON/quiet 模式逐树刷新打印 `<oid>\n`；`--json` / `--machine` 走 `emit_json_data("mktree", &MktreeOutput { tree, trees }, output)`；错误码覆盖 `LBR-REPO-001`、`LBR-CLI-002`、`LBR-CLI-003`、`LBR-REPO-002`、`LBR-IO-001`、`LBR-IO-002`（均退出 128）。
- 副作用边界：仅向对象库写入树对象；在 `clone --separate-git-dir` 指针布局下按默认策略拒绝（`LBR-UNSUPPORTED-001`）。

## 实现历史

- 2026-12-06 Wave AD（`DFP-07` / `#809`）：新增顶层 `libra mktree` 子命令（`-z`、`--missing`、`--batch`、`--json`/`--machine`），同步支持 4 树与 40 树 `diff --cc --raw`（`t4038#7-#9`）；含解析/反引号/排序单元测试及集成回归测试。

## 当前状态

- 公开状态：已公开（`Maintenance And Plumbing`）；模块状态：已导出。
- 用户文档：`docs/commands/mktree.md`、`docs/commands/zh-CN/mktree.md`。
- Synopsis：`libra mktree [-z] [--missing] [--batch]`。
- 公开参数：`-z`、`--missing`、`--batch`（以及全局 `--json` / `--machine` / `--quiet`）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 非 UTF-8 原始字节路径条目 | 当前要求树条目名解码为有效 UTF-8（与 `TreeItem.name: String` 模型一致）；无效 UTF-8 以 `LBR-CLI-002`（128）fail-closed。 |
| 指针布局 | `clone --separate-git-dir` 指针布局下运行 `mktree` | 当前按 `CL-28` 指针布局放行名单拒绝（`LBR-UNSUPPORTED-001`），待 `DEFER-CL-02` 统一适配。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对 `src/command/mktree.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}mktree.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和对应测试。
