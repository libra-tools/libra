# `libra am`

把一个或多个纯文本 `format-patch` 邮件文件依次应用为提交。每个提交保留邮件中的 subject/body、author 和 `Date:`；committer 使用当前 Libra 身份。

## 用法

```text
libra am [-3 | --3way | --no-3way] [-p<n>] [-C<n>] [--directory=<dir>]
         [-q | --quiet | --no-quiet] [-s | --signoff | --no-signoff]
         [--whitespace=<action>] [--quoted-cr=<action>] [--empty=<stop|drop|keep> | --allow-empty] [<patch|mbox|->...]
libra am [-q | --quiet | --no-quiet] [--signoff | --no-signoff] --continue
libra am [-3 | --3way | --no-3way] [-q | --quiet | --no-quiet] [--signoff | --no-signoff] --retry
libra am [-q | --quiet | --no-quiet] --skip
libra am --abort
```

## 行为

新 series 可在本地分支（含 unborn）或 detached HEAD 上启动，并且不能有 staged 或 tracked 工作树改动。无关的 untracked 文件会保留；但只要任一邮件会触及已有的 non-index 路径（包括 ignored 路径），命令就会在保存 sequencer 状态前拒绝。邮件总输入上限为 64 MiB，邮件数上限为 10,000；文件输入须为普通文件（目录、FIFO 与特殊设备会非阻塞拒绝）。

每个输入可以是单封邮件或一个 mbox：首行是 mbox `From ` envelope 行的文件（或标准输入）会被切分为其中的每封邮件、按序应用。envelope 判定为 ctime 形状（`hh:mm:ss` 时间 token 后紧跟 4 位年份，年份后允许时区/UUCP 尾巴），因此 `From my reading of RFC 9110` 这类正文散文绝不会切开邮件；正文内容（包括 `>From ` quoting）按 git 默认（mboxo）读取方式逐字节保留。启动时省略 `<patch>` 参数（或显式传入 `-`，最多一次）会从标准输入读取一封邮件或一个 mbox；完整邮件内容持久化在 sequencer 状态中，因此 `--continue` / `--skip` / `--abort` 不会重读标准输入，并与文件 series 行为一致。多邮件来源在输出与状态中带位置标签 `<source>#<n>`。

写入前，补丁会经过与 `apply` 共享的预处理管线：quoted-prefix 路径头规范化（`"a/"...`、`"b/"...`）、已验证 SVN 空删除元数据投影、hunk 校验、可选 `--whitespace=fix`（修复新增行尾随空白、行首 tab 前空格及文件尾新增空行，保持上下文行不变）、`-p<n>` 路径剥离（默认 `1`）及随后的规范化 `--directory=<dir>` 目录投影，再执行路径安全检查。`-C<n>` 指定每个 hunk 变更前后至少需匹配的上下文行数（`-C0` 执行有界零外围上下文匹配，但仍拒绝不匹配的删除行、越界插入与空变更 hunk）。这些选项持久化在 sequencer 状态中，在整个 series 期间保持一致。

除纯文本 diff 外，邮件还可携带 git 扩展 section：`GIT binary patch`
载荷（`literal` 与 `delta` 两种，base85 + zlib 解码并有界解压）、
`rename from`/`rename to`（带或不带内容 hunks——源删除与目标在同一提交中
一并暂存）、`copy from`/`copy to`，以及仅改 mode 的 `old mode`/`new mode`
变更（可执行位直接写入工作树并暂存）。所有扩展目标都经过同一 path-safety
检查。

mail parser 接受 UTF-8 邮件与 `7bit`、`8bit`、`binary`、quoted-printable、
base64 transfer encoding——single-part `text/plain`，或 MIME multipart 容器
（`multipart/mixed`/`alternative`，嵌套有深度上限）：按声明的 boundary 切分，
每个受支持的 text part（`text/plain`、`text/x-patch`、`text/x-diff`）按各自的
transfer encoding 解码并按序拼接，HTML alternative 与二进制附件被跳过，没有任何
受支持 text part 的 multipart 邮件 fail-closed。因此 `format-patch --attach`
的输出可直接应用。使用 `--quoted-cr=strip`（或按 `local → global → system` 严格级联配置的 `mailinfo.quotedCr=strip`，CLI 显式值优先）时，会删除 `quoted-printable` 与 `base64` 传输解码后行尾 CRLF 中的 CR，同时保留 LF 与行内独立 CR；未设置时原样保留解码后的 CRLF 且不输出额外 stderr 警告（相对 Git 默认 `warn` 的有意兼容差异，见 `DEFER-AM-01`；其他显式值如 `warn`/`nowarn` 会在写入 sequencer 状态前明确拒绝）。它读取 `From:`、`Date:`、`Subject:`，清理前导 `[PATCH ...]`，支持标准 in-body `From:` 覆盖，并从 `---` 分隔线之后提取文本 `diff --git`。UTF-8/US-ASCII 的 RFC 2047 `B`/`Q` encoded word 会被解码。

每个目标都会拒绝绝对路径、空/`.`/`..` 路径组件、NUL、`.libra/` 和已有 symlink 路径组件。单封邮件中的所有文件会先全部试应用，再进行第一次写入。文件替换使用原子 rename；内容补丁保留已有 permission bits。

工作树写入前会先持久化 sequencer 状态，并显式记录分支或 detached HEAD 身份（兼容旧版 branch payload）。每个成功提交会在同一事务中推进当前分支（或仅推进当前 worktree 的 detached HEAD，不创建或改写任何分支引用）、写 reflog，并推进或清除 `am` 位置。`--continue`/`--skip`/`--abort` 拒绝分支与 detached HEAD 身份混用；`--continue`/`--skip` 拒绝在 sequencer 之外移动的 HEAD；`--abort` 在分支与 detached HEAD 下均保留暂停后新增提交的保护。如果中断发生在状态保存后、当前邮件尚未写入前（包括两次 commit 之间），`--continue` 会重试该邮件。`--abort` 恢复原始 HEAD、index 和 tracked 工作树；如果中断发生在新文件写入后、stage 前，也会清理该新文件目标。

## Hooks

applypatch hook 族从 `.libra/hooks` 经沙箱化 repo-hook runner 运行（与 commit
hooks 同一契约；`LIBRA_NO_HOOKS=1` 可旁路）：

- `applypatch-msg <msg-file>`——在任何工作树写入之前。拟提交信息写入当前
  worktree 的 `COMMIT_EDITMSG`（唯一可写 hook 文件）；hook 可原地编辑；非零
  退出拒绝该邮件，series 保持可恢复。
- `pre-applypatch`——工作树写入并暂存之后、提交之前；非零退出使 series 带着
  已暂存改动暂停。它同样把关决议后的 `--continue` 提交（Git `--resolved`
  语义）；`applypatch-msg` 不会在该路径重跑。
- `post-applypatch`——提交之后；advisory（失败只警告，绝不使已应用邮件失败）。

## 冲突恢复

使用 `-3`/`--3way`（或未显式指定 `--3way`/`--no-3way` 且 `am.threeWay = true` 时；显式标志按最后出现者优先），无法应用的文本补丁会回退到三方合并：base 取 `index` 头记录的旧 blob（从本地对象库解析；缩写 id 仅在无歧义时解析），theirs 为补丁应用到该 base 的结果，ours 为当前内容。合并干净则静默应用；有冲突则把 `<<<<<<<` 标记写入工作树，同时在索引中写入未合并的 `1`/`2`/`3`（base/ours/theirs）stages（其余干净变更正常暂存）并暂停 series（解决、暂存、`--continue`）。base 不在本地时保持普通拒绝——回退绝不伪造内容。`am.threeWay` / `-3` / `--no-3way` 的解析结果持久化在 series 状态中，暂停后修改配置不会改变当前会话。`am.threeWay` 严格遵循 local → global → system 三层覆盖与键名大小写不敏感的 Git 布尔/整数解析（非法或空值在 claim state 前拒绝；传播 local/global 读取或解密错误；跳过未来 schema 的 global 库并发出警告；跳过不可读 system 库）。

不使用 `-3`（或指定 `--no-3way`）时，补丁无法应用则当前 HEAD 不动，并保留可恢复的 series：

1. 手工解决受影响路径；
2. 用 `libra add` 只 stage 当前补丁包含的路径；
3. 运行 `libra am --continue`。

当会话在无冲突标记且索引与工作树均洁净的状态下暂停时，可使用 `--retry`（可选配合一次性 `-3`/`--3way`/`--no-3way` 覆盖当前邮件，不修改持久化的 series 配置）安全重试当前补丁；若无会话、HEAD/分支身份漂移、处于冲突暂停态、存在任何 unmerged/staged/unstaged tracked 改动、存在与补丁目标冲突的未跟踪路径，或索引/目标读取失败，会在任何写入或 hook 执行前拒绝，绝不执行 `reset --hard` 或删除未跟踪文件。`--skip` 丢弃当前补丁并继续下一封邮件；`--abort` 丢弃整个 series 并恢复 `am` 前状态。

**unborn 起点 `--abort`：** 当 `am` 在 unborn 分支上于首封邮件即暂停（当前 `HEAD` 缺失）或于后续邮件暂停时，没有 `am` 前的 tip 可恢复。`--abort` 会把索引与 tracked 工作树复原到空树、删除已应用邮件创建的分支引用（首封暂停时无需删除）、保持 `HEAD` 符号指向该分支（保持或回到 unborn），保留无关未跟踪文件，并清除 `am` sequencer 状态。在 SQLite 后端，空树复原后的分支删除与 sequencer 清除在同一写事务提交；删除前会再次比较分支引用，若被并发移动则回滚并以同一 `LBR-REPO-003` 保护拒绝，保留移动后的分支与会话。如果 `HEAD` 已存在且不等于暂停点（例如首封失败后用户另行提交），`--abort` 会以既有 `LBR-REPO-003` 保护拒绝，并给出 unborn 专用提示，不会删除用户提交；请先把提交保存到另一分支（与 Git 告警后清除状态、不回退的行为有意不同）。unborn 起点暂停后的 `--continue`/`--skip` 尚未支持（DEFER-SA-20）；请用 `--abort` 退出，且存在暂停的 unborn 起点 `am` 会话时须先执行 `libra am --abort` 再降级 Libra。

## 换行比较

干净度预检遵循显式 `text`/`eol` 规则，因此等价的 CRLF 表示不会阻止应用邮件补丁。真实未暂存修改和已有序列或冲突状态仍保留原有保护。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

## 选项

| 选项 | 含义 |
|---|---|
| `-3`, `--3way` | 启用三方合并回退（覆盖 `am.threeWay` 与更早的 `--no-3way`，并持久化到当前 series）。 |
| `--no-3way` | 禁用三方合并回退，覆盖 `am.threeWay = true` 与更早的 `-3`/`--3way`。 |
| `-p <n>` | 剥离补丁路径的前 `<n>` 级组件（默认 `1`），持久化用于目标发现、状态重载、prepare 与三方 base 查找。 |
| `-C <n>` | 要求每个 hunk 变更前后至少匹配 `<n>` 行上下文（非负整数；`-C0` 执行有界匹配，仍拒绝不匹配删除行或越界插入）。 |
| `--directory=<dir>` | 在 `-p<n>` 剥离后向所有目标路径前置规范化相对目录 `<dir>`（拒绝绝对路径与前导 `../` 逃逸）。 |
| `-q`, `--quiet` | 抑制 `Applying:` 进度输出；与 `--no-quiet` 按跨层级真实命令行最后出现者生效（如 `libra -q am --no-quiet` 与 `libra am --no-quiet -q`）。 |
| `--no-quiet` | 覆盖更早出现的 `-q`/`--quiet` 并恢复 `Applying:` 输出（含 `--continue`/`--retry`/`--skip`）；不解除 `--machine` 模式的单行 NDJSON 输出。 |
| `-s`, `--signoff` | 追加 committer 身份的 `Signed-off-by` 签名 trailer（尾部已有相同行时不重复）；配合 `--continue`/`--retry` 仅一次性覆盖当前邮件。 |
| `--no-signoff` | 不追加 `Signed-off-by` trailer（覆盖更早的 `-s`/`--signoff`，或在 `--continue`/`--retry` 时仅对当前邮件禁用）。 |
| `--whitespace=<action>` | 通过共享 `apply` 管线控制新增行空白处理（`nowarn`、`warn`、`fix`、`strip`、`error` 或 `error-all`；Wave AD `SAA-01`）。 |
| `--quoted-cr=<action>` | 控制 `quoted-printable`/`base64` 传输解码后行尾 CRLF 的处理（`nowarn`、`warn` 或 `strip`；覆盖 `mailinfo.quotedCr`；Wave AD `SAA-01`）。 |
| `--empty=<stop\|drop\|keep>` | 控制空邮件或无补丁邮件的处理方式（`stop`、`drop` 或 `keep`；与 `--allow-empty` 末次生效；Wave AD `SAA-01`）。 |
| `--allow-empty` | 将空邮件或无补丁邮件记录为空提交（启动时等价于 `--empty=keep`，恢复时记录已暂停的空邮件；Wave AD `SAA-01`）。 |
| `--continue` | 提交完整 staged resolution 并继续。当前补丁仍有 unstaged 路径、无关 tracked 改动、unresolved index entry、空 resolution 或无关 staged 路径时会拒绝；pristine recovery state 会重试当前邮件。 |
| `--retry` | 在无冲突暂停且索引/工作树洁净时安全重试当前补丁（与补丁参数、`--continue`、`--skip`、`--abort` 互斥）；支持一次性 `-3`/`--3way`/`--no-3way` 覆盖而不改动已保存配置。 |
| `--skip` | reset 当前补丁并继续剩余邮件。 |
| `--abort` | 恢复原始 HEAD、index 和 tracked 工作树并清除 sequencer。 |
| `--json` / `--machine` | 在标准 envelope 中输出 action、已应用邮件的源文件/subject/commit ID，以及可选 restored HEAD（`--machine` 强制 quiet NDJSON，不被 `--no-quiet` 解除）。 |

## 示例

```bash
# 生成并重放 series
libra format-patch -o outgoing origin/main..HEAD
libra switch target
libra am outgoing/0001-*.patch outgoing/0002-*.patch

# 把整个 series 作为一个 mbox 通过标准输入管道传入
libra format-patch --stdout origin/main..HEAD | libra am

# 组合路径剥离、上下文行数、目录投影、签名与空白修复
libra am -p2 -C1 --directory=sub --signoff --whitespace=fix series.mbox

# 解决停止的补丁
$EDITOR src/lib.rs
libra add src/lib.rs
libra am --continue

# 取消整个 series
libra am --abort
```

## 当前限制

尚未达到完整 Git `am` parity。当前不公开 Git 的完整 flag 集（`--keep`、`--scissors`、`--empty` 等），`--whitespace` 当前仅支持 `fix`，`--quoted-cr` / `mailinfo.quotedCr` 当前仅支持 `strip`（未设置时原样保留解码后的 CRLF 且不告警，而非 Git 默认的 `warn`）。共享 parser 也通过独立的 [`libra mailinfo`](mailinfo.md) 命令公开。

am applies mail series to an unborn branch.


## 字符集解码与 NUL 诊断（Wave AC `SAA-02`）

- `am` 通过 `encoding_rs` 支持通用 ICONV/WHATWG 字符集解码（覆盖原始 8-bit 正文与 RFC 2047 头部，保留精确 Latin-1 `U+0000..=U+00FF` 映射并对未知字符集 fail-closed 拒绝）。
- 提交消息或头部含 NUL 字节时保留可恢复的 `am` 会话状态（`t4254#3/#4`），便于通过 `libra am --abort` 或 `libra am --skip` 干净清理或跳过。

## Wave AD 补充说明（`SAA-01`、`SAA-10`）

- 完整支持 `--whitespace={nowarn,warn,fix,strip,error,error-all}`、`--quoted-cr={nowarn,warn,strip}`（及 `mailinfo.quotedCr`）与 `--empty={stop,drop,keep}` / `--allow-empty`（`SAA-01`）。
- 支持 unborn 分支暂停后的 `--continue` 与 `--skip`，并补齐 `ORIG_HEAD` 与 GC 集成（`t4150`；`SAA-10`）。

## Wave AG 补充说明（`DFP-01`、`DFP-03`、`GAW-05`）

- **空输入与 `--empty` 校验（`DFP-01` / `#529`）**：空补丁输入退出 `128`，严格校验 `--empty=<stop|drop|keep>`。
- **`am -3` `rerere` 集成**：通过原生 `.libra/rr-cache` 自动记录/回放冲突并在 `--continue`/`--skip`/`--abort` 时清理 `.libra/MERGE_RR`。
- **Git 对齐 `--abort`/`--skip` 与 `.libra/` 原生状态清理（`DFP-01`/`03`、`GAW-05`）**：本地已有提交后的 `am --abort` 退出 `0` 并保留提交（`TC-0108`）；双向索引清理保留无关脏索引/工作树（`TC-0109`）、索引 stat info（`t4151#17/#18`）与阻塞目录校验（`t4151#19/#20`），并清理残余 `.libra/rebase-apply`（`TC-0106`）。

## Wave AH 补充说明（`CSR2-02`、`GIC-02`）

- **未出生分支 `am -3` 冲突 `--abort`（`CSR2-02` / `#671`）**：在未出生 orphan 分支上发生 `am -3` 冲突后执行 `--abort` 时，工作树、索引、HEAD 与 reflog 状态与 Git 对齐（`t4151#14..#16`）。
- **Advice 配置覆盖（`GIC-02` / `#557`）**：支持级联 `advice.amWorkDir` 与 `advice.mergeConflict` 提示开关（`TC-0118`）。
