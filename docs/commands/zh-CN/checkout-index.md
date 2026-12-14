# `libra checkout-index`

将暂存区（index）中的条目复制到工作树（对应 `git checkout-index`）。

## 概要

```bash
libra checkout-index [OPTIONS] [file]...
```

## 说明

`libra checkout-index` 从 `.libra/index` 读取已记录条目并物化到工作树（或在 `--temp` / `--stage=all` 下写出为 `.merge_file_*` / `.merge_link_*` 临时文件）。

- 仅检出显式传入的 `[file]...`、`--stdin` 输入路径，或配合 `-a`/`--all` 检出索引全部条目。将 `[file]...` 与 `-a`/`--stdin` 混用，或同时传入 `-a` 与 `--stdin`，均以 `LBR-CLI-002`（退出 `128`）拒绝。
- 默认不覆盖工作树中已存在的文件（需 `-f`/`--force`）；标记了 `skip-worktree` 位的条目默认跳过（除非传入 `--ignore-skip-worktree-bits`）。
- 传入 `-n`/`--no-create` 时仅更新磁盘上已存在的文件，不创建缺失文件（可通过 `--create` 按末次生效规则恢复）。
- 传入 `--stage=<1|2|3|all>` 时检出指定冲突阶段；`--stage=all` 自动蕴含 `--temp`，将各可用阶段分别写出临时文件并打印文件名。
- 传入 `-u`/`--index` 时在检出工作树文件后刷新 `.libra/index` 中的 stat 信息（在 `--temp` 或 `--prefix` 模式下跳过刷新）。
- 通过 `beneath` 边界约束拒绝 `.libra`/`.git` 受保护路径以及符号链接/目录穿越，并对 stdin 总量（16 MiB）、单条记录（64 KiB）、目标路径数（1,000,000）、符号链接目标（1 MiB）与单个 blob 大小（256 MiB）施加有界上限。

相关命令：[`libra checkout`](checkout.md)、[`libra restore`](restore.md) 与 [`libra update-index`](update-index.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `-a, --all` | `-a` | 检出索引中的全部文件 | 关闭 |
| `--ignore-skip-worktree-bits` | | 不跳过带有 `skip-worktree` 标记的条目 | 关闭 |
| `-f, --force` | `-f` | 强制覆盖工作树中已存在的文件 | 关闭 |
| `-q, --quiet` | `-q` | 抑制文件已存在及索引缺失路径的告警输出 | 关闭 |
| `-n, --no-create` | `-n` | 不创建新文件，仅更新磁盘上已存在的文件 | 关闭 |
| `--create` | | 允许创建缺失文件（与 `-n`/`--no-create` 互反） | 开启 |
| `-u, --index` | `-u` | 刷新已检出文件在索引中的 stat 信息 | 关闭 |
| `-z` | `-z` | `--stdin` 与 `--temp` 行输出使用 NUL 分隔替代换行 | 关闭 |
| `--stdin` | | 从标准输入读取路径列表 | 关闭 |
| `--temp` | | 将检出内容写入临时文件并打印其文件名 | 关闭 |
| `--prefix <string>` | | 创建文件时附加 `<string>` 前缀（以 `/` 结尾表示目录） | 无 |
| `--stage <stage>` | | 从指定索引冲突阶段检出（`1`、`2`、`3` 或 `all`） | 阶段 `0` |
| `--json` | `-J` | 向 stdout 输出结构化 JSON 信封（`pretty`、`compact`、`ndjson`） | 关闭 |
| `--machine` | | 严格机器模式 NDJSON 输出（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

同时接受隐藏反向布尔选项（`--no-all`、`--no-ignore-skip-worktree-bits`、`--no-force`、`--no-quiet`、`--no-index`、`--no-stdin`、`--no-temp`、`--no-prefix`）以支持末次生效语义。

## 示例

```bash
# 检出索引中的全部文件并覆盖工作树既有文件
libra checkout-index -a -f

# 仅当工作树缺失时检出单个已跟踪文件
libra checkout-index -- file.txt

# 带目录前缀将索引内容物化到 out/ 下
libra checkout-index --prefix=out/ -a

# 将未合并条目的所有冲突阶段写入临时文件并打印路径
libra checkout-index --temp --stage=all conflict.txt

# 从 stdin 读取 NUL 分隔路径并刷新索引 stat 信息
printf 'a.txt\0b.txt\0' | libra checkout-index --stdin -z -f -u

# 输出结构化 JSON 结果
libra --json checkout-index -a -f
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出统一信封：

```json
{
  "ok": true,
  "command": "checkout-index",
  "data": {
    "checked_out": [
      "file.txt"
    ],
    "temp_entries": [
      {
        "path": "conflict.txt",
        "temp_files": [
          ".merge_file_ab12cd",
          ".merge_file_ef34gh",
          ".merge_file_ij56kl"
        ]
      }
    ],
    "errors": []
  }
}
```

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 按路径或 `-a` 检出索引条目 | `libra checkout-index` | `git checkout-index` | N/A |
| `-f`/`--force`、`-n`/`--no-create`、`--create`、`-q`/`--quiet` | 支持 | 支持 | N/A |
| `-u`/`--index` 刷新索引 stat | 支持 | 支持 | N/A |
| `--prefix <string>` | 支持 | 支持 | N/A |
| `--stage=1\|2\|3\|all` 与 `--temp` | 支持 | 支持 | N/A |
| `--stdin` 与 `-z` NUL 记录 | 支持（16 MiB / 64 KiB 记录上限） | 支持 | N/A |
| `--ignore-skip-worktree-bits` | 支持 | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 所选索引条目全部成功检出 | — | `0` |
| 路径不在索引中、未加 `-f` 遇到已有文件、未传 `--stage` 遇到未合并条目或被 `skip-worktree` 阻止 | `LBR-CLI-003` | `1` |
| 冲突参数组合（`-a` 混用文件/`--stdin`、`--stdin` 混用文件）或非法 `--stage` | `LBR-CLI-002` | `128` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 裸仓库（需要工作树） | `LBR-REPO-003` | `128` |
| 索引损坏、缺失对象或超出 blob/symlink 上限 | `LBR-REPO-002` | `128` |
| 标准输入读取失败或超出有界上限 | `LBR-IO-001` | `128` |
| 符号链接父目录穿透、受保护 `.libra`/`.git` 路径或写盘失败 | `LBR-IO-002` | `128` |
