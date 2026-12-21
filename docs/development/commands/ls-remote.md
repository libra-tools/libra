# `libra ls-remote` 开发设计

## 命令实现目标

`libra ls-remote` 的目标是列出远端引用，并支持 URL 或已配置 remote 名解析、`--heads`/`--tags`/`--refs` 过滤、ref 模式匹配、URL 解析、排序和脚本化 exit code 等能力。实现需要保证不需要完整 clone 也能诊断远端引用，同时把网络错误和认证错误区分清楚。

## 对比 Git 与兼容性

- 兼容级别：`partial`。heads/tags/refs filtering、patterns、`--get-url`、`--sort=refname` / `--sort=version:refname`、`--exit-code` 和 `--symref` 已支持。未指定 `--sort` 时，`ls_remote_filter.rs::sort_entries` 按完整 refname 做 bytewise 升序；只有显式 version key 才调用共享 `version_refname_cmp`，本 Issue 不改变其前导零语义。`--symref` 优先解析 discovery capabilities（`symref=<from>:<to>`）；v2 与本地 Git/Libra discovery 均保留匹配的 remote HEAD symref/OID。只有 capability 缺失时才复用 fetch 的默认分支解析器按 HEAD OID / branch tips 合成可见的 `HEAD` 符号行。

- P1-06 现状复核确认 `--symref` 已正确从 Git upload-pack capability 输出 `ref: refs/heads/<branch>\tHEAD`，无需重写；`compat_fetch_remote_refspec::ls_remote_symref_matches_git_advertised_head_shape` 以真实本地 Git bare remote 固定该契约。
- Issue #1264 的进程内 Git 源修复位于 `LocalClient::read_git_repo_refs`：合并 loose 与 packed refs 后，以有界、检测循环的方式解析 symbolic refs；未解析或悬空目标不广告为 OID。`HEAD` 置于普通 ref 列表首位，匹配本地 transport 的 Git protocol v0 输出；`refs/remotes/origin/HEAD` 等 loose symref 以解析后的 OID 出现，但只有 `HEAD` 由 `git_repo_head_symref` 产生 symbolic-target capability。工作树根目录、真实 `.git` 目录和 gitfile 都由既有 resolver 只读打开。回归 `issue1264_ls_remote_symref_git_directory_and_gitfile_match_git_v0` 对直接目录和绝对 gitfile 路径逐字比较 `git -c protocol.version=0 ls-remote --symref` 与 Libra stdout；没有加入 protocol v2 本地 transport 或任意目录发现。
- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- HTTP(S) discovery 在无本地仓库时仍有效；协议版本读取使用 `ConfigKv::get_best_effort`，缺仓库按既定默认 v2 协商，不经要求本地 DB 的 panic 路径。HTTP v2/legacy fallback 测试在隔离空目录与配置夹具下运行。

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/ls_remote.rs`，辅助模块包括 `ls_remote_filter.rs`（pattern/filter/sort）、`ls_remote_redaction.rs`（URL 脱敏和错误清洗）和 `ls_remote_tests.rs`（单元契约）。参数/子命令类型包括：`LsRemoteArgs`；输出、错误或状态类型包括：`LsRemoteOutput`、`LsRemoteEntry`、`LsRemoteError`；主要执行函数包括：`execute_safe`、`run_ls_remote`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；`--get-url` 只解析 remote 名/URL 并输出脱敏后的 URL，不联系远端；普通网络路径会解析 remote 配置、协商协议并处理 pack/idx 数据；数据库路径仅通过 `ConfigKv::remote_config` 做一次只读 SQLite 查询，把 remote 名解析为 URL，不写入任何元数据，也不使用 D1。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/ls_remote.rs"]
    B --> C["参数模型<br/>LsRemoteArgs"]
    C --> D["执行路径<br/>execute_safe"]
    D --> E["底层对象<br/>.libra/libra.db / ConfigKv"]
    D --> F["输出与错误<br/>CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：SSH transport（SSH remote 连接和认证）；`ConfigKv` / `.libra/libra.db`（仅只读查询 `remote.<name>.url` 配置行，解析 remote 名为 URL，不访问 refs/reflog/AI/发布等表）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-05-11 `5d36ac37`（`feat(remote): add ls-remote command (#365)`）：基础实现节点：add ls-remote command (#365)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-06 `5d0754a6`（`feat(ls-remote): add --symref/--get-url/--sort/--exit-code and offline URL resolution`）：该提交记录的 `--get-url/--sort/--exit-code` 已在当前源码 `LsRemoteArgs` 中；`--symref` 一度从源码丢失，现已在 `LsRemoteArgs.symref` + `parse_symrefs` 中重新实现（解析 discovery capabilities 的 `symref=<from>:<to>`）。文档以当前源码暴露的参数为准。
- 2026-06-07 `0bf8ca90`（`fix(ls-remote): close compatibility plan gaps`）：实现修正：close compatibility plan gaps；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/ls-remote.md`。
- 公开参数/子命令包括：`--heads`、`-t, --tags`、`--refs`、`--get-url`、`--exit-code`、`--sort <KEY>`、`--symref`、`--upload-pack <EXEC>`、`[<repository>]`、`[patterns]...`。省略仓库参数时，ls-remote without a repository uses the only remote or origin（ADR-I1044-01）：仅在省略仓库且非 `--quiet`/`--json`/`--get-url` 时，在 discovery 成功后向 stderr 输出经 `visible_remote_url` 脱敏的 `From <url>`；无可用 remote 时返回 `LBR-REPO-003` 并退出 128。与 Git 的差异：Libra 的 `-q` 是全局 quiet，同时抑制 stdout 引用列表，Git 的 `-q` 仅抑制 `From` 行。`--upload-pack=<program>`（ADR-I1044-02 / I1044-02）仅对本地路径与 `file://` 仓库生效（网络 URL 以 `LBR-CLI-002` 退出 129），直接以参数向量 `[<program>, <绝对仓库路径>]` 启动且不经 shell（与 Git 经 shell 执行 `<prog> '<path>'` 不同），先写 `0000` flush 并关闭 stdin 再读取上限 `16777216` 字节的 pkt-line 广告（与 Git 读完广告再写 flush 不同），超限或坏 pkt-line 以 `LBR-NET-002` 退出 128。`--sort` 当前支持 `refname`、`-refname`、`version:refname` / `v:refname` 和对应反向形式；未知 key 返回 `LBR-CLI-002`。未指定 key 时统一按完整 refname 做 bytewise 升序，不能依赖 local discovery 的拼接顺序。`--exit-code` 在 discovery 成功但没有匹配 ref 时静默返回 2。`--symref` 先解析 capability，仅对过滤后仍存在的 name 输出 `ref: <target>\t<name>` 并紧邻其 OID 行。v2 `LsRefsResult` 保留全部 `symref-target`；本地 Libra 用 `Head::list_all_remote_heads_result` 与 `Branch::resolve_full_ref_oid_result` 提供 stored remote HEAD；本地 Git 以有界、检测循环的 reader 解析 loose symref，并保留 loose-over-packed 优先级。普通 pattern `HEAD` 因而同时选择顶层 HEAD 与 remote HEAD，各输出 annotation + OID；真正 v0 wire 不合成非 HEAD annotation。只有 HEAD capability 缺失时才从 discovery 的 HEAD / heads 解析默认分支；无可解析符号引用时 JSON 省略 `symrefs`。

upload-pack is a program path plus the resolved repository, not a shell command

upload-pack failures exit 128 and a program path starting with a dash is rejected

`I1044-03` 失败合同与参数卫生：程序不存在与 helper 非 0 退出映射 `LBR-NET-001`（退出 128），广告超限与坏 pkt-line 映射 `LBR-NET-002`（退出 128），`-` 开头程序路径及网络 URL（含 `ssh://`、`https://`）或 bundle 文件在启动前以 `LBR-CLI-002`（退出 129）拒绝，程序路径中的 shell 元字符按字面量传递给 `Command::new`。与 Git 的有意差异：① Git `connect.c:1484-1485` 仅拒绝 `-` 开头的仓库路径，Libra 额外在启动前拒绝 `-` 开头的 `--upload-pack` 程序路径；② helper 输出完整广告后非 0 退出时，Git `transport.c:1029` 在 `disconnect_git` 丢弃 `finish_connect` 返回值并退出 0，Libra 仍以 128 失败。

`I1044-06` 子进程回收与 5 秒读空闲超时：广告超过 `16777216` 字节、增量 pkt-line 标头校验遇到非十六进制/非法长度，或关闭 stdin 后连续 5 秒没有收到广告字节时，先 `kill` 并 `wait` 回收本命令启动的 helper 再以 `LBR-NET-002`（退出 128）返回。5 秒读空闲超时是与 Git 的有意差异（Git 不设该超时）。

upload-pack kills a helper that hangs or sends a bad advertisement

`I1044-04` 缺失 `.git` 路径别名（ADR-I1044-03）：仅在 `ls_remote.rs` 内、不带 `--upload-pack` 且输入为普通本地路径（排除 `file://` URL 与 SSH 写法）时，若去掉末尾 `/` 后末级恰为 `.git`、`symlink_metadata` 以 `NotFound` 失败（真实 `.git` 与悬空符号链接均不替换）且父目录存在同级 `.libra` 仓库，则在构造客户端前改用父目录；`From <url>`、`--get-url`、`--json` 的 `url` 与错误信息保留原 URL。`fetch`、`pull`、`clone` 与 `push` 不改道，对缺失 `.git` 路径仍失败且不修改目标。

a missing .git path opens the sibling Libra repository

fetch and push still fail on a missing .git path


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 设计取舍 | `--symref` 在传输不通告 HEAD `symref=` 时仍需要确定性的默认分支推断；普通 `HEAD` pattern 会同时选择顶层 HEAD 与 slash-tail remote HEAD。 | capability 始终优先；v2 与本地 Git/Libra discovery 保留 remote HEAD capability。无 HEAD capability 时 fallback 按 HEAD OID 匹配，再按 `main`、`master`、首个分支，复用 fetch 解析器；真正 v0 wire 的非 HEAD capability suppression 保持不变；无可解析结果时 JSON 省略 `symrefs`。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

## pkt-line boundary classification

The `ls-remote` boundary maps detected pkt-line errors to `LBR-NET-002`, including
empty HTTP(S) discovery advertisements. Match `GitError::NetworkError(detail)`
using the shared `PKT_LINE_PROTOCOL_ERROR_PREFIX` on the raw detail, before
timeout or host-key heuristics. Object-transfer IO carriers, plus the
clone/ls-remote/pull discovery IO carriers, use `fetch::is_pkt_line_io_error`,
which compares a bounded Display prefix without allocating a second complete
message. Marker matching itself is O(prefix length); normal user-message
formatting still costs O(message length). Never classify using a formatted outer
error, a remote URL, case folding, trimming, or a substring search.

This classification applies to reference discovery. SSH authentication and host-trust errors are described below; local
configuration read errors keep their existing error codes.

Marker discovery/transfer-setup errors use the exact `check that the remote serves Git data and that a proxy has not altered the response`
hint. Non-marker network failures retain `LBR-NET-001`; clone discovery's ordinary
IO errors retain `LBR-IO-001`. Authentication, local metadata errors and existing
non-marker host-key handling follows the SSH section below. Other untyped discovery parsing
errors retain existing classification (DEFER-04). Shared strict ASCII-hex
validation and Git/SSH reader propagation are described below.

The default tests exercise all command conversions with raw carriers and parser
errors, preserve the fetch PacketRead no-hint contract, and prove empty
advertisements reach all four actual command handlers. The clone transfer case
checks both discovery requests and a POST containing the advertised wanted OID.
Its local HTTP fixture runs the production HttpsClient path; it does not exercise
TLS negotiation or certificate validation.

The prefix sink avoids allocating a full Display output itself; the Display
implementation (including OS-error formatting) or earlier diagnostic redaction
may still allocate. The two HTTP fixtures use a two-worker Tokio runtime so
synchronous configuration lookup does not stop the cached pool and server.

## SSH advertisement error handling

SSH advertisement lengths `0001` through `0003`, incomplete headers (including
zero-byte EOF), and truncated payloads return `LBR-NET-002`. The fixed protocol
reason and marker are retained without captured SSH stdout/stderr.

An incomplete required discovery header has two prioritized exceptions. A recognized host-key
diagnostic with local SSH exit status 255 returns fixed verification guidance and
`LBR-NET-001`; this does not verify the remote fingerprint. A complete
`Permission denied (<method-list>)` diagnostic containing the exact `publickey`
method, direct exit status 255 and no stdout bytes returns the fixed public-key
message with `LBR-AUTH-002`. Because stderr can be forged, this code does not prove
why access was denied. All other missing advertisements remain `LBR-NET-002`, and
original SSH diagnostic text is hidden.

After an incomplete required header, Libra allows up to 100 milliseconds to
observe the SSH exit status, then requests termination if needed. Other read
errors request termination immediately. The status window, direct-child reap and
output collection share a two-second cleanup deadline. Protocol, typed host-trust,
and public-key authentication errors take precedence over secondary cleanup warnings. Ordinary IO
and timeout errors keep their transport classification and may include a fixed
local cleanup warning. Termination can change the observed exit status. This
does not promise cleanup of arbitrary descendant processes.

Clone places targeted host-verification guidance in its structured hints. The
other command boundaries retain fixed host guidance in the message and their
existing `LBR-NET-001` network hint. Human, JSON and machine diagnostics omit raw
captured remote stderr in either case.

The `git://` discovery and object-fetch paths preserve the listed frame errors as
`LBR-NET-002`. All asynchronous readers reject non-ASCII/non-hexadecimal headers
with fixed protocol reasons. HTTP(S) discovery/advertisement framing is unchanged.

## SSH authentication and captured diagnostics

Libra **always** invokes SSH transport with `BatchMode=yes`. Interactive
host-key confirmation is a separate Libra prompt enabled **only** in human
output mode (never `--json` or `--machine`) when `stdin`, `stdout`, and
`stderr` are all real TTYs (no environment override), when both Libra's policy
and OpenSSH's effective `ssh -G` policy for the same transport options resolve
to `ask`, when `UserKnownHostsFile` is not disabled (`none` or `/dev/null`),
and when neither `ProxyCommand` nor `ProxyJump` is active. On a first
connection to an unknown host, Libra runs bounded (`64 KiB` per stream)
`ssh -G` and `ssh-keyscan`, wire-validates each scanned key (`ssh-ed25519`,
`ssh-rsa`, `ecdsa-sha2-nistp256/384/521`), and binds each displayed algorithm
and SHA-256 fingerprint to its validated record: entering `yes` appends all
displayed validated keys, entering a single SHA-256 fingerprint (optional
case-insensitive `SHA256:` prefix, **case-sensitive** Base64 body, unique match
only) appends only that matching key, existing `known_hosts` bytes are
preserved, and rejecting, EOF, ambiguous/unmatched input, or a changed host key
fails closed (write I/O errors warn about possible partial writes and never
retry).
Libra never prompts for a private-key passphrase - load or unlock an encrypted
key in `ssh-agent` before retrying. For host trust, verify the fingerprint
through a trusted provider console or another trusted channel before accepting
or manually updating `~/.ssh/known_hosts`, or make a separate interactive SSH
connection and compare the displayed fingerprint. For example,
`ssh -T git@github.com` uses GitHub; use the actual repository SSH user, host
and port. Do not accept a fingerprint that has not been verified.

`ssh.strictHostKeyChecking` retains its existing `ask`, `yes`, `accept-new` and
`no` values. `ask` leaves that SSH option to the user's SSH configuration (OpenSSH's
effective `ssh -G` policy still governs whether Libra's prompt is eligible);
`BatchMode=yes` still prevents OpenSSH interactive decisions. Explicit values
are forwarded to SSH. Unreadable or corrupt config stores and invalid
`ssh.strictHostKeyChecking` values in any scope fail closed before spawning SSH
or `ssh-keyscan`, preserving config-error classification (`LBR-IO-001` for read
failures, `LBR-CLI-002` for invalid values) with the key name, scope, and
repair hint. Choose a host-trust policy appropriate to your repository.

SSH stderr is always captured, including in terminal sessions. It is drained
from process startup, retaining at most 64 KiB while counting and hashing the
remaining bytes. User-facing errors contain fixed text and a local exit status
when available. Raw remote stderr is neither printed nor logged. Debug diagnostics
contain only the status, total and retained byte counts, and a SHA-256 digest of
the collected stream. Failed or cancelled collection may prevent these metadata
from being reported; no completed digest is claimed in that case. Hashing work
is proportional to the number of bytes drained.

SSH reference advertisements and receive-pack responses each have a 16 MiB
aggregate limit. An oversized advertisement fails with `LBR-NET-001` and guidance
to use the repository’s HTTPS URL if available, or ask its maintainer to reduce refs. An oversized push response fails with `LBR-NET-001`
and guidance to push fewer refs; it is not accepted as a truncated success.
These limits can affect repositories with very large ref sets or updates. The
streamed fetch pack is not subject to this cap. A failed push response does not
prove that the server rolled back its refs: inspect the remote state before
retrying. Existing IO timeouts still apply.

After a complete discovery advertisement, Libra allows up to 100 milliseconds
for SSH to exit before requesting termination, within a two-second total
cleanup deadline. Captured-output tasks are cancelled when their owner exits or
their deadline expires, including when a descendant keeps a pipe open.

## SSH capture validation scope

The twelve named PKT-11 library gates retain the original plan names. They cover
fixed diagnostics and metadata-only tracing, both service argument lists, three
non-zero-exit paths, malformed-advertisement cleanup and all six capture paths
under stderr floods. The flood gate also covers retained-prefix/full-stream
digest accounting, collector cancellation, and oversized advertisement and push
response rejection. The host-trust gate covers native exit 255, typed primary
error preservation through a secondary cleanup warning, the internal discovery
carrier and an actual local fake-SSH clone command. Existing fetch/push CLI cases
retain their names and test human, JSON and machine output plus remote-ref safety.
The terminal gate uses a real local PTY. The passphrase gate creates an encrypted
local key without an agent and exercises a simulated SSH failure; it does not
claim live OpenSSH network authentication. Actual run IDs and results belong in
plan-20260901.md after execution; the existence of these tests is not acceptance.

### SSH host identity and diagnostic collection

SSH host identity changes retain a distinct fixed warning: the change may
indicate interception or legitimate key rotation. Verify the new fingerprint
through a trusted channel before replacing an existing known_hosts entry; do not
bypass host-key checking. Unknown and changed host keys both use LBR-NET-001,
but their fixed messages and guidance differ.

A stderr collection timeout does not by itself discard complete protocol output
and an observed local exit status. Non-zero exit status and primary read errors
still fail the operation. Unavailable diagnostics produce only a fixed debug
notice, without fabricated empty-stream counts or digests. Stdout collection or
process-wait failures retain their normal error handling.

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.

## Strict pkt-line headers

A pkt-line header must contain exactly four ASCII hexadecimal digits (`0`–`9`,
`a`–`f` or `A`–`F`). Fetch streaming, `git://` advertisements and SSH advertisements
reject leading signs such as `+004`, whitespace, non-hexadecimal text and invalid
UTF-8. These failures return `LBR-NET-002` (exit 128), with fixed reasons that do
not echo the header or payload. A peer that previously sent a signed or otherwise
nonconforming header must send four hexadecimal digits before retrying.

Git discovery also preserves protocol classification for lengths `0001`–`0003`,
missing or partial required headers and truncated payloads. The same discovery
classification reaches clone, fetch, pull, ls-remote and push. Check the remote
Git service or proxy response. Their existing structured error fields remain;
push retains its own protocol hint and the other commands retain theirs.

Flush `0000`, empty-data `0004` and maximum-length `ffff` frames keep their existing
meaning. Ordinary network errors and timeouts retain their existing categories.
An empty fetch data stream before any complete pack remains a network failure;
EOF after a completed pack keeps the existing success behavior. The SSH host-trust
exception, captured-diagnostic limits and cleanup deadlines described above remain.

## Header validation scope

The ten named PKT-13 gates retain the plan's original names. The shared header
decoder is used by the synchronous parser and all three asynchronous readers;
the bounded IO marker classifier has one implementation in `git_protocol`, with
a crate-visible fetch re-export for existing callers. Synchronous failure still
leaves the input untouched. Four-byte validation does constant work without
allocating or rendering peer bytes. Existing allocation and buffering behavior
is unchanged: SSH advertisements retain their 16 MiB cap; Git TCP advertisements
have no total-size cap.

Direct reader fixtures cover strict UTF-8/ASCII-hex errors, valid case variants,
flush/empty/maximum frames and typed CLI conversion. The Git discovery gate uses
14 malformed byte sequences across five real `execute_safe` command paths (70
cases), checking the service request, protocol reason, exact command hint, all
three renderings and tracking-ref safety. The server tasks and listeners are
bounded and cancelled on drop. Another gate exercises a real idle TCP peer to
preserve the ordinary network wrapper. Fetch no-echo and empty-stream cases use
`read_fetch_stream`; they are not fabricated marker-only errors. No new Cargo
target or shared test helper is introduced. These are local fixtures, not live
OpenSSH authentication;
actual execution and release acceptance are recorded in plan-20260901.md.

## Empty-repository discovery framing

An HTTP(S) advertisement that declares an empty repository still has all remaining
pkt-line frames checked. A malformed header, an unsupported length 1..3, or a truncated
payload after the zero object ID returns `LBR-NET-002` (exit 128), with a fixed
reason that does not echo the remote bytes. It is no longer reported as a
successful empty response. Check the remote Git service or proxy response before
retrying. Valid empty repositories, supported SHA-1/SHA-256 advertisements,
existing command hints and structured error fields retain their behavior.

This check reuses the shared pkt-line reader only before the zero-object-ID
early return. It preserves capability validation and earlier error precedence.
Each successful iteration consumes at least four bytes of the already buffered
response; work is linear in the remaining frames, using byte slices without
copying their payloads. Existing HTTP body buffering and transport limits are
unchanged. This is framing validation, not a new advertisement content grammar:
a missing final flush at a frame boundary and well-framed semantically unused
tail data retain their existing treatment. Git/SSH readers already validate the
framing of the advertisement buffer before calling the shared parser.

## Issue #577 SSH 公钥拒绝诊断

`ls-remote` 在 URL 脱敏前保留共享 SSH discovery 的带类型公钥拒绝，因为其
消息固定且不含远端数据；其它错误仍经原脱敏路径。首标头零字节 EOF、直接退出
码255、无 stdout 与精确 `publickey` 方法同时成立时映射 `LBR-AUTH-002`，
host-key 优先，坏帧保留 `LBR-NET-002`。固定 hint 指向 SSH 设置指南，不输出
原 stderr；该可伪造启发式不证明拒绝访问的具体原因。
迁移窗口从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚）；窗口内
自动化应同时接受该失败的 `LBR-AUTH-002` 与旧 `LBR-NET-002`。

## Issue #1048 `ext::` 传输拒绝合同（I1048-02 / I1048-04）

ext:: transport follows the configured policy

ext:: denial does not spawn a child

ext:: transports pass GIT_NAMESPACE and the working directory to the spawned command

ext:: runs the command as an argument vector and does not use a shell

ls-remote lists namespace refs with their full refs/namespaces prefix

ext:: with --namespace pushes and lists refs inside that namespace

`RemoteClient::from_spec_with_remote_and_confirmation` 在 `is_ssh_spec` 之前拦截 `ext::` 并调用 `allow_policy::evaluate_ext_policy`；缺省拒绝返回 `transport 'ext' not allowed`，在 `ls-remote` 经 `LsRemoteError::InvalidRemote` 映射为 `LBR-CLI-003` 与退出码 `129`（Git 为 `fatal` / `128`），且不创建任何子进程。策略允许时，`ext::` 子进程接收 `GIT_EXT_SERVICE`、`GIT_EXT_SERVICE_NOPREFIX`、`GIT_NAMESPACE` 以及当前工作目录。`I1048-14`/`I1048-11` 新增 `src/internal/protocol/namespace.rs` 统一实现 `--namespace` / `GIT_NAMESPACE` 规范化（`a//b` -> `a/b` -> `refs/namespaces/a/refs/namespaces/b/`，拒绝 `///`/`.`/`foo.lock`/`a/../b`）与 `namespace_reference` 枚举及单引用原子 CAS；`LocalClient::discovery_reference` 在 SQLite Libra 仓库上按完整 `refs/namespaces/...` 前缀列出命名空间引用并保持默认分支无前缀，同时纳入 `maintenance` GC 根、`fsck` 缺失目标检查与 `cloud` metadata 投影/恢复。随着 `receive-pack`（`I1048-06`）、`upload-pack`（`I1048-08`）与 `I1048-07` 端到端链路落地，`ext::` + `--namespace` 已可完成命名空间内推送、列表与 TC-2198 往返。
