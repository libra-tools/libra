# `submodule` 策略

## 状态

依据兼容决策 **D1**，`libra submodule` 为有意不支持。Libra 不注册
`Commands::Submodule` variant，不执行任何子模块操作（`add`、`status`、`init`、
`update`、`deinit`、`absorbgitdirs`、`foreach`、`sync`、`set-url`、
`set-branch`、`summary`），不解析也不创建 `.gitmodules`，且不检出 `160000`
gitlink。

任意顶层 `libra submodule ...` 调用（包括 `libra submodule --help`，仓库内外、
带全局标志或 `--` 均适用）都会在 `Commands` enum 之外被精确识别并立即失败：

- 稳定错误码：`LBR-UNSUPPORTED-001`
- 默认退出码：`128`（相比此前通用未知命令退出码 `129` / `LBR-CLI-001`）
- 精细退出码（`LIBRA_FINE_EXIT_CODES=1`）：`8`（相比此前 `2`）
- 机器输出（`--json` 与 `--machine`）：stderr 输出结构化 JSON 错误信封，其中
  `error_code` 为 `"LBR-UNSUPPORTED-001"`，`exit_code` 等于当前模式的最终进程退出码（`128` 或 `8`）
- 零写入：在接触工作树、index、对象库、SQLite 主库/WAL/SHM、仓库/全局配置或 `.gitmodules` 前即拒绝
- 不输出未知命令文案，也不生成误导性的相似命令提示
- 最多输出两条有限替代提示（`Hint:`）：
  1. 独立克隆到尚不存在的目录：`libra clone <submodule-url> <independent-dir>`（不会替父仓库执行 `submodule init`/`update`，也不会固定父仓库 gitlink，并指向 `docs/commands/submodule.md`）
  2. 组合依赖方案：使用 package manager 或 vendoring（已有 `160000` gitlink 条目会保留但不会检出）

未列入表的未知命令（如 `libra name-rev`）保持 `LBR-CLI-001`（默认退出 `129`，精细退出
`2`）；已移除命令（`code`、`usage`、`publish`）保持既有移除提示。把 `submodule`
作为参数值（如 `--progress submodule`、`--max-connections submodule`）或非顶层参数传入不会触发此拒绝分支。

## 有限替代工作流

Libra 会安全保留树与 index 中已有的 `160000` gitlink 条目但不检出它们。以下两项替代均**不是** Git `submodule` 命令族的等价能力：

- **独立克隆：** `libra clone <submodule-url> <independent-dir>` 会在**尚不存在的目录**中创建独立的 `.libra` 仓库并单独管理；不会替父仓库执行 `submodule init`/`update`/`status`，不会固定父仓库 gitlink，也不假定已有 stock Git `.git` 子模块目录可直接被 Libra 打开。
- **包管理器或 vendoring：** 如需组合管理依赖，建议使用 package manager、vendoring 或 monorepo 布局。
- **独立仓库内搜索：** `libra grep` 仅用于在该独立仓库内搜索内容，不是 `submodule` 命令族或递归子模块内容搜索的通用替代。

## Examples

将依赖仓库独立克隆到一个尚不存在的新目录，并在独立 Libra 仓库中查看状态或按需搜索：

```sh
libra clone https://example.org/project/dependency.git dependency-copy
cd dependency-copy
libra status
# 仅在需要搜索该独立仓库时
libra grep 'needle'
```

## 兼容性

| 表面 | Libra | Stock Git |
|------|-------|-----------|
| `submodule` 顶层命令 | 不支持（D1，`LBR-UNSUPPORTED-001`，退出 128 / fine 8） | `git submodule` |
| `.gitmodules` 解析与 gitlink 检出 | 不支持（DEFER-SM-01） | 支持 |
| `clone --recurse-submodules` | 不支持（D4 / DEFER-SM-02） | 支持 |
| `grep --recurse-submodules` 内容搜索 | 不支持（DEFER-SM-03） | 支持 |
| 已有 `160000` gitlink 索引/树条目 | 安全保留但不检出 | 通过 submodule 工作流检出 |

另见 [`clone.md`](clone.md)、[`grep.md`](grep.md) 与 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md)。
