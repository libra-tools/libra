# `libra sparse-checkout`

通过持久化在 `.libra/info/sparse-checkout` 中的 cone 模式目录前缀规则或 non-cone gitignore 风格模式，将工作树裁剪为已跟踪文件的子集。

## 用法

```bash
libra sparse-checkout init [--cone | --no-cone] [--sparse-index | --no-sparse-index]
libra sparse-checkout set [--cone | --no-cone] [--skip-checks | --no-skip-checks] [--sparse-index | --no-sparse-index] [--stdin] [<patterns>...]
libra sparse-checkout add [--skip-checks | --no-skip-checks] [--stdin] [<patterns>...]
libra sparse-checkout list
libra sparse-checkout reapply [--cone | --no-cone] [--sparse-index | --no-sparse-index]
libra sparse-checkout disable
libra sparse-checkout check-rules [--cone | --no-cone] [--rules-file <FILE>] [-z]
```

## 说明

`libra sparse-checkout` 管理每个工作树元数据目录下的 `.libra/info/sparse-checkout` 文件以及 SQLite/Redb 双后端配置键 `core.sparseCheckout`、`core.sparseCheckoutCone` 和可选的 `index.sparse`，通过 `index_tx` 更新索引的 `skip-worktree` 位，并按规则物化或裁剪干净的工作树文件。

- **Cone 模式（`--cone`，默认）：** 仅匹配顶层根目录文件以及指定目录前缀下的递归子树（在 `.libra/info/sparse-checkout` 中写入 `/*`、`!/` 与 `!<dir>/` 规则）。除非指定 `--skip-checks`，否则会校验 cone 目录模式合法性。
- **Non-cone 模式（`--no-cone`）：** 按 gitignore 风格规则逐条匹配已跟踪路径。
- **脏文件与冲突安全：** 绝不静默丢弃已修改或未跟踪的工作树文件；位于 cone 外的脏文件保留在磁盘上（`--json` 输出的 `skipped_dirty` 字段中可见）。`merge` 产生的未合并/冲突条目即使位于 sparse cone 之外也会物化到工作树以便解决冲突。
- **跨命令联动：** `checkout`、`switch`、`reset`、`restore`、`merge` 与 `clone --sparse` 均遵循 `.libra/info/sparse-checkout` 规则并保持 cone 外路径的 `skip-worktree` 位；`add`、`mv` 与 `rm` 默认阻止对 cone 外 `skip-worktree` 条目的误操作，并在传入 `--sparse` 时显式放行。
- **与 `libra sparse-view` 的区别：** [`libra sparse-view`](sparse-view.md) 是 Libra 专属的只读展示过滤器（仅过滤 `ls-files` 与工作树 `diff` 输出，不修改磁盘文件和 `skip-worktree` 位）；`libra sparse-checkout` 与 `git sparse-checkout` 对齐，实际裁剪与物化工作树。

相关命令：[`libra clone`](clone.md)、[`libra checkout`](checkout.md)、[`libra switch`](switch.md)、[`libra restore`](restore.md)、[`libra reset`](reset.md)、[`libra merge`](merge.md)、[`libra add`](add.md)、[`libra mv`](mv.md)、[`libra rm`](rm.md)、[`libra update-index`](update-index.md) 与 [`libra sparse-view`](sparse-view.md)。

## 子命令

| 子命令 | 说明 |
|--------|------|
| `init` | 初始化稀疏检出配置（`core.sparseCheckout=true`），写入默认规则（cone 模式下仅顶层文件）并裁剪工作树 |
| `set` | 替换当前的稀疏检出目录或模式，更新 `.libra/info/sparse-checkout` 并物化/裁剪工作树 |
| `add` | 向现有稀疏检出定义追加目录或模式，并物化新增匹配的文件 |
| `list` | 列出当前生效的稀疏检出目录（cone 模式）或模式列表（non-cone 模式） |
| `reapply` | 将 `.libra/info/sparse-checkout` 规则重新应用到索引与工作树（可同时切换 cone 或 sparse-index 设置） |
| `disable` | 关闭 `core.sparseCheckout`、清除 `skip-worktree` 位并恢复完整工作树 |
| `check-rules` | 从 stdin 读取仓库相对路径，输出匹配当前规则或 `--rules-file <FILE>` 的路径 |

## 选项

| 选项 | 短选项 | 适用子命令 | 说明 | 默认值 |
|------|--------|------------|------|--------|
| `--cone` | | `init`、`set`、`reapply`、`check-rules` | 启用 cone 目录前缀匹配（与 `--no-cone` 末次生效） | `init` 开启 / 保持当前 |
| `--no-cone` | | `init`、`set`、`reapply`、`check-rules` | 关闭 cone 模式并使用 gitignore 风格模式（与 `--cone` 末次生效） | 关闭 |
| `--sparse-index` | | `init`、`set`、`reapply` | 设置 `index.sparse=true`（与 `--no-sparse-index` 末次生效） | 未设置 |
| `--no-sparse-index` | | `init`、`set`、`reapply` | 设置 `index.sparse=false`（与 `--sparse-index` 末次生效） | 未设置 |
| `--skip-checks` | | `set`、`add` | 跳过 cone 模式校验（与 `--no-skip-checks` 末次生效） | 关闭 |
| `--no-skip-checks` | | `set`、`add` | 强制执行 cone 模式校验（与 `--skip-checks` 末次生效） | 开启 |
| `--stdin` | | `set`、`add` | 从标准输入逐行读取目录或模式，而非位置参数 | 关闭 |
| `--rules-file <FILE>` | | `check-rules` | 从 `<FILE>` 而非 `.libra/info/sparse-checkout` 读取规则 | `.libra/info/sparse-checkout` |
| `-z` | `-z` | `check-rules` | stdin 与 stdout 路径改用 NUL 字节分隔而非换行符 | 关闭 |
| `--json` | `-J` | 全部 | 输出结构化 JSON 结果 | 关闭 |
| `--machine` | | 全部 | 输出单行紧凑 NDJSON（`--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
libra sparse-checkout init --cone              # 启用 cone 模式稀疏检出（仅保留顶层文件）
libra sparse-checkout init --no-cone           # 启用 non-cone 模式匹配稀疏检出
libra sparse-checkout set src docs             # 仅物化根目录文件、src/ 和 docs/
libra sparse-checkout add tests                # 向当前 cone 追加 tests/
libra sparse-checkout list                     # 列出当前生效的目录或模式
libra sparse-checkout reapply                  # 将规则重新应用到工作树
libra sparse-checkout disable                  # 恢复完整工作树并关闭稀疏检出
printf 'src/main.rs\nother/a.txt\n' | libra sparse-checkout check-rules --cone
```

## 结构化输出

启用 `--json` 或 `--machine` 时：

- 变更类子命令（`init`、`set`、`add`、`reapply`、`disable`）输出：

```json
{
  "ok": true,
  "command": "sparse-checkout",
  "data": {
    "action": "set",
    "enabled": true,
    "cone": true,
    "patterns": ["src", "docs"],
    "materialized": 14,
    "pruned": 32,
    "skipped_dirty": []
  }
}
```

- `list` 输出 `{ "action": "list", "enabled": true, "cone": true, "entries": ["src", "docs"] }`。
- `check-rules` 输出 `{ "action": "check-rules", "cone": true, "matched": ["src/main.rs"] }`。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| `init` / `set` / `add` / `list` / `reapply` / `disable` / `check-rules` | 已支持 | `git sparse-checkout` | `jj sparse` |
| Cone 与 non-cone `.libra/info/sparse-checkout` 规则 | 已支持（`--cone` / `--no-cone`） | `.git/info/sparse-checkout` | 模式过滤 |
| 稀疏感知 `checkout` / `switch` / `reset` / `restore` / `merge` | 已支持（冲突条目即使在 cone 外也会物化） | 已支持 | N/A |
| `add` / `mv` / `rm` 越界保护与 `--sparse` | 已支持 | 已支持（`--sparse`） | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

完整命令兼容矩阵见 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md)。

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 执行成功 | — | `0` |
| 不在 Libra 仓库内 | `LBR-REPO-001` | `128` |
| 参数非法、cone 模式非法或 `--rules-file` 目标非法 | `LBR-CLI-002` / `LBR-CLI-003` | `129` |
| 仓库状态不满足要求（例如未启用时运行 `add`/`reapply` 或在裸仓库运行） | `LBR-REPO-003` | `128` |
| 元数据或规则文件损坏 | `LBR-REPO-002` | `128` |
| 文件系统读写失败 | `LBR-IO-001` / `LBR-IO-002` | `128` |
