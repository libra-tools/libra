# `libra check-ignore`

报告哪些路径被 Git/Libra ignore 规则忽略（排除）——等价于 `git check-ignore`，同时保留 Libra 扩展文件。

Libra 会读取 Git 标准来源（`.gitignore`、worktree 本地 `info/exclude`、`core.excludesFile`（键名大小写不敏感））以及 Libra 扩展来源（`.libraignore`）。worktree 本地 `info/exclude` 位于**当前 worktree 自己的 gitdir**——`.libra/info/exclude`，Git 布局或双布局树（从 Git 转换、`.git` 与 `.libra` 并存的仓库）还会同时读取 `.git/info/exclude`——按 worktree 独立：每个隔离布局的 linked worktree 只读自己的文件，绝不经 `commondir` 读到其它 worktree 的（与 Git 的仓库级共享有意不同；仓库级共享规则请写在根 `.libraignore`/`.gitignore`）。pre-isolation 的 legacy-symlink worktree 在用 `libra worktree repair --migrate-layout` 迁移前仍与 main 共享 `info/*`。同一目录内 `.libraignore` 优先于 `.gitignore`；更近目录的来源优先于祖先目录；`info/exclude` 和 `core.excludesFile` 是较低优先级 fallback。模式语法使用 Git ignore 语法。使用 `--stdin` 时逐条读取、逐条判定并在读下一条之前写出并 flush（保持 stdin 打开的调用方能立即看到每条结果）。以 `"` 开头的行记录按 Git C 引号规则解引号（不合法的行以 `LBR-CLI-002` 失败），路径仅在需要时加引号（普通 ASCII 空格不加双引号；控制字符 `< 0x20`、`0x7f`、`"`、`\` 以及默认 `core.quotePath=true` 下的非 ASCII 字节才转义并加引号）；`-z` 记录以 NUL 分隔且从不加/解引号（`-z -v` 把四列各作为一个 NUL 字段）。`-z`/`--null` 必须与 `--stdin` 同用；`--quiet` 最多接受一个路径且不得与 `-v` 同用（多个路径配 `--quiet` 输出 `fatal: --quiet is only valid with a single pathname` 并以退出码 128 / `LBR-CLI-002` 失败）；三种误用都在任何匹配前失败。`--quiet` 下 stdout 为空，退出码为 0（被忽略）或 1（未忽略）。`-v` 下命中的**否定规则**（`!pattern`）同样计为有匹配并以 0 退出。相对路径按**调用时的当前目录**解析（而非仓库根），输出原样回显用户给出的路径；`-v` 的来源仍相对仓库根显示；越出仓库根的路径以 `LBR-CLI-003` 失败。未配置 `core.excludesFile` 时全局层回退到 `$XDG_CONFIG_HOME/git/ignore`（`XDG_CONFIG_HOME` 为空时用 `$HOME/.config/git/ignore`）；显式配置会抑制该默认文件。

## 用法

```
libra check-ignore [-v] [-n] [-z] [--no-index] <pathname>...
libra check-ignore [-v] [-n] [-z] [--no-index] --stdin
```

## 说明

对每个 `<pathname>`（命令行给出，或经 `--stdin` 读取），`check-ignore` 按当前 ignore 来源判定，并打印**被忽略**（排除）的路径。它是只读查询，不修改 index 或工作树。

默认情况下，已被 index 跟踪的路径会被报告为**未忽略**（显式 `add` 覆盖规则）。使用 `--no-index` 可对已跟踪路径也按纯模式匹配上报——用于调试为何某路径未如预期被忽略。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `<pathname>...` | 要检查的一个或多个路径。与 `--stdin` 互斥。 | `libra check-ignore build/ a.log` |
| `--stdin` | 从标准输入读取路径（默认换行分隔，配合 `-z` 则 NUL 分隔）。 | `libra check-ignore --stdin < paths.txt` |
| `-z` | 对 `--stdin` 输入和输出使用 NUL（`\0`）分隔，适用于含空白的路径名。 | `libra check-ignore -z --stdin` |
| `-v`, `--verbose` | 对每个匹配路径，额外打印判定规则：`<来源>:<行号>:<模式>\t<路径>`。行号通过扫描来源文件重建。 | `libra check-ignore -v target/` |
| `-n`, `--non-matching` | 同时输出未匹配任何模式的路径（来源/行号/模式字段为空）。需配合 `-v`。 | `libra check-ignore -v -n a.txt b.log` |
| `--no-index` | 不查询 index；即使路径已被跟踪也上报模式匹配。 | `libra check-ignore --no-index tracked.log` |
| `--json` / `--machine` | 结构化输出：`{ results: [{ path, ignored, source?, line?, pattern? }] }`。 | `libra check-ignore --json target/` |

## 退出码

与 Git 对齐：

| 退出码 | 含义 |
|--------|------|
| `0` | 至少一个给定路径被忽略。 |
| `1` | 没有路径被忽略（一种干净信号，而非错误；stderr 无输出）。 |
| `128` | 用法错误（如 `-n` 未配 `-v`、路径与 `--stdin` 同时给出）或不在仓库内。 |

## 输出

- 默认：每行一个被忽略的路径（`-z` 时以 NUL 终止）。
- `-v`：每行 `<来源>:<行号>:<模式>\t<路径>`；`-z` 时四个字段以 NUL 分隔、记录以 NUL 终止。
- `-n`（配合 `-v`）：未匹配路径以空的来源/行号/模式输出。

## 示例

```bash
# target/ 是否被忽略？
libra check-ignore target/

# 显示忽略每个路径的规则
libra check-ignore -v build/ debug.log

# 从其他命令流式读取路径，使用 NUL 分隔
libra ls-files --others -z | libra check-ignore -z --stdin

# 调试：即使已跟踪，该路径是否会匹配某条规则？
libra check-ignore --no-index src/generated.rs

# 面向 agent 的结构化输出
libra check-ignore --json target/ node_modules/
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 检查路径 | `libra check-ignore target/` | `git check-ignore target/` |
| 显示匹配规则 | `libra check-ignore -v target/` | `git check-ignore -v target/` |
| 从 stdin 读取 | `libra check-ignore --stdin` | `git check-ignore --stdin` |
| 忽略 index | `libra check-ignore --no-index p` | `git check-ignore --no-index p` |

未公开（延后）：Git 的 `--exclude`、`--exclude-from`、`--exclude-per-directory` 与完整 pathspec magic。
