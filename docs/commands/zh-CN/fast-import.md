# `libra fast-import`

把 Git fast-import 流导入 Libra 仓库，是 [`fast-export`](fast-export.md) 的自然反向。

## 用法

```text
libra fast-import [<file>] [--input <file>] [--dry-run] [--max-count <n>] [--quiet] [--stats] [--no-stats] [--force] [--done] [--big-file-threshold <n>[k|m|g]]
```

## 说明

支持的指令包括：

- 带 mark 与定长/分隔符 `data` 的 `blob`；
- `commit <ref>` 的 `mark`、`author`、`committer`、消息 `data`、`from`、`merge`、`M`、`D`、`C`、`R`、`N` 与 `deleteall`；
- `M ... inline` 与 `N inline` 的内联 blob；
- annotated `tag`（含可选 mark，以及 commit/tree/blob/tag 目标）；
- 带 `from` 的 `reset <ref>`；省略 `from` 时删除 ref；
- `checkpoint`、`done`，以及宽松接受的 `feature`/`option`/`progress` 前导。

A from line may name a full refs/ path or a full object ID followed by ^0.

上述窄 `^0` 剥层语法仅用于 `commit`、`tag` 与 `reset` 的 `from` 行（支持把注释 tag 剥到目标提交）；裸引用名、短哈希及其它修订后缀仍被拒绝。

Without a from line, a commit continues from the tip that this stream last set for the same ref.

无 `from` 的同引用后续提交沿用流内尖端，`reset` 清除或重设尖端（`checkpoint` 保留尖端），`refs/notes/*` 引用除外（仍走独立 notes 暂存路径）。

路径支持 Git C 风格 quoting；绝对、空、遍历路径或 Libra tree 模型无法表示的非 UTF-8 路径会被拒绝。commit/tag 消息也必须是 UTF-8，无法表示时会失败而不是有损改写。`M` 会校验文件 mode 与对象类型，避免写出损坏的 tree entry。

分支和 tag 写入正常 ref 存储。`refs/notes/*` commit 无论使用 `N` 记录还是 Git 的 notes-tree 形式，都会翻译为 Libra notes 表。其他 ref 命名空间 fail-closed。

### 事务模型

对象在解析时写入；branch、tag 与 notes 变更先缓冲，并在 `checkpoint`、`done` 或干净 EOF 时由一个 SQLite 事务统一发布。发布前失败不会改变 refs/notes；已写对象不可达，可在 `libra fsck` 后用 `libra maintenance run --task gc` 回收（先加 `--dry-run` 预览）。`checkpoint` 会有意让此前批次持久化。

### 安全与资源上限

- 输入总量默认 1 GiB，由 `fastimport.maxInputSize` 控制；配置不可读、非法或为零时 fail-closed。
- command/header 单行上限 1 MiB，避免继续无界分配。
- 顶层 blob、commit、tag 默认最多 1,000,000 个；`--max-count` 可调整。派生 tree 不单独计数。
- 字面对象 ID 必须匹配仓库 SHA-1/SHA-256 格式；mark 必须唯一；被引用对象必须存在且类型正确。

## 选项

| 选项 | 说明 |
|---|---|
| `<file>` | 位置流文件参数，等价于 `--input`（Libra 扩展；Git 不支持位置 `<file>` 参数）。 |
| `--input <file>` | 从文件而非 stdin 读取。 |
| `--dry-run` | 解析并预览将导入的内容但不更新 refs（对象仍会写入；Libra 扩展，Git 不支持 `--dry-run`）。 |
| `--max-count <n>` | 设置顶层导入对象数量上限。 |
| `--quiet` | 抑制 stderr 末尾统计输出（与 `--stats`/`--no-stats` 同用时后者生效）。 |
| `--stats` | 在 stderr 输出结束统计（默认开启；覆盖更早的 `--quiet` / `--no-stats`）。 |
| `--no-stats` | 关闭 stderr 结束统计（覆盖更早的 `--stats`）。 |
| `--force` | 允许对已有分支执行非快进更新（等价 `feature force`）。未指定时对非快进分支输出 stderr 警告、跳过该分支、照常更新其余 refs，并以退出码 `1` 结束。 |
| `--done` | 要求输入流以 `done` 指令结束（等价 `feature done`）；缺失时以 `128` 失败且不发布缓冲的 refs。 |
| `--big-file-threshold <n>[k\|m\|g]` | 校验并接受大文件阈值（支持 `k`/`m`/`g` 后缀）；Libra 以松散对象存储、不做 delta 链，与 Git 语义等价；非法值退出 `129`。 |

`progress <text>` 指令输出到 stdout。结束统计块（含 `Total objects`、`blobs`、`trees`、`commits`、`tags`、`Total branches`、`marks` 与汇总行）输出到 stderr；Git 的内存分配器统计行（`Alloc'd objects`、`pools`、`Memory total`、`pack_report`）为有意差异、不输出。即使设置全局 JSON/machine flag，导入协议仍为原始格式。

## 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 流完成，全部变更已发布。 |
| `1` | 未指定 `--force` / `feature force` 时存在非快进分支更新被跳过（已输出警告，其余合法 refs 仍更新）。 |
| `128` | 输入损坏/不支持、`--done`/`feature done` 缺少 `done`、配置/ref/path/object 非法、资源超限，或仓库/事务/IO 失败。 |
| `129` | 非法 CLI 选项值（如非法 `--big-file-threshold`）。 |

## 示例

```bash
libra fast-export --all | libra fast-import --quiet
libra fast-import < repository.fi
libra fast-import --input repository.fi --max-count 2000000
```

## 与 Git 对比

| 任务 | Libra | Git |
|---|---|---|
| 导入流 | `libra fast-import` | `git fast-import` |

仍延后的协议命令包括 `cat-blob`、`ls`、`get-mark`；marks 文件导入/导出与真正流式处理多 GiB 对象 payload 也尚未实现。
