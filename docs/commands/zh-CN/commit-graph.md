# `libra commit-graph`

生成并校验 Git 兼容的 `CGPH` v1 commit-graph 文件（单文件或 split 链），用于加速提交祖先查询并与 Git 维护流程互通。

## 用法

```bash
libra commit-graph write [OPTIONS]
libra commit-graph verify [OPTIONS]
```

## 说明

`libra commit-graph` 在 `<object-dir>/info/commit-graph`（或 split 链目录 `<object-dir>/info/commit-graphs/commit-graph-chain`）下原子写出并校验 Git `CGPH` v1 格式的 commit-graph 文件。

- **`write`** 支持从引用可达提交（`--reachable`）、stdin 传入的 pack 索引名（`--stdin-packs`）、stdin 传入的提交 OID/修订（`--stdin-commits`）、已有 commit-graph（`--append`）或 `--input <MODE>` 收集提交，计算拓扑代际号（generation number），并在写入默认对象目录时持有 `MaintenanceLock::shared` 原子落盘。
- **`verify`** 对单文件或 split 链执行 fail-closed 完整性校验（魔数/版本/哈希类型、chunk 表、OID 扇出与有序查找、尾部校验和、父提交索引与代际约束；除非指定 `--shallow`，否则还会逐条对照对象库核验提交对象）。
- **哈希格式支持：** 在 SQLite 与 Redb 双后端上均完整支持 SHA-1 与 SHA-256 仓库；由于 Git `CGPH` v1 格式仅定义了 SHA-1 与 SHA-256 哈希版本，BLAKE3 仓库执行 `write` 时会安全跳过（JSON 中 `skipped: true`）。

相关命令：[`libra maintenance`](maintenance.md)（`maintenance run --task commit-graph`）、[`libra repack`](repack.md)、[`libra pack-refs`](pack-refs.md) 与 [`libra gc`](gc.md)。

## 子命令

| 子命令 | 说明 |
|--------|------|
| `write` | 基于可达引用、packfile 或 stdin 提交列表写出单个或 split commit-graph 文件 |
| `verify` | 校验 commit-graph 文件或 split 链结构并在非 `--shallow` 模式下对照对象库验证 |

## 选项

### `write` 选项

| 选项 | 说明 | 默认值 |
|------|------|--------|
| `--reachable` | 纳入从任意引用（分支、标签、远端、`HEAD`）可达的全部提交 | 关闭 |
| `--stdin-packs` | 从标准输入读取 packfile 索引名并纳入其中的提交 | 关闭 |
| `--stdin-commits` | 从标准输入读取提交 OID/修订并纳入它们及其祖先 | 关闭 |
| `--append` | 保留并纳入现有 commit-graph 中已有的全部提交 | 关闭 |
| `--split[=<STRATEGY>]` | 写入 split commit-graph 链（`merge`、`no-merge` 或 `replace`；单独 `--split` 等价 `merge`） | 关闭 |
| `--object-dir <DIR>` | 指定对象存储与 commit-graph 所在目录 | 仓库 `.libra/objects` |
| `--progress[=<MODE>]` | 显示进度（`json`、`text`、`none`、`auto`；与 `--no-progress` 末次生效） | `auto` |
| `--no-progress` | 关闭进度输出（与 `--progress` 末次生效） | 关闭 |
| `--changed-paths` | 启用 changed-path Bloom 过滤器参数（Git 兼容选项；与 `--no-changed-paths` 末次生效） | 关闭 |
| `--no-changed-paths` | 禁用 changed-path Bloom 过滤器（与 `--changed-paths` 末次生效） | 关闭 |
| `--max-commits <N>` | split 层触发合并的最大新增提交数（Git 兼容选项） | 无 |
| `--size-multiple <N>` | split 链合并的大小倍数阈值（Git 兼容选项） | 无 |
| `--expire-time <TIME>` | 被替换的旧 split commit-graph 层的过期时间（Git 兼容选项） | 无 |
| `--input <MODE>` | 指定提交输入来源（`reachable`、`stdin-packs`、`stdin-commits`、`append`、`none`；可重复） | 默认打包提交 |
| `--json` / `-J` | 输出结构化 JSON 结果 | 关闭 |
| `--machine` | 输出单行紧凑 NDJSON（`--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

### `verify` 选项

| 选项 | 说明 | 默认值 |
|------|------|--------|
| `--shallow` | 仅校验结构、排序、父索引与校验和，不从对象库加载提交对象 | 关闭 |
| `--object-dir <DIR>` | 指定对象存储与 commit-graph 所在目录 | 仓库 `.libra/objects` |
| `--progress[=<MODE>]` | 显示进度（`json`、`text`、`none`、`auto`；与 `--no-progress` 末次生效） | `auto` |
| `--no-progress` | 关闭进度输出（与 `--progress` 末次生效） | 关闭 |
| `--json` / `-J` | 输出结构化 JSON 结果 | 关闭 |
| `--machine` | 输出单行紧凑 NDJSON（`--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
libra commit-graph write --reachable           # 为所有可达提交生成 commit-graph
libra commit-graph write --stdin-commits       # 从 stdin 提交 OID 生成 commit-graph
libra commit-graph write --stdin-packs         # 从 stdin pack 索引名生成 commit-graph
libra commit-graph write --reachable --split   # 生成 split commit-graph 链
libra commit-graph verify                      # 对照对象库校验 commit-graph
libra commit-graph verify --shallow            # 仅校验结构与校验和而不加载提交对象
libra --json commit-graph verify               # 输出结构化 JSON 校验摘要
```

## 结构化输出

启用 `--json` 或 `--machine` 时：

- `write` 输出：

```json
{
  "ok": true,
  "command": "commit-graph",
  "data": {
    "action": "write",
    "commits_written": 42,
    "split": false,
    "skipped": false,
    "path": "/path/to/repo/.libra/objects/info/commit-graph"
  }
}
```

- `verify` 输出：

```json
{
  "ok": true,
  "command": "commit-graph",
  "data": {
    "action": "verify",
    "valid": true,
    "shallow": false,
    "layers_verified": 1,
    "commits_verified": 42
  }
}
```

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| `commit-graph write`（`--reachable`、`--stdin-packs`、`--stdin-commits`、`--append`、`--input`） | 已支持（`CGPH` v1） | `git commit-graph write` | N/A |
| Split commit-graph 链（`--split[=merge\|no-merge\|replace]`） | 已支持 | 已支持 | N/A |
| `commit-graph verify`（`--shallow`、`--object-dir`） | 已支持 | `git commit-graph verify` | N/A |
| SHA-1 与 SHA-256 commit-graph 文件 | 已支持（BLAKE3 安全跳过） | SHA-1 与 SHA-256 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

完整命令兼容矩阵见 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md)。

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 写入或校验成功 | — | `0` |
| 未传 `--object-dir` 且不在 Libra 仓库内 | `LBR-REPO-001` | `128` |
| 参数非法、`--split` 策略非法或 `--object-dir` 目标非法 | `LBR-CLI-002` / `LBR-CLI-003` | `129` |
| commit-graph 损坏、校验和不匹配或引用对象缺失 | `LBR-REPO-002` | `128` |
| 锁或文件系统读写失败 | `LBR-IO-001` / `LBR-IO-002` | `128` |
