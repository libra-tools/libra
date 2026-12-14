# `libra fmt-merge-msg`

从 `FETCH_HEAD` 格式输入生成合并提交消息。

## 语法

```sh
libra fmt-merge-msg [--log[=<n>] | --no-log] [--into-name <name>] [-F <file> | --file <file>]
```

## 说明

`libra fmt-merge-msg` 从标准输入（或 `-F` / `--file` 指定的文件）读取 `FETCH_HEAD` 格式行（`<oid>\t<not-for-merge>\t<label>`），复用 `merge` 的消息合成器，将组合后的合并提交消息输出到标准输出。

带有 `not-for-merge` 标记的条目会被跳过；空输入或全部条目均为 `not-for-merge` 时以退出码 `0` 结束且 stdout 为空。格式错误的行、无法解析的 OID、缺失对象、指向非提交对象的标签以及非法 `--into-name`（空字符串、纯空白或含控制字符）均会 fail-closed，以退出码 `129`（`LBR-CLI-002`）失败且不污染 stdout。

指向附注标签或嵌套标签（最多 16 层）的 OID 会剥离到目标提交，签名标签会剥离 PGP 签名护甲，非空标签正文在 `--no-log` 与 `--log[=<n>]` 下均会折叠进合并消息（启用 `--log` 时位于 `# By` / `# Via` 统计行与 `* tag '<name>':` 短日志之前）；多目标合并会自动聚合并复数化为 `Merge branches ...` 或 `Merge tags ...`。目标分支后缀 `into <name>` 的抑制遵循级联 `merge.suppressDest` 多值 glob 配置（支持 `WM_PATHNAME` 匹配、空值重置与清空后追加；未配置时默认抑制 `main` 和 `master`）。

指定 `--log`（或 `--log=<n>`）时，会在合并标题后附加 `* <label>:` 短日志（默认上限 20 条，发生截断时标头包含 `(<total> commits)` 并在末尾输出 `  ...`）。当存在多个作者或提交者与当前用户不同时，会在短日志前输出 `# By ...` / `# Via ...` 统计行，其前缀受 `core.commentChar` 配置控制（默认 `#`），而短日志标头 `* <label>:` 保持不变。

## 选项

- `--log[=<n>]`：在短日志中最多包含 `<n>` 条提交标题（省略数值时默认为 `20`）。
- `--no-log`、`--log=0`：同时抑制短日志段落和 `# By` / `# Via` 统计行（附注标签正文仍会折叠输出）。
- `--into-name <name>`：按合并到目标分支 `<name>` 格式化标题（目标抑制遵循 `merge.suppressDest`，默认抑制 `main`/`master`；空值、纯空白或含控制字符会以退出码 `129` `LBR-CLI-002` 拒绝）。
- `-F <file>`、`--file <file>`：从 `<file>` 读取输入（`-` 表示标准输入）。

## 示例

```sh
# 从标准输入读取 FETCH_HEAD 生成合并标题
libra fmt-merge-msg < .libra/FETCH_HEAD

# 从文件读取并输出最多 5 条短日志与统计行
libra fmt-merge-msg --log=5 -F .libra/FETCH_HEAD

# 仅输出合并标题行
libra fmt-merge-msg --no-log < .libra/FETCH_HEAD

# 指定合并目标分支名称
libra fmt-merge-msg --into-name=topic < .libra/FETCH_HEAD
```
