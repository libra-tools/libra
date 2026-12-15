# `libra completions`

为 `libra` CLI 生成 shell completion 脚本。这对应 Lore 的 `completions` 命令和 `git completion` contrib 脚本的人体工学，让 shell 可以 tab 补全 Libra 子命令、标志，以及在显式启用 `--dynamic` 时补全本地仓库与配置中的现有对象。

## 概要

```
libra completions [--bin-name <NAME>] [--dynamic] <shell>
```

`<shell>` 是 `bash`、`zsh`、`fish`、`powershell` 或 `elvish` 之一。

## 说明

默认情况下，`completions` 将请求 shell 的静态 AOT completion 脚本打印到 stdout。脚本通过静态补全元数据边界（`src/internal/completion/`）直接基于 Libra 当前编译的 clap 命令树生成，因此所有公开命令路径、嵌套子命令、标志、可见别名、按特性编译的命令、编译期固定可选值（如 `--conflict`、`--algorithm`、`--object-format`、`--type`、`--profile`、`--state` 与受支持的 agent 名称）以及静态文件/目录路径提示（覆盖核心工作区、底层 plumbing 与 Libra 扩展命令）都与当前构建完全一致，且不会维护第二套解析器或收紧开放式字符串参数的运行时解析。密钥参数与新建名称参数不会附加枚举候选项，revision 与自由文本参数不会获得纯路径提示，静态路径提示也不宣称 Git index 感知过滤或仓库对象发现。（`bash`、`zsh`、`fish` 直接输出静态选项值表与文件/目录提示，包括 bash 的 `compopt -o filenames` / `compopt -o plusdirs`、zsh 的 `_files` / `_files -/` 与 fish 的 `-r -F` / `__fish_complete_directories`；`clap_complete` 的 `powershell` 与 `elvish` AOT 脚本输出子命令与标志名。）

传入 `--dynamic` 可生成按需启用的动态补全注册脚本。在动态模式下，shell 按下 Tab 时会通过 `COMPLETE=<shell>` 回调 `libra`（或 `<NAME>`）计算上下文相关的本地候选项，覆盖：

- 引用与版本对象（本地分支、标签、远端跟踪分支、`HEAD`/`FETCH_HEAD` 等特殊引用、notes 引用、reflog 目标及命令支持的范围表达式；同名歧义引用会展开为完整规范引用名，`switch -c <new>` 等新建目标参数保持不推荐已有引用）
- 已配置的远端名称与本地 refspec 片段（`push`、`fetch`、`pull`、`remote`、`ls-remote`、`agent push --remote` 等；绝不访问网络，也绝不输出含凭据的 URL）
- 已注册的工作树名称与路径（`worktree lock`/`unlock`/`move`/`remove`/`repair`/`doctor`/`umount`，以及 `worktree add` 目标引用）
- Stash 选择器（按栈顺序输出 `stash@{0}`、`stash@{1}`……；说明中不包含文件内容或自定义消息敏感载荷）
- 按上下文区分的 agent 名称（分别对应受支持、当前已启用、已观测、可导入、可启动、skill 与 RPC 选择器；绝不执行外部二进制）
- 捕获会话 ID、检查点 ID 与工作区 ID（遵循消费命令的工作树/仓库作用域规则；说明中不泄露对话记录或提示词内容）
- 作用域内自动化规则名（`automation run --rule`）、操作引用（`op show`/`restore`/`undo`/`redo`/`revert` 的 `@{N}` 与完整操作 ID）以及现有工作树 layer 名称（`layer enable`/`disable`/`remove`/`unapply`）

动态补全回调会在任何副作用启动步骤（迁移、钩子、日志跟踪、自动升级恢复或命令 preflight）之前拦截 `COMPLETE=<shell>`，尊重 `-C`、`--git-dir`、`--work-tree`、`--bare`、`GIT_DIR` 与 `GIT_WORK_TREE`，严格以只读方式打开 SQLite 与 Redb 存储且零持久化写入，执行有界超时（provider 100 ms / 进程 250 ms）与字面前缀过滤后的确定性 500 条上限；在仓库外、存储不可用、锁争用或遇到未知/未来 schema 版本时安全回退为空候选、退出码 `0` 且 stderr 保持干净。

默认情况下，脚本为 `libra` 可执行文件名注册补全。可通过 `--bin-name <NAME>`（例如 `--bin-name lba`）为二进制别名生成补全脚本；`<NAME>` 必须是 1..=64 个 shell 安全的 ASCII 字符（`A-Z`、`a-z`、`0-9`、`_`、`-`），且不能以 `-` 开头。

`completions` 生成命令本身不读取仓库或配置状态，也可在仓库外工作。

安装方式是把脚本重定向到 shell 会加载 completions 的位置，或用 `eval` 将其加载到当前 shell 做一次性会话使用。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `<shell>` | 目标 shell：`bash`、`zsh`、`fish`、`powershell` 或 `elvish`。 | `libra completions zsh` |
| `--bin-name <NAME>` | 在生成脚本中注册的可执行文件名（1..=64 位 ASCII 字母/数字/`_`/`-`，不能以 `-` 开头；默认 `libra`）。 | `libra completions bash --bin-name lba` |
| `--dynamic` | 输出按需启用的动态补全注册脚本，在 Tab 补全时严格只读查询本地仓库对象，而不生成静态 AOT 脚本。 | `libra completions bash --dynamic` |
| `--json` / `--machine` | 结构化输出：`{ shell, script }`。 | `libra --json completions bash` |

## 退出码

| 代码 | 含义 |
|------|------|
| `0` | Completion 脚本已写出。 |
| `129` | 未知/缺失 shell 参数或非法 `--bin-name`（Git 风格 clap 用法错误）。 |

## 示例

### 静态 AOT 补全 — POSIX Shell（bash、zsh、fish、elvish）

```bash
# bash：安装到当前用户补全目录
mkdir -p "$HOME/.local/share/bash-completion/completions"
libra completions bash > "$HOME/.local/share/bash-completion/completions/libra"

# bash：使用 --bin-name 为 `lba` 别名生成补全脚本
libra completions bash --bin-name lba > "$HOME/.local/share/bash-completion/completions/lba"

# zsh：放入 $fpath 中的某个目录
mkdir -p "$HOME/.zsh/completions"
libra completions zsh > "$HOME/.zsh/completions/_libra"
libra completions zsh --bin-name lba > "$HOME/.zsh/completions/_lba"

# fish
mkdir -p "$HOME/.config/fish/completions"
libra completions fish > "$HOME/.config/fish/completions/libra.fish"
libra completions fish --bin-name lba > "$HOME/.config/fish/completions/lba.fish"

# elvish
mkdir -p "$HOME/.config/elvish/lib"
libra completions elvish > "$HOME/.config/elvish/lib/libra.elv"
libra completions elvish --bin-name lba > "$HOME/.config/elvish/lib/lba.elv"

# 不安装，直接加载到当前 shell
eval "$(libra completions bash)"

# 面向工具的结构化输出
libra --json completions bash
```

### 按需启用的动态补全（`--dynamic`）

```bash
# bash：为 `libra` 与 `lba` 注册动态补全
eval "$(libra completions bash --dynamic)"
eval "$(lba completions bash --dynamic --bin-name lba)"

# zsh
source <(libra completions zsh --dynamic)
source <(lba completions zsh --dynamic --bin-name lba)

# fish
libra completions fish --dynamic | source
lba completions fish --dynamic --bin-name lba | source

# elvish
eval (libra completions elvish --dynamic | slurp)
eval (lba completions elvish --dynamic --bin-name lba | slurp)
```

### Windows PowerShell

```powershell
# 将静态补全脚本保存到用户目录，并在 $PROFILE 中 dot-source
New-Item -ItemType Directory -Force -Path (Join-Path $HOME '.config\libra\completions') | Out-Null
libra completions powershell | Set-Content -Path (Join-Path $HOME '.config\libra\completions\libra.ps1') -Encoding UTF8
# 然后在 $PROFILE 中添加：. (Join-Path $HOME '.config\libra\completions\libra.ps1')

# 使用 --bin-name lba 为 `lba` 别名注册补全
libra completions powershell --bin-name lba | Set-Content -Path (Join-Path $HOME '.config\libra\completions\lba.ps1') -Encoding UTF8
# 然后在 $PROFILE 中添加：. (Join-Path $HOME '.config\libra\completions\lba.ps1')

# 在 PowerShell 中按需注册动态补全
libra completions powershell --dynamic | Set-Content -Path (Join-Path $HOME '.config\libra\completions\libra-dynamic.ps1') -Encoding UTF8
lba completions powershell --dynamic --bin-name lba | Set-Content -Path (Join-Path $HOME '.config\libra\completions\lba-dynamic.ps1') -Encoding UTF8
# 然后在 $PROFILE 中 dot-source 对应文件（或在当前会话中 Invoke-Expression）
```

> `install.sh`（POSIX）与 `install.ps1`（Windows PowerShell）在安装成功后都会打印上述可选的静态补全安装指引（启用 `lba` 别名时一并给出 `--bin-name lba` 命令）；安装脚本绝不会自动写入任何 shell 补全文件或修改 PowerShell `$PROFILE`。

## 与 Git 对比

Git 没有 `git completions` 子命令；completion 脚本位于 `contrib/completion` 目录并需要手动 source。Libra 将生成器直接暴露为 `libra completions <shell>`，因此该命令在 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md) 中分类为 `intentionally-different`。
