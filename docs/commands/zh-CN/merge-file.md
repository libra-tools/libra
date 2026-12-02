# `libra merge-file`

执行文件级三路合并 —— `git merge-file` 的一个聚焦子集。以共同祖先 `<base>` 为基准，把 `<current>` 与 `<other>` 合并，复用 `libra merge` 对 blob 内容所用的同一个 `diffy` 三路合并，因此冲突标记完全一致。

## 用法

```
libra merge-file [--object-id] [-p|--stdout] [--diff3] [-q|--quiet] [--ours|--theirs|--union] [-L <label>]... [--marker-size=<n>] [--diff-algorithm=<algorithm>] <current> <base> <other>
```

## 说明

`merge-file` 把从 `<base>` 到 `<other>` 的更改并入 `<current>`。两侧改了同一区域时记录冲突标记，默认以输入文件名作标签（可用最多三个 `-L <label>` 覆盖）：

```
<<<<<<< <current>
...<current> 的行...
=======
...<other> 的行...
>>>>>>> <other>
```

带 `--diff3` 或配置 `merge.conflictStyle=diff3`（仓内按 worktree → local → global → system 层叠，仓外按 global → system 层叠）时，base 段落出现在 `|||||||` 与 `=======` 之间。显式 `--diff3` 覆盖有效的 `merge` 配置；非法 `merge.conflictStyle` 即使指定 `--diff3` 也会先以 `128` 报错；`zdiff3` 会明确报尚不支持，不会静默回退为 `merge`。在默认 `merge` 样式下，冲突细化遵循 Git 的 `XDL_MERGE_ZEALOUS_ALNUM` 规则：对冲突块内的共同行进行细化，并将间距不超过 3 行或全为非 ASCII 字母数字行的相邻冲突合并为单个冲突块。

带 `--diff-algorithm=<algorithm>` 时，三路合并使用所选 diff 后端（`myers`/`default` 或 `histogram`，后者在结构化 C/代码变更上可避免虚假冲突）。未知算法在读写文件前以 `129`（`LBR-CLI-002`）拒绝；`minimal` 与 `patience` 明确以 `128`（`LBR-UNSUPPORTED-001`）拒绝。

使用 `--union`（或 `union` merge driver）时，冲突块依次拼接 `<current>` 与 `<other>`；若 `<current>` 末尾无换行符，会在两侧之间插入分隔换行（前文为 CRLF 时用 `\r\n`，否则用 `\n`），且当 `<other>` 原本无末尾换行时不会多加尾随换行。

默认把结果写回 `<current>`；带 `-p` 则打印到 stdout、不改文件。在仓库内就地写入时，原 `<current>` 会先复制到本 worktree local gitdir 的 `merge-file-backup/`（每个 worktree 各自持有备份，互不干扰）：干净合并后删除备份，仍有冲突时保留并提示。

三个参数按原始字节读取；不要求它们被跟踪或对应已存 blob。

在 Libra 仓库内，`<current>` 路径与 `libra merge` 共用 `merge`
gitattribute 和 `merge.default` 分派：`text` 是普通的标记式文本合并，
`binary` 在冲突时保留完整 current 内容且不写标记，`union` 在每个
重叠区域依次保留 current、other。未知名称回退 `text`。仓库外没有
attributes/config 来源，因此 `merge-file` 恒用 `text`。包含 NUL 字节的
输入仍会在 driver 分派前被拒绝。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `--object-id` | 将 `<current>`、`<base>` 与 `<other>` 按对象标识而非工作区文件路径处理。同时支持普通与 linked SHA-1/SHA-256 worktree 中的完整 blob OID（40 位 SHA-1 或 64 位 SHA-256，与所选仓库 hash 格式匹配）及规范仓根相对 `:path` index 路径（按仓库激活的 hash 格式读取当前 worktree 自身 index 的 stage 0，不借用主工作树或其它仓库的 index；hash-kind 长度错配、index 格式错配、缺失或非 blob OID 以及 index 缺失路径均在合并与写入前以退出码 `128` 失败）。带 `-p`/`--stdout` 时，干净合并（退出 `0`）与冲突正文输出（默认使用原始参数或 `-L` 自定义标签，退出 `1`，stderr 静默）均严格只读（对象库/index/refs/工作树不变）。省略 `-p`/`--stdout` 时，干净合并（退出 `0`）与冲突合并（默认原始参数或 `-L` 自定义标签，退出 `1`，stderr 静默）均将结果以内容寻址 blob 写入当前所选仓库对象库并向 stdout 打印 `<oid>\n`，不修改 index/refs/工作树（对象不可变、forward-only：已写入的 blob 不会因后续 stdout 失败而被自动删除）。解析前白名单明确拒绝绝对路径、`..` 越界、stage `:0:`–`:3:`、revision/tree 表达式与搜索表达式，且不会回退为文件路径读取。同时支持 `--json` 与 `--machine`（单行 NDJSON）结构化输出。 | `libra merge-file --object-id -p :ours.txt :orig.txt :theirs.txt` |
| `-p`, `--stdout` | 把合并结果打印到 stdout；不修改 `<current>`。 | `libra merge-file -p a b c` |
| `--diff3` | 在冲突标记中包含 `<base>` 段落。 | `libra merge-file --diff3 -p a b c` |
| `--diff-algorithm <ALGORITHM>` | 选择三路合并所用的 diff 算法：`myers`（或 `default`）或 `histogram`。未知取值在写入前以退出码 `129`（`LBR-CLI-002`）失败；`minimal` 与 `patience` 以 `128`（`LBR-UNSUPPORTED-001`）拒绝。 | `libra merge-file --diff-algorithm=histogram -p ours.c base.c theirs.c` |
| `-q`, `--quiet` | 不在 stderr 上提示冲突。 | `libra merge-file -q a b c` |
| `--json` / `--machine` | 结构化输出（`--machine` 输出单行 NDJSON）：`{ conflict, written, merged?, oid? }`（`merged` 仅 `-p` 时输出且 `written: false`；`oid` 仅 `--object-id` 非 `-p` 时输出且 `written: true`）。不混入原始正文或裸 OID；干净合并退出 `0`，冲突退出 `1`。 | `libra --json merge-file --object-id :ours.txt :orig.txt :theirs.txt` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 干净合并（无冲突）。 |
| `1` | 合并产生冲突（仍输出标记）。无论冲突数量，固定为 `1`。 |
| `128` | 错误：输入缺失/不可读、二进制文件（检测到 NUL 字节）、暂未支持的选项/取值或非法 `merge.conflictStyle`。 |
| `129` | 用法错误：未知 `--diff-algorithm` 或非法 CLI 参数。 |

## 示例

```bash
# 打印合并结果，不动任何文件
libra merge-file -p ours.txt base.txt theirs.txt

# 就地合并进 ours.txt（备份在本 worktree 的 merge-file-backup/）
libra merge-file ours.txt base.txt theirs.txt

# diff3 风格标记，同时展示共同祖先
libra merge-file --diff3 -p ours.txt base.txt theirs.txt

# 使用 histogram diff 算法避免结构化代码的虚假冲突
libra merge-file --diff-algorithm=histogram -p ours.c base.c theirs.c

# 合并三个暂存区 index blob 并持久化结果 blob（干净或冲突均适用）
libra merge-file --object-id :ours.txt :orig.txt :theirs.txt

# 持久化自定义标签冲突 blob 并输出单行 NDJSON 结果
libra --machine merge-file --object-id -L mine -L base -L theirs :ours.txt :orig.txt :theirs.txt
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 三路合并到 stdout | `libra merge-file -p a b c` | `git merge-file -p a b c` |
| 就地合并 | `libra merge-file a b c` | `git merge-file a b c` |
| diff3 标记 | `libra merge-file --diff3 …` | `git merge-file --diff3 …` |
| histogram 算法 | `libra merge-file --diff-algorithm=histogram …` | `git merge-file --diff-algorithm=histogram …` |
| 对象模式（stdout 或持久化 blob） | `libra merge-file --object-id [-p] :o :b :t` | `git merge-file --object-id [-p] :o :b :t` |

差异与延后项：默认冲突标记标签为输入文件名（`--object-id` 模式下为原始参数，与 Git 一致），支持 `-L <label>`、`--ours` / `--theirs` / `--union`、`--marker-size` 与 `--diff-algorithm=<myers|histogram>`（`minimal`/`patience` 延后）；默认 `merge` 样式启用 `XDL_MERGE_ZEALOUS_ALNUM` 冲突块化简；冲突退出码固定为 `1`（Git 报告冲突数量）；`--object-id` 支持普通与 linked SHA-1/SHA-256 worktree 下完整 blob OID 与规范仓根 `:path` index 条目（读取当前 worktree 自身 index 与共享对象库，并校验 hash-kind 长度/格式错配）：`-p` 支持只读干净与冲突输出，省略 `-p` 支持干净与默认/自定义 `-L` 标签冲突的结果 blob 持久化并输出 `<oid>\n`，`--json`/`--machine` 均支持 `{ conflict, written, merged?, oid? }` 结构化输出且不混写原始正文或裸 OID（stage `:0:`–`:3:` 与相对 cwd 的 `:./`/`:../` 语法延后）；`zdiff3` 暂未支持。
