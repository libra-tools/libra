# 仓库 hooks

Libra 按 `core.hooksPath` → `.libra/hooks` → `.git/hooks` 沙箱化优先级运行仓库级生命周期 hook（Wave AC `CSN-06`）。它与外部 AI agent 集成所调用的隐藏命令 `libra hooks` 完全不同。`core.hooksPath` 支持相对路径、绝对路径与 `~/` 展开；将 `core.hooksPath` 设为空字符串（`""`）会显式禁用仓库 hook 而不回退到 `.libra/hooks` 或 `.git/hooks`。`hooks.gitCompatibility` 保持为惰性普通配置键。

## 发现顺序与信任边界

每个生命周期先查找无扩展名文件，再在 Unix 查找 `<name>.sh`、在 Windows
查找 `<name>.ps1`；最多执行一个。若高优先级候选存在但不安全，Libra 会
fail-closed，不会回落到另一个脚本。hooks 目录和 hook 文件都不能是符号链接；
文件必须是普通文件，Unix 上还必须可执行。`libra init` 安装的原样空操作
`pre-commit` 模板只作为示例，不会作为策略执行。超过 16 MiB 的 hook 文件会在
复制或执行前被拒绝。

hook 属于任意代码执行面。Libra 会把选中的文件复制到私有只读执行位置，
使用结构化参数，并通过强制仓库 sandbox 启动。hook 可写当前 worktree 中的
普通文件，但 `.git`、`.libra`、`.codex` 和 `.agents` 受保护。仅 `prepare-commit-msg` 与 `commit-msg` 可写通过 `$1` 传入的原子暂存消息文件（完成后原子写回 `.libra/COMMIT_EDITMSG` 或 `.libra/MERGE_MSG`）。sandbox 禁止写 worktree 外部和访问网络；运行时间
上限为 15 分钟，捕获输出上限为 1 MiB。若无法提供强制 sandbox backend，
自定义 hook 会 fail-closed，绝不降级为无 sandbox 执行。

hook 进程不会继承任意调用方环境变量。Libra 会先清空环境，再只传递当前已有的
`PATH`、home/profile、locale、terminal/timezone、`GIT_EDITOR`、Windows 进程定位变量，以及
下列 hook 变量和命令私有临时目录变量。API token、云凭据、agent socket 等
调用方专属变量不会进入仓库可控代码。

Windows 上由原生 restricted-token + kill-on-close JobObject backend 执行仓库
hook：`.ps1` 通过 PowerShell（`-NoProfile -NonInteractive -ExecutionPolicy Bypass -File`），
`.cmd` / `.bat` 通过 `cmd.exe /V:OFF /S /C`，`.exe` 直接执行，带 `#!` 的无扩展名脚本
通过解析到的解释器（包括 Git for Windows 的 `sh.exe` / `bash.exe`）执行；传给
`powershell` / `cmd.exe` 的路径会去掉 `\\?\` verbatim 前缀。该 backend 会剥离管理权限、
以非提升令牌和干净环境运行，并在退出或超时后回收进程树，但不提供内核级文件系统或网络隔离
（需要 AppContainer/WFP）。Libra 仍会跳过原样内置的空操作模板；自定义 Windows hook 在解释器
或 sandbox 启动失败时 fail-closed。只有评估过策略影响后才应使用下文逃逸阀。

每个 hook 都会收到 `LIBRA_HOOK_NAME`、`LIBRA_DIR`（worktree 私有元数据
目录）、`LIBRA_COMMON_DIR`（共享仓库元数据）、`LIBRA_HOOK_SOURCE`（原始
选中文件）、`LIBRA_WORK_TREE`、`GIT_DIR` 与 `GIT_WORK_TREE`（Wave AH `CSR2-09` / `#718`，与 `LIBRA_*` 一并导出以兼容 `post-checkout` 等 Git hook 脚本）。

## 生命周期

| Hook | 时机与参数 | 失败行为 |
|------|------------|----------|
| `pre-commit` | 提交消息处理前；无参数。 | 阻止提交。 |
| `prepare-commit-msg` | `commit` 的编辑器前，或 merge 编辑器前作用于 `MERGE_MSG`（自动 merge commit 在 `pre-merge-commit` 后）；`<message-file> [source [commit]]`。source 为 `message`、`template`、`merge` 或 `commit`；可原子修改 `$1`。 | 阻止提交。 |
| `commit-msg` | 编辑/trailers 后，或 merge 消息准备后；`<message-file>`；可修改消息文件。 | 阻止提交。 |
| `post-commit` | `commit` 或自动 merge commit 成功后；无参数。amend 时先于 `post-rewrite`。 | advisory：警告但不回滚。 |
| `post-checkout` | checkout/switch 真正改变状态后；`<old-oid> <new-oid> <branch-flag>`，分支/detached 为 `1`，路径恢复为 `0`。already-on/show-current 不运行。 | advisory。 |
| `pre-rebase` | 新 rebase（含 `pull --rebase`）修改本地历史之前；`<upstream> [branch]`。 | 阻止 rebase。 |
| `pre-merge-commit` | 自动 merge commit 之前（含 `merge --continue`）；无参数。fast-forward、squash 或尚未继续的 `--no-commit` 不运行。 | 阻止 merge commit。 |
| `post-merge` | merge 完成后；`<squash-flag>`，squash 为 `1`，普通 merge/fast-forward 为 `0`。already-up-to-date 与冲突结果不运行。 | advisory。 |
| `post-rewrite` | amend 或 rebase 完成后；参数为 `amend` 或 `rebase`，stdin 为多行 `<old-oid> <new-oid>`。 | advisory。 |

blocking hook 启动失败、超时或非零退出时，会在相应 ref/历史变更前中止。
post hook 观察的是已完成变更，因此失败只产生警告，绝不宣称已回滚。人类模式
会重放 hook stdout/stderr；quiet、`--json` 与 `--machine` 会抑制它们，以保持
结构化信封。使用 `--exit-code-on-warning` 时，advisory 失败返回 9，但已记录的
变更仍然完成。

## 逃逸阀

- `libra commit --no-verify` 对齐 Git：跳过 `pre-commit` 与 `commit-msg`，但仍执行 `prepare-commit-msg`；`--disable-pre` 只跳过 `pre-commit`。
- `libra merge --no-verify` 跳过 `pre-merge-commit` 与 `commit-msg`，仍执行 `prepare-commit-msg`（及 `post-commit` / `post-merge`）。
- `LIBRA_NO_HOOKS=1` 在所有命令中跳过全部仓库 hook（包括 `prepare-commit-msg`、`post-*`、checkout、switch、rebase 和 pull）；也接受 `true`、`yes`、`on`。

这些控制会绕过仓库策略。应优先修复 hook 或 sandbox 配置。

## 示例

```sh
cat >.libra/hooks/pre-commit <<'EOF'
#!/bin/sh
cargo test --quiet
EOF
chmod +x .libra/hooks/pre-commit

# 绕过前先评估仓库策略影响。
LIBRA_NO_HOOKS=1 libra rebase main
```

## Wave AF 补充说明（`CSN-09`）

- `commit-msg` 钩子解析（`core.hooksPath` -> `.libra/hooks` -> `.git/hooks`）支持原子消息改写与 `--no-verify`；不可读全局配置容错跳过，损坏本地配置在 SQLite 与 Redb 双后端上均 fail-closed。
