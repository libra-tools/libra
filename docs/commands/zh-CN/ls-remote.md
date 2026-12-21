# `libra ls-remote`

列出远程仓库通告的引用，不下载对象，也不更新本地引用。

```bash
libra ls-remote [OPTIONS] [<repository> [patterns...]]
```

在 Libra 仓库内运行时，`<repository>` 可以是已配置的远程名称，也可以是 URL，或本地 Git/Libra 仓库路径。本地 Git 源可以是工作树根目录、其 `.git` 目录，或 separate-gitdir 工作树的 `.git` gitfile；相对 `gitdir:` 目标相对于该文件解析。发现过程只读源 refs、HEAD 与对象元数据，不转换源仓库，也不修改其 index 或工作树。省略仓库参数时，ls-remote without a repository uses the only remote or origin：仅在省略仓库且非 `--quiet`/`--json`/`--get-url` 时，发现引用成功后向 stderr 打印脱敏后的 `From <url>`；如果没有可用远程（无配置远程，或多个远程中不存在 `origin`），命令以退出码 `128`（`LBR-REPO-003`）失败。与 Git 的差异：Libra 的 `-q`/`--quiet` 是全局静默，会同时抑制 `From` 行与 stdout 的引用列表，而 Git 的 `-q` 只抑制 `From` 行。

## 选项

| 标志 | 说明 | 示例 |
|------|-------------|---------|
| `--heads` | 只显示 `refs/heads/*` 分支引用 | `libra ls-remote --heads origin` |
| `-t`, `--tags` | 只显示 `refs/tags/*` 标签引用 | `libra ls-remote --tags origin` |
| `--refs` | 省略 `HEAD` 和以 `^{}` 结尾的 peeled 标签引用 | `libra ls-remote --refs origin` |
| `--sort <KEY>` | 按 `refname`、`-refname`、`version:refname` / `v:refname` 及对应反向形式排序；未指定时按完整 refname 的字节升序排列 | `libra ls-remote --sort=version:refname --tags origin` |
| `--symref` | 在对应 OID 行之前打印 symbolic-ref 目标（如 `ref: refs/heads/main\tHEAD`）。远端通告的 `symref=` capability 优先；本地 Git/Libra 源也保留 remote HEAD symref，缺失 HEAD capability 时才使用与 fetch 相同的 HEAD OID / 分支 tip 解析器合成 `HEAD`。进程内本地 Git transport 将 `HEAD` 排在首位，普通 ref 列表中的 loose symbolic refs 解析为对象 ID，不广告 protocol v2。 | `libra ls-remote --symref origin` |
| `--upload-pack <EXEC>` | 仅对本地路径或 `file://` 仓库用给定可执行程序代替内置 upload-pack（网络 URL 以退出码 129 拒绝） | `libra ls-remote --upload-pack=./helper /path/to/repo.git` |
| `patterns...` | 匹配完整引用名或尾部路径组件；`*` 和 `?` 遵循 Git 风格 glob 行为，并且可以匹配 `/` | `libra ls-remote origin main 'refs/heads/*'` |

## 人类可读输出

每个匹配引用按如下格式打印：

```text
<object-id>	<refname>
```

示例：

```text
4f3c2d1a...	HEAD
4f3c2d1a...	refs/heads/main
```

## JSON 输出

使用 `--json` 时，输出使用标准命令信封：

```json
{
  "ok": true,
  "command": "ls-remote",
  "data": {
    "remote": "origin",
    "url": "https://example.com/repo.git",
    "heads_only": false,
    "tags_only": false,
    "refs_only": false,
    "patterns": [],
    "entries": [
      {
        "hash": "4f3c2d1a...",
        "refname": "refs/heads/main"
      }
    ]
  }
}
```

## 示例

```bash
# 列出具名远程的所有引用
libra ls-remote origin

# 直接列出 URL 的所有引用（不需要注册远程）
libra ls-remote https://example.com/repo.git

# 限制为匹配模式的分支
libra ls-remote --heads origin main

# 面向代理的结构化 JSON 信封，仅标签
libra --json ls-remote --tags origin
```

`libra ls-remote --help` 会渲染同一横幅，因此文档和 CLI 表面保持同步（跨命令 `--help` EXAMPLES 推出，见 `docs/development/commands/_general.md` 条目 B）。

## 错误处理

HTTP(S) 发现也可在本地 Libra 仓库外执行：没有仓库配置时使用默认协议 v2 协商，并可回退接受旧版协议广告。

| 场景 | 错误码 | 退出 | 提示 |
|------|--------|------|------|
| 仓库/配置读取失败 | `LBR-IO-001` | 128 | -- |
| 找不到具名远程、URL 无效或不受支持，或 ref pattern 无效 | `LBR-CLI-003` | 129 | 使用 `libra remote -v` 检查已配置的远程 |
| 不支持的排序键 | `LBR-CLI-002` | 129 | 使用 `--sort=refname` 或 `--sort=version:refname` |
| 网络 URL、bundle 文件、空路径或以 `-` 开头的 `--upload-pack` 程序路径 | `LBR-CLI-002` | 129 | `--upload-pack` 仅支持本地路径或 `file://` 仓库，且启动前拒绝 `-` 开头程序路径 |
| `--upload-pack` 程序缺失或 helper 非 0 退出 | `LBR-NET-001` | 128 | 检查可执行程序路径与退出状态 |
| 其它远端认证或授权拒绝 | `LBR-AUTH-002` | 128 | 检查 SSH key / HTTP 凭据与仓库权限 |
| discovery 期间 SSH 公钥拒绝 | `LBR-AUTH-002` | 128 | 检查实际选择的密钥、SSH agent 与仓库权限；参阅 [SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh) |
| 网络或传输失败 | `LBR-NET-001` | 128 | 检查远程 URL 与网络连接 |
| pkt-line discovery 帧或协议失败 | `LBR-NET-002` | 128 | 检查远程是否提供 Git 数据及代理是否改写响应 |
| 其它 discovery 失败 | `LBR-NET-002` | 128 | -- |
| human 输出写入失败，包括 broken pipe | `LBR-IO-001` | 128 | -- |
| JSON/machine 输出写入失败（broken pipe 除外） | `LBR-IO-002` | 128 | -- |
| JSON/machine 输出写入遇到 broken pipe | 无错误 envelope | 0 | 下游消费者已停止读取 |
| `--exit-code` 且无匹配引用 | 无错误 envelope | 2 | 把状态2作为文档规定的无匹配信号 |

## 说明

- `ls-remote` 只执行协议发现（对本地 Git 仓库等价于 `git-upload-pack --advertise-refs`）。
- 它不会写入对象、远程跟踪引用、配置或工作树文件。
- `--heads` 和 `--tags` 可以组合使用，以同时显示分支和标签引用，同时排除 `HEAD`。
- `--upload-pack=<program>` 仅对本地路径或 `file://` 仓库生效（网络 URL 如 `https://`、`ssh://` 与 bundle 文件以 `LBR-CLI-002` 退出 `129`）。Libra 直接以参数向量 `[<program>, <绝对仓库路径>]` 启动程序，不经 shell（shell 元字符按字面量对待；与 Git 经 shell 执行 `<prog> '<path>'` 不同），并先向子进程 stdin 写入 `0000` flush 且关闭 stdin 再读取广告（与 Git 读完广告再写 flush 的顺序不同）；广告上限 16 MiB（`16777216` 字节），超限或坏 pkt-line 以 `LBR-NET-002` 退出 `128`，程序不存在或 helper 非 0 退出以 `LBR-NET-001` 退出 `128`，以 `-` 开头的程序路径在启动前以 `LBR-CLI-002` 退出 `129`。与 Git 的有意差异：Git 的 `connect.c` 仅拒绝 `-` 开头的仓库路径而不检查 `--upload-pack` 程序路径；当 helper 输出完整广告后非 0 退出时，Git 在 `disconnect_git` 中丢弃返回值并退出 `0`，而 Libra 退出 `128`；当广告超限、出现非十六进制坏 pkt-line 标头，或关闭 stdin 后连续 5 秒没有收到广告字节时，Libra 会先 `kill` 并 `wait` 回收 helper 子进程再以 `128`（`LBR-NET-002`）返回（Git 不设该 5 秒读空闲超时）。

upload-pack is a program path plus the resolved repository, not a shell command

upload-pack failures exit 128 and a program path starting with a dash is rejected

upload-pack kills a helper that hangs or sends a bad advertisement

- 仅对 `ls-remote` 且不带 `--upload-pack` 的普通本地路径（不含 `file://` URL 与 SSH 写法），当 `<dir>/.git` 不存在（`symlink_metadata` 返回 `NotFound`）且父目录存在同级 `.libra` 仓库时，打开 `<dir>`；真实 `.git` 目录或符号链接（含悬空符号链接）不会被替换，`From <url>`、`--get-url`、`--json` 的 `url` 与诊断仍保留原路径。`fetch`、`pull`、`clone` 与 `push` 对缺失的 `.git` 路径不改道，仍报错且不改动同级 `.libra` 仓库。

a missing .git path opens the sibling Libra repository

fetch and push still fail on a missing .git path

- 未指定 `--sort` 时按完整 refname 的字节升序输出。以 `mark`、`mark1.1`、`mark1.2`、`mark1.10` 的创建顺序为例，默认顺序是 `mark`、`mark1.1`、`mark1.10`、`mark1.2`；只有显式指定 `--sort=version:refname`（或 `v:refname`）才使用版本序。
- `--symref` 只在 symbolic ref 自身通过过滤时，把 `ref: <target>\t<name>` 紧跟在其 OID 行之前。普通 pattern `HEAD` 同时匹配完整 `HEAD` 和 `refs/remotes/origin/HEAD` 这类斜杠尾部；两者都存在时输出两组 annotation + OID 四行，不输出未匹配的 branch/tag 行。真正的协议 v0 远端广告不会被补出其中不存在的非 HEAD annotation；本地进程内 discovery 不因内部使用 v0 表示而抑制 remote HEAD。JSON 的 `symrefs[]` 使用同一组过滤结果。

## 畸形 HTTP(S) discovery 响应

在 HTTP(S) 引用发现（discovery）期间，Libra 会拒绝零字节广告和畸形
pkt-line 帧，包括不完整或非十六进制标头、小于四的帧长度以及截断的 payload。
合法的 `0000` flush 与未收到响应有明确区别；合法的空仓库广告仍受支持。
不支持的 object-format capability 使用固定错误消息
`Unsupported object format capability`，不回显远端提供的值。
请确认 URL 指向 Git smart HTTP 服务，并检查代理是否截断或替换了响应，然后重试。

## pkt-line 错误归类

检测到的 pkt-line 帧格式错误返回 `LBR-NET-002`（退出码128），包括空的 HTTP(S)
discovery 广告。普通连接失败、连接重置和超时返回 `LBR-NET-001`（退出码128）。
协议错误发生时请核对 Git 服务及代理响应。discovery 帧错误的提示为
`check that the remote serves Git data and that a proxy has not altered the response`。

此归类用于引用 discovery；SSH 认证及主机信任错误见下节，本地配置读取错误保持原有码。

## SSH 广告错误处理

SSH advertisement 长度 `0001` 至 `0003`、不完整标头（包括零字节 EOF）及截断
payload 返回 `LBR-NET-002`。固定协议原因与 marker 保留，不插入捕获的 SSH
stdout/stderr。

discovery 的必需标头不完整时有两项按优先级处理的例外。受识别的 host-key 诊断与本地 SSH
退出码255会返回固定主机核验指引及 `LBR-NET-001`，但不会验证远端指纹。完整的
`Permission denied (<method-list>)` 若含精确的 `publickey` 方法、直接退出码255且
stdout 为零字节，则返回固定公钥认证消息及 `LBR-AUTH-002`。stderr 可被伪造，
所以该错误码不证明拒绝访问的具体原因。其它缺失广告仍用 `LBR-NET-002`，且不
显示原始 SSH 诊断。

必需标头不完整时最多用100毫秒观察 SSH 退出状态，再按需请求终止；其它读取
错误立即请求终止。状态观察、直接子程序回收及输出收集共用两秒清理截止时间。
协议错误、带类型的主机信任错误和公钥认证错误优先于次要清理警告。普通 IO/超时保留传输错误
分类，可追加固定本地清理警告。终止程序可能改变观察到的退出状态；这不承诺
回收任意后代程序。

Clone 将主机核验指引放在结构化 hints 中；其它命令边界在 message 中保留固定
主机指引，并沿用 `LBR-NET-001` 的网络 hint。human、JSON 与 machine 诊断均
不包含捕获的远端 stderr 原文。

`git://` discovery 与取对象阶段均将上述帧错误归为 `LBR-NET-002`；所有异步
读取点拒绝非 ASCII/非十六进制标头并给出固定协议原因，HTTP(S) discovery 广告帧校验不变。

## SSH 认证与捕获诊断

Libra 在所有场景下**始终**以 `BatchMode=yes` 启动 SSH 传输。未知主机密钥确认是
独立的 Libra 提示，仅在同时满足以下条件时启用：human 输出模式（排除 `--json` 与
`--machine`）、`stdin`/`stdout`/`stderr` 全部为真实 TTY（无环境变量绕过）、Libra
策略与同一 transport 选项下的 OpenSSH `ssh -G` 有效策略均为 `ask`、
`UserKnownHostsFile` 未被禁用（非 `none` 或 `/dev/null`），且无有效
`ProxyCommand`/`ProxyJump`。首次连接未知主机时，Libra 以单流 `64 KiB` 有界读取
运行 `ssh -G` 与 `ssh-keyscan`，完整校验扫描公钥 wire 格式（仅允许 `ssh-ed25519`、
`ssh-rsa`、`ecdsa-sha2-nistp256/384/521`）并将展示的算法与 SHA-256 指纹同源绑定：
输入 `yes` 会追加全部已展示的有效密钥，输入单个 SHA-256 指纹（可选忽略大小写的
`SHA256:` 前缀，Base64 主体**区分大小写**，仅唯一匹配）则只追加该对应密钥，既有
`known_hosts` 字节保持完整；拒绝、EOF、歧义/未匹配输入或主机密钥变更均
fail-closed（写入 I/O 失败会提示手动检查可能的部分写入且绝不重试）。Libra 不询问
私钥口令——重试前请先在 `ssh-agent` 中加载或解锁加密私钥。主机信任应先通过可信服
务商控制台或其它可信渠道核对指纹，再接受或手动更新 `~/.ssh/known_hosts`；也可以
单独建立交互 SSH 连接，核对显示的指纹后才接受。`ssh -T git@github.com` 是 GitHub
示例，请使用实际仓库 SSH 用户、主机和端口，不要接受未经核验的指纹。

上述严格的 discovery 公钥拒绝使用固定 hint：检查
`libra config list --ssh-keys`、SSH agent 与仓库权限，并链接
[SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh)。
该 config 命令要求已有 Libra 仓库；在仓库外直接传 URL 时，请直接检查 SSH
配置与 agent。

从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚），自动化应同时
接受该 SSH discovery 失败的 `LBR-AUTH-002` 与旧 `LBR-NET-002`。

`ssh.strictHostKeyChecking` 保留既有 `ask`、`yes`、`accept-new`、`no` 设置。
`ask` 不向 SSH 传递该选项，由用户 SSH 配置决定（OpenSSH `ssh -G` 有效策略仍决
定 Libra 提示是否具备资格）；`BatchMode=yes` 仍禁止 OpenSSH 交互决定。显式设置会
转交 SSH。任意作用域（环境变量、`-c`、local、global、system）的
`ssh.strictHostKeyChecking` 配置读取失败或非法值均会在启动 SSH / `ssh-keyscan`
之前 fail-closed，保留配置错误分类（读取失败 `LBR-IO-001`、非法值 `LBR-CLI-002`）
并给出键名、作用域与修复提示。请按仓库需求选择主机信任策略。

SSH stderr 在终端会话中也始终捕获，从子程序启动时便持续读取，最多保留64 KiB，
其余字节继续计数并计算摘要。用户错误只含固定文字与可用的本地退出状态，不
打印或记录远端 stderr 原文。debug 诊断只含退出状态、总字节数、保留字节数及
已收集字节流的 SHA-256；收集失败或取消时可能没有这些元数据，不声称已有完整
摘要。摘要计算的工作量与实际读取字节数成正比。

SSH 引用广告与 receive-pack 响应各有16 MiB累计上限。广告超限以 `LBR-NET-001`
失败并提示在服务可用时使用仓库的 HTTPS URL，否则请维护者减少引用；push 响应超限以 `LBR-NET-001` 失败并提示减少推送
引用，绝不把截断响应视为成功。极大的引用集或更新可能受到影响；流式 fetch
pack 不受该上限约束。push 响应失败不代表服务端回滚了引用，重试前应检查远端
实际状态。既有 IO 超时仍然生效。

完整 discovery 广告之后，Libra 最多给 SSH 100毫秒退出，再请求终止；共用两秒
清理截止时间。捕获任务在所属操作退出或截止时间到期时取消，也覆盖后代程序
继续持有管道的情况。

### SSH 主机身份变更与诊断收集

SSH 报告主机身份已经变更时，Libra 保留独立的固定警告：可能发生拦截，也可能是合法密钥轮换。必须先通过可信渠道核对新指纹，才可替换 `~/.ssh/known_hosts` 中的旧条目；不要绕过主机密钥检查。此情况与首次未信任主机均使用 `LBR-NET-001`，但消息与操作提示不同。

如果 stderr 管道在有界收集期限后仍未关闭，已取得的完整协议输出及本地退出状态仍可使用；不会仅因诊断收集失败而拒绝完整传输。已观察到的非零退出状态及主要读取错误仍会导致失败。缺失的诊断仅记录固定的 debug 提示，不伪造空流字节数或摘要；stdout 收集或进程等待失败仍按原错误处理。

### SSH 上限与主机分类边界

上述16 MiB广告与receive-pack响应累计上限仅适用于Libra的SSH传输。
HTTPS和Git传输没有这一特定上限。若服务器提供HTTPS端点，SSH广告超限时可改用
该仓库的HTTPS远端URL；只读用户无需修改服务器引用。否则请仓库维护者减少广告中的
引用集合。流式fetch pack仍不受此累计上限约束。

主机信任分类必须同时满足：首个必需标头未完成、未观察到任何stdout字节、本地退出码255，
以及保留stderr前缀中的已知模式。一旦读到任何stdout字节（包括部分标头），
类似主机密钥错误的stderr不能触发特定信任指引；完整广告之后的失败保留固定通用诊断。
广告之前的模式仍只是诊断启发式，不等于指纹核验。

成功discovery的子程序若等待请求，通常会耗尽100 ms原生退出观察窗口，每次discovery
分别承担该成本。这与两秒直接子程序清理预算分开，不构成性能基准或任意后代清理保证。

## 严格 pkt-line 标头

pkt-line 标头必须恰好包含四位 ASCII 十六进制数字（`0`–`9`、`a`–`f` 或 `A`–`F`）。
fetch 流、`git://` 广告与 SSH 广告均拒绝 `+004` 等带符号标头、空白、非十六进制文字
及无效 UTF-8，并返回 `LBR-NET-002`（退出128）。原因固定，不回显标头或 payload。
此前发送带符号或其它不合规标头的对端，需要改为四位十六进制数字后重试。

Git discovery 对长度 `0001`–`0003`、缺失/不完整的必需标头及截断 payload 也保留
协议分类，并传递至 clone、fetch、pull、ls-remote 与 push。请检查远端 Git 服务或
代理响应。结构化错误字段保持原有格式；push 保留自己的协议 hint，其它命令亦然。

flush `0000`、空数据 `0004` 与最大长度 `ffff` 的语义不变；普通网络错误及超时保留
原有分类。尚无完整 pack 时的空 fetch 数据流仍属于网络失败，完整 pack 之后的 EOF
保留成功语义。上文 SSH 主机信任例外、捕获上限及清理截止时间保持不变。

## 空仓库 discovery 的帧校验

HTTP(S) 广告声明仓库为空后，仍会校验剩余的全部 pkt-line 帧。零 object ID 之后
出现畸形标头、小于四的帧长度或截断 payload 时，返回 `LBR-NET-002`（退出128），
原因固定且不回显远端字节，不再误报为空仓库成功。重试前请核对远端 Git 服务或代理
响应。合法空仓库、支持的 SHA-1/SHA-256 广告、既有命令 hint 和结构化错误字段保持
原有行为。

## `ext::` 传输策略

ext:: transport follows the configured policy

ext:: denial does not spawn a child

ext:: transports pass GIT_NAMESPACE and the working directory to the spawned command

ext:: runs the command as an argument vector and does not use a shell

ls-remote lists namespace refs with their full refs/namespaces prefix

ext:: with --namespace pushes and lists refs inside that namespace

默认情况下，`ext::` 远程 spec 会在 SSH spec 解析之前且不启动任何子进程时被拒绝。`ls-remote` 对被拒绝的 `ext::` 远程返回 `LBR-CLI-003` 与退出码 `129`（消息含 `transport 'ext' not allowed`），这是相对 Git `fatal` 退出码 `128` 的显式兼容差异。策略允许时，Libra 按 `git-remote-ext` 规则展开命令模板（无 shell），设置 `GIT_EXT_SERVICE`/`GIT_EXT_SERVICE_NOPREFIX` 并向子进程传递 `GIT_NAMESPACE` 与当前工作目录；配合隐藏 stdio 服务端 `receive-pack`（`I1048-06`）与 `upload-pack`（`I1048-08`），`ext::` 与 `--namespace` 可在命名空间内完成端到端推送与引用列表（`I1048-07`）。对包含 Repository-only `namespace_reference` 行的本地 Libra 仓库，普通 `ls-remote` 会按完整 `refs/namespaces/<ns>/...` 前缀列出命名空间引用，默认分支与标签保持无前缀。
