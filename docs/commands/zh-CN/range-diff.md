# `libra range-diff`

对比两个提交序列（例如同一特性分支变基前后的两个版本，对应 `git range-diff`）。

## 概要

```bash
libra range-diff [OPTIONS] <rev1>...<rev2>
libra range-diff [OPTIONS] <range1> <range2>
libra range-diff [OPTIONS] <base> <rev1> <rev2>
```

## 说明

`libra range-diff` 为左右两个提交范围分别提取规范化补丁差异（单侧上限 `256` 个提交，单个提交补丁上限 `8 MiB`、双侧合计补丁上限 `64 MiB`、单个提交 diff 对象预检上限 `32 MiB`，`--remerge-diff` 另限最多 `64` 个父提交及 `16 MiB` 单对象 / `32 MiB` 累计父提交元数据读取），依据 `--creation-factor` 权重运行 Jonker-Volgenant 最小代价二分匹配，输出提交对应关系行（`=`、`!`、`<`、`>`）以及补丁的二次 diff（diff-of-diffs）。

- 完整支持 Git 的三种参数形式：`<rev1>...<rev2>`（对称三点范围）、`<range1> <range2>`（两个显式范围）和 `<base> <rev1> <rev2>`（等价比较 `<base>..<rev1>` 与 `<base>..<rev2>`）。
- 接入 `DiffArgs` 重命名检测、`.libra/shallow` 与 `color.diff` / `color.ui` / `color.diff.commit` 配置，支持双层着色（`--dual-color`，默认）与单层着色（`--no-dual-color`）。
- 支持 `--notes[=<REF>]`（带值时需用 `=`；裸 `--notes` 默认 `refs/notes/commits`）与 `--diff-merges`（`off`/`none`、`first-parent`/`1`/`m`、`remerge`/`r`）/ `--remerge-diff`，支持对比含合并提交或附注的范围。
- 对仓库引用、索引、对象库与工作树严格只读。

相关命令：[`libra diff`](diff.md)、[`libra log`](log.md)、[`libra format-patch`](format-patch.md) 与 [`libra show-branch`](show-branch.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `<REV>...` | | 要比较的修订或范围（`<rev1>...<rev2>`、`<range1> <range2>` 或 `<base> <rev1> <rev2>`） | 必需 |
| `--creation-factor <PERCENT>` | | 新建/删除代价相对补丁大小的百分比权重 | `60` |
| `--abbrev[=<n>]` | | 将显示的对象 ID 缩写为至少 `n` 个十六进制字符（传值须使用 `=`）；裸 `--abbrev` 保留默认缩写行为 | `7`，为保证唯一性可扩展 |
| `--no-abbrev` | | 显示完整对象 ID，等价于 `--abbrev=0`；`--abbrev` 与 `--no-abbrev` 同时出现时，两者中命令行最后出现的一项生效 | 关闭 |
| `--dual-color` | | 使用双层颜色同时高亮外层与内层 diff 变更 | 开启（默认） |
| `--no-dual-color` | | 改用简洁单层 diff 颜色替代双层高亮 | 关闭 |
| `--left-only` | | 仅显示属于第一个范围的提交与差异 | 关闭 |
| `--right-only` | | 仅显示属于第二个范围的提交与差异 | 关闭 |
| `--notes[=<REF>]` | | 比较补丁时包含提交附注（传值须使用 `=`；裸 `--notes` 默认 `refs/notes/commits`） | 关闭 |
| `--no-notes` | | 比较补丁时不包含提交附注 | 关闭 |
| `--diff-merges <STYLE>` | | 控制如何处理范围内的合并提交（`off` / `none`、`first-parent` / `1` / `m`、`remerge` / `r`） | `off` |
| `--remerge-diff` | | `--diff-merges=remerge` 的简写：将合并提交与其重合并父树对比 | 关闭 |
| `-s, --no-patch` | `-s` | 抑制 diff-of-diffs 补丁体输出；未选择 `--stat` 时仅打印提交对应关系行 | 关闭 |
| `--stat` | | 以合成路径 `a` 和 `b` 比较两份规范化补丁，用 diffstat 替代补丁体；仅支持裸标志形式 | 关闭 |
| `-q, --quiet` | `-q` | 抑制标准 stdout 输出，保留 stderr 上的警告与错误 | 关闭 |
| `--json` | `-J` | 向 stdout 输出结构化 JSON 信封（`pretty`、`compact`、`ndjson`） | 关闭 |
| `--machine` | | 严格机器模式 NDJSON 输出（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

显式正数缩写宽度小于 `4` 时按 `4` 处理，大于仓库哈希长度时按完整哈希长度处理；为保证所显示 ID 的唯一性，宽度仍可继续扩展。缺失侧的占位符使用相同数量的连字符。`--abbrev=0` 与 `--no-abbrev` 显示完整 ID。`--abbrev=`、`--abbrev=abc` 等空值或非数字值以退出码 `129` 拒绝。不支持可选 stat 宽度（`--stat=<...>`）或其他 stat 模式。

## 示例

```bash
# 对比共享公共基底的两个特性分支
libra range-diff main...topic-v2

# 对比两个显式指定的提交范围
libra range-diff main..v1 main..v2

# 对比 base..v1 与 base..v2
libra range-diff base v1 v2

# 提高 creation-factor 以倾向将改动较大的提交配对而非删除+新建
libra range-diff --creation-factor=80 v1...v2

# 显示十个字符的对象 ID（缺失侧连字符占位符宽度相同）
libra range-diff --abbrev=10 v1...v2

# 显示完整对象 ID
libra range-diff --no-abbrev v1...v2

# 汇总规范化补丁之间的变更而不输出补丁体
libra range-diff --stat v1...v2

# 忽略仅存在于右侧范围的提交
libra range-diff --left-only v1...v2

# 关闭双层颜色并只打印提交对应关系摘要
libra range-diff --no-dual-color -s v1...v2

# 输出结构化 JSON 对比结果
libra --json range-diff main..v1 main..v2
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出统一信封：

```json
{
  "ok": true,
  "command": "range-diff",
  "data": {
    "creation_factor": 60,
    "entries": [
      {
        "status": "equal",
        "left_index": 1,
        "left_commit": "1111111111111111111111111111111111111111",
        "right_index": 1,
        "right_commit": "2222222222222222222222222222222222222222",
        "subject": "feat: initial implementation"
      }
    ]
  }
}
```

- `entries[].status` 为 `"equal"`、`"modified"`、`"deleted"` 或 `"added"`。
- `left_index`、`left_commit`、`right_index`、`right_commit` 为 `None` 时省略；`patch_diff` 为空或开启 `-s`/`--no-patch` 时省略。
- 缩写选项仅影响人类可读的标题；结构化提交 ID 始终保持完整。`--stat` 不会向 JSON schema 添加 diffstat 字段。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| `<r1>...<r2>`、`<range1> <range2>`、`<base> <r1> <r2>` | `libra range-diff` | `git range-diff` | N/A |
| `--creation-factor` 最优二分匹配 | 支持（256 提交/侧、8 MiB/提交与 64 MiB 合计补丁、32 MiB/提交对象上限） | 支持 | N/A |
| `--abbrev[=<n>]` / `--no-abbrev` | 支持裸形式/默认值、最小宽度四、零值/no-abbrev 完整 ID、超宽值按完整哈希长度处理、唯一性扩展与末选项生效 | 支持 | N/A |
| `--stat` | 仅支持裸标志；以合成 `a`/`b` 比较规范化补丁；拒绝 `--stat=<...>` | 支持，包括可选 stat 宽度 | N/A |
| `--[no-]dual-color`、`--left-only`、`--right-only`、`-s`/`--no-patch` | 支持 | 支持 | N/A |
| `--notes[=<REF>]` / `--no-notes` | 支持 | 支持 | N/A |
| `--diff-merges`（`off`/`none`、`first-parent`/`1`/`m`、`remerge`/`r`）与 `--remerge-diff` | 支持（限 64 父提交及 16 MiB/32 MiB 父提交读取） | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 范围对比成功完成 | — | `0` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 缺失/歧义修订、超出 256 提交/侧或补丁/对象内存预算、或对象损坏 | `LBR-CLI-003` / `LBR-CLI-002` / `LBR-REPO-002` | `128` |
| 仓库或配置读取失败 | `LBR-IO-001` | `128` |
| 参数个数无效、`--abbrev` 为空或非数字、非法 `--diff-merges`、不支持的 `--stat=<...>` 或参数冲突 | `LBR-CLI-002` | `129` |
