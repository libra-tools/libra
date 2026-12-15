# `libra pack-refs`

将 `.libra/refs/` 下的松散引用原子打包到 `.libra/packed-refs`，以加快引用查找并减少松散引用文件数量。

## 用法

```bash
libra pack-refs [OPTIONS]
```

## 说明

`libra pack-refs` 在持有 `MaintenanceLock::shared` 的前提下，通过 `.libra/packed-refs.lock` 原子更新 `.libra/packed-refs`。

- 默认打包 `refs/tags/` 下的标签引用并在打包后清理对应松散文件（除非传入 `--no-prune`）；传入 `--all` 可打包 `refs/*` 下全部非符号松散引用。
- 支持可重复的 `--include <pattern>` 与 `--exclude <pattern>` 通配筛选。
- 数据库内引用（SQLite / Redb）与符号引用保持原样不被删除。
- 人类可读模式下成功时保持 stdout 静默并退出 `0`。

相关命令：[`libra maintenance`](maintenance.md)（`maintenance run --task pack-refs`）、[`libra gc`](gc.md) 与 [`libra show-ref`](show-ref.md)。

## 选项

| 选项 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `--all` | | 打包全部非符号引用而不仅限标签（与 `--no-all` 末次生效） | 关闭 |
| `--prune` | | 写入 `packed-refs` 后删除已打包的松散引用文件（与 `--no-prune` 末次生效） | 开启 |
| `--no-prune` | | 保留松散引用文件（与 `--prune` 末次生效） | 关闭 |
| `--auto` | | 仅在维护启发式认为需要时执行打包（与 `--no-auto` 末次生效） | 关闭 |
| `--include <PATTERN>` | | 仅纳入匹配 `<PATTERN>` 的引用（可重复） | 无 |
| `--exclude <PATTERN>` | | 排除匹配 `<PATTERN>` 的引用（可重复） | 无 |
| `--json` | `-J` | 输出结构化 JSON 结果 | 关闭 |
| `--machine` | | 输出单行紧凑 NDJSON（`--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

为保持 Git 兼容，亦接受隐藏的否定开关 `--no-all` 与 `--no-auto`（末次生效）。

## 示例

```bash
libra pack-refs                                   # 打包标签并清理松散标签文件
libra pack-refs --all                             # 打包全部松散引用并清理
libra pack-refs --all --no-prune                  # 写入 packed-refs 但保留松散文件
libra pack-refs --include 'refs/heads/*' --exclude 'refs/heads/tmp/*'
libra --json pack-refs --all                      # 输出结构化 JSON 摘要
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出：

```json
{
  "ok": true,
  "command": "pack-refs",
  "data": {
    "packed_refs_path": "/path/to/repo/.libra/packed-refs",
    "refs_packed": 12,
    "loose_pruned": 12,
    "all": true,
    "prune": true
  }
}
```

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 默认打包标签 | `libra pack-refs` | `git pack-refs` | N/A |
| 打包全部引用 | `--all` / `--no-all` | `--all` / `--no-all` | N/A |
| 清理松散引用 | `--prune`（默认）/ `--no-prune` | `--prune` / `--no-prune` | N/A |
| 自动启发式 | `--auto` / `--no-auto` | `--auto` / `--no-auto` | N/A |
| 包含/排除通配 | `--include <pattern>` / `--exclude <pattern>` | `--include` / `--exclude` | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 打包成功 | — | `0` |
| 不在 Libra 仓库内 | `LBR-REPO-001` | `128` |
| 参数非法 | `LBR-CLI-002` | `129` |
| 锁或文件系统 I/O 失败 | `LBR-IO-001` / `LBR-IO-002` | `128` |
