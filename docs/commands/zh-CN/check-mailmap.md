# `libra check-mailmap`

通过仓库 mailmap 来源（`.mailmap`、`mailmap.blob` 与 `mailmap.file`）解析 `Name <email>` 联系人 —— `git check-mailmap` 的一个聚焦子集。

## 用法

```
libra check-mailmap [--stdin] [<contact>...]
```

## 说明

check-mailmap --stdin resolves positional contacts before stdin lines.
bare email contacts are resolved from arguments and standard input.
With --stdin, empty input and no positional contacts exits 0 without output.

`check-mailmap` 先解析命令行位置参数中的联系人，若指定 `--stdin` 则继续按 `\n` 逐行读取并解析 stdin 中的每个联系人（包括空行）。联系人解析遵循 Git 规则：输入含 `<` 且其后有 `>` 时，姓名为第一个 `<` 之前的文本（仅去除末尾空白、保留开头空白），邮箱为第一个 `<` 与其后第一个 `>` 之间的原样文本；否则姓名为空，整段文本原样作为邮箱（不做 trim）。任何联系人均不会被拒为非法（例如 `<>` 与 stdin 空行输出 `<>`、`no email here` 输出 `<no email here>`、`Foo <bar` 输出 `<Foo <bar>`、`  bugs@company.xx  ` 输出 `<  bugs@company.xx  >`）。每个解析后的联系人按仓库 mailmap 来源（工作树 `.mailmap`、`mailmap.blob`、`mailmap.file`）查找并按 `Name <email>`（姓名为空时 `<email>`）格式化输出；无 mailmap 匹配的输入同样按该规则格式化。姓名与邮箱按 ASCII 大小写不敏感比较，`libra cat-file --use-mailmap` 共用同一仓库 mailmap 加载器，`libra shortlog` 共用同一解析器。

`.mailmap` 行采用常见的 Git 形式：

```
Proper Name <proper@example.com>
<proper@example.com> <commit@example.com>
Proper Name <proper@example.com> <commit@example.com>
Proper Name <proper@example.com> Commit Name <commit@example.com>
```

对同一 email，带 commit 名字的 `(name, email)` 规则优先于仅 email 的规则，与 Git 一致。注释（`#`）与空行被忽略。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `<contact>...` | 要解析的联系人（`Name <email>` 或裸 email）。 | `libra check-mailmap 'Bob <bob@old>'` |
| `--stdin` | 先解析命令行位置参数中的联系人，再从 stdin 按 `\n` 逐行读取更多联系人（包括空行）。 | `… \| libra check-mailmap --stdin` |
| `--json` / `--machine` | 结构化输出：`{ contacts: [...] }`。 | `libra --json check-mailmap 'B <b@x>'` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 已打印解析后的联系人（或带 `--stdin` 且无位置参数与空 stdin）。 |
| `128` | 不在仓库内，未给联系人且未使用 `--stdin`，配置读取失败，或显式配置的 `mailmap.blob` / `mailmap.file` / `.mailmap` 无效或不可读。 |

## 示例

```bash
echo 'Old Name <old@example.com>' | libra check-mailmap --stdin
libra check-mailmap 'Old Name <old@example.com>' 'Other <other@example.com>'
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 解析联系人 | `libra check-mailmap '<c>'` | `git check-mailmap '<c>'` |
| 从 stdin | `libra check-mailmap --stdin` | `git check-mailmap --stdin` |

mailmap 来源与优先级（与 Git 一致）：

1. 工作树 `.mailmap`（非裸仓库且存在时）最先读取；
2. 其次读取 `mailmap.blob`（裸仓库未显式配置 `mailmap.blob` 时默认回退到 `HEAD:.mailmap`），其条目覆盖工作树 `.mailmap`；
3. 最后读取 `mailmap.file`（相对工作树根路径或 `~` 展开路径），其条目同时覆盖 `.mailmap` 与 `mailmap.blob`。

错误处理：读取 `mailmap.blob` 或 `mailmap.file` 配置失败时以退出码 `128` 失败。当显式配置了非空 `mailmap.blob` 时，对象解析失败、对象不存在、非 blob 对象、超过 4 MiB 上限或存储读取错误都会严格以退出码 `128` 失败关闭，而不会静默返回不完整的映射；在未配置 `mailmap.blob` 的裸仓库中，默认的 `HEAD:.mailmap` 不存在时按 Git 规则静默忽略。

解析器已接入 `libra check-mailmap`、`libra cat-file --use-mailmap` / `--mailmap` 与 `libra shortlog`；接入 `log` / `blame` 的作者显示仍为已记录的后续项。
