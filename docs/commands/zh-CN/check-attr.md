# `libra check-attr`

报告一个或多个路径的 Git/Libra attributes——Libra 版的 `git check-attr`。

> 有意差异（见
> [`docs/development/commands/_compatibility.md`](../../development/commands/_compatibility.md)
> 决策 **D5**）：Libra **不**实现 Git `.gitattributes` 的 smudge/clean filter 桥接。
> `check-attr` 是对 attributes 的只读查询，而非 filter 驱动。

Attributes 来源按从低到高的优先级应用：`core.attributesFile`（键名大小写不敏感）、从根到子目录的 `.gitattributes`、同目录 `.libra_attributes`、最后是 worktree 本地 `info/attributes`——即**当前 worktree 自己 gitdir** 下的 `.libra/info/attributes`，Git 布局或双布局树（从 Git 转换、`.git` 与 `.libra` 并存）还会同时读取 `.git/info/attributes`。未配置 `core.attributesFile` 时，全局层回退到 Git 的 XDG 默认文件：`$XDG_CONFIG_HOME/git/attributes`，`XDG_CONFIG_HOME` 为空时用 `$HOME/.config/git/attributes`；显式配置会抑制该默认文件（即使配置的路径不存在）。Libra 扩展文件会覆盖同目录 `.gitattributes` 的匹配规则，而 `info/attributes` 保持 Git 的最高优先级工作树本地层级；它按 worktree 独立——每个隔离布局的 linked worktree 只读自己的文件，绝不经 `commondir` 读到其它 worktree 的（与 Git 的仓库级共享有意不同；pre-isolation 的 legacy-symlink worktree 迁移前仍与 main 共享）。

## 用法

```
libra check-attr [-z] <attr>... [--] <pathname>...
libra check-attr [-z] -a | --all [--] <pathname>...
libra check-attr [-z] (<attr>... | --all) --stdin
```

## 说明

对每个 `(路径, 属性)` 组合，`check-attr` 打印属性值。取值之一：

- `lfs` —— 当 `filter` 属性命中（某个 attributes 来源有匹配该路径的 `filter=lfs` 模式）。
- `set` / `unset` —— 裸属性或 `-attr` 规则。
- `unspecified` —— 该属性未在路径上设置。

`--all` 按 Git 的属性**登记次序**而非字母序列出：内置（`binary`、`diff`、`merge`、`text`）最先，其余按属性文件读取次序首次出现时登记——全局（`core.attributesFile`）→ 根 `.gitattributes` 再 `.libra_attributes` → `info/attributes` → 子目录文件由浅到深。

`--all` 仅报告路径上**已设置**的属性（例如 `filter: lfs` 或 `diff: <driver>`）。

命令成功时总是退出 `0`（即使所有属性都是 `unspecified`）；用法或仓库错误退出 `128`。

## 参数形式

属性名与路径都是位置参数，按以下规则区分：

- `--all`：所有位置参数都是路径。
- 显式 `--`：之前是属性，之后是路径。
- `--stdin`：位置参数是属性名，路径从标准输入读取。
- 否则：**第一个**位置参数是属性，其余是路径（多个属性请用 `--`）。

根 `.gitattributes`/`.libra_attributes`、`info/attributes` 或 `core.attributesFile` 中的 `[attr]<name> <assignments>` 行定义宏。对宏名做 `Set` 赋值时会在原位展开其正文（宏可引用宏；展开用显式工作栈，因此超长链也能处理）；`!macro` 会阻断此前的展开。内置 `binary` 宏在最低优先级展开为 `-diff -merge -text`。同名宏按来源优先级解析（`info/attributes` > 根文件 > `core.attributesFile` > 内置），同一文件内以后一个定义为准。子目录属性文件中的宏定义被忽略；每个属性按来源优先级从高到低首次赋值者胜。

属性名会在读取任何路径或标准输入之前校验：必须非空、只含 `[-A-Za-z0-9_.]` 且不以 `-` 开头。非法名称以 `<name>: not a valid attribute name`（`LBR-CLI-002`）失败；`--all` 与 `--` 之前的属性名同用会报 `Attributes and --all both specified`（`LBR-CLI-002`）。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `<attr>...` | 要查询的属性名。 | `libra check-attr filter a.bin` |
| `<pathname>...` | 要检查的路径（在 `--` 之后，或紧跟属性）。 | `libra check-attr filter -- a.bin b.c` |
| `-a`, `--all` | 报告每个路径上已设置的全部属性。 | `libra check-attr --all data.bin` |
| `--stdin` | 从标准输入读取路径。 | `libra check-attr filter --stdin` |
| `-z` | 对 `--stdin` 输入和输出使用 NUL 分隔。 | `libra check-attr -z filter --stdin` |
| `--json` / `--machine` | 结构化输出：`{ results: [{ path, attr, value }] }`。 | `libra check-attr --json filter a.bin` |

## 输出

- 默认：每行 `<路径>: <属性>: <值>`。
- `-z`：三个字段以 NUL 分隔，每条记录以 NUL 终止。

## 示例

```bash
# a.bin 是否走 LFS filter？
libra check-attr filter a.bin
# -> a.bin: filter: lfs   （若某个 attributes 来源跟踪 *.bin）

# 查询多个属性（用 -- 分隔）
libra check-attr filter text -- a.bin notes.txt

# 路径上已设置的全部属性
libra check-attr --all a.bin

# 从其他命令流式读取路径
libra ls-files -z | libra check-attr -z filter --stdin

# 面向 agent 的结构化输出
libra check-attr --json filter a.bin
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 查询属性 | `libra check-attr filter a.bin` | `git check-attr filter a.bin` |
| 全部属性 | `libra check-attr --all a.bin` | `git check-attr --all a.bin` |
| 从 stdin | `libra check-attr filter --stdin` | `git check-attr filter --stdin` |

Libra 读取 `filter`、`diff`、`export-ignore` 等属性，但不运行 smudge/clean filter。`--cached` 从索引读取属性文件，`--source=<tree>` 从树读取（两者互斥）；attributes 宏展开已支持。
