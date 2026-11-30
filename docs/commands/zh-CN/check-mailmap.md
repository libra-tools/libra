# `libra check-mailmap`

通过仓库 `.mailmap` 解析 `Name <email>` 联系人 —— `git check-mailmap` 的一个聚焦子集。

## 用法

```
libra check-mailmap [--stdin] [<contact>...]
```

## 说明

check-mailmap --stdin resolves positional contacts before stdin lines.
bare email contacts are resolved from arguments and standard input.
With --stdin, empty input and no positional contacts exits 0 without output.

`check-mailmap` 先解析命令行位置参数中的联系人，若指定 `--stdin` 则继续按 `\n` 逐行读取并解析 stdin 中的每个联系人（包括空行）。联系人解析遵循 Git 规则：输入含 `<` 且其后有 `>` 时，姓名为第一个 `<` 之前的文本（仅去除末尾空白、保留开头空白），邮箱为第一个 `<` 与其后第一个 `>` 之间的原样文本；否则姓名为空，整段文本原样作为邮箱（不做 trim）。任何联系人均不会被拒为非法（例如 `<>` 与 stdin 空行输出 `<>`、`no email here` 输出 `<no email here>`、`Foo <bar` 输出 `<Foo <bar>`、`  bugs@company.xx  ` 输出 `<  bugs@company.xx  >`）。每个解析后的联系人在工作树 `.mailmap` 中查找并按 `Name <email>`（姓名为空时 `<email>`）格式化输出；无 mailmap 匹配的输入同样按该规则格式化。姓名与邮箱按 ASCII 大小写不敏感比较，且 `libra shortlog` 共用同一解析器。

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
| `128` | 不在仓库内，或未给联系人且未使用 --stdin。 |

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

差异与延后项：仅读取工作树 `.mailmap`（暂不支持 `mailmap.file` / `mailmap.blob` 配置）；解析器尚未接入 `log` / `blame` 的作者显示 —— 该集成为已记录的后续项。
