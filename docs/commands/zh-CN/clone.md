# `libra clone`

将仓库克隆到新目录。

Mega2 代码地址（`https`、`http` 或 `ssh`，路径在 `/project/` 下且带 `.git`）是代码视图。`libra clone` 以及 `--bare`、`--mirror` 不获取 `refs/libra/traces`。Mega2 镜像记下的 fetch refspec 是 `+refs/heads/*:refs/heads/*`。其它镜像，包括普通 Git，仍是 `+refs/*:refs/*`。`/.traces/` 定位符会在发现远程之前被拒绝；该流要用 `libra mega2 traces fetch`。

## 概要

```
libra clone [OPTIONS] <REMOTE_REPO> [LOCAL_PATH]
```

## 说明

`libra clone` 通过获取对象、配置 `origin` 并检出工作树，创建远程仓库的本地副本。它会初始化一个由 vault 支撑的仓库，并透明复用 `run_init()` 完成本地元数据设置。

克隆会从远程获取所有对象和 refs，创建带 SQLite 元数据存储的 `.libra` 目录，设置 `origin` 远程，并检出默认分支（或用 `-b` 指定的分支）。克隆期间始终会引导 vault 签名，与 `libra init` 的默认值一致。对于非裸克隆，检出的 `.gitignore` 文件会复制为对应的 `.libraignore` 文件，使 Libra 忽略规则立即生效。检出工作树时，只有物化路径仍与源 blob 哈希一致且哈希前后的元数据稳定，index 才会记录其 stat；已变化或存在竞态的文件留给 `libra status` 做内容校验。普通文件在原子发布后重新计算 hash，再验证 stat 是否可信。非 Unix 平台的创建时间无法证明内容未被修改，因此保留实际工作树 size，但将可变 stat 字段清零，由 status 校验内容。

对于裸克隆，不会执行工作树检出，仓库目录本身会直接成为对象存储。裸克隆不会创建 `.libraignore`。

本地 Git 源可以是工作树根目录、其 `.git` 目录，或 separate-gitdir 工作树的 `.git` gitfile。这些形式指向同一个源仓库，并以只读方式打开；路径本身就是 Git 目录时不会去掉其 `.git` 后缀。克隆将广告的 objects 与 refs 导入新的 Libra 仓库，构建目标 index，并物化选中的工作树；不会把源转换成 `.libra`，也不修改源的 index 或工作树。相对 `gitdir:` 指针相对于 gitfile 解析，失效指针会失败且不留下目标目录。使用 `--no-local` transport 语义时，Git 目录源支持协商 `--depth`；这不改变本地 Libra 源独立的 depth 行为。

本地 Git v2 bundle 可作为源：排除仓库目录后依次尝试 `<path>.bundle` 与 `<path>`。默认目标目录名去掉 `.bundle` 后缀。`HEAD` 取自 bundle 的 `HEAD` 行；没有该行时，若 bundle 含默认分支则检出它，否则不创建本地分支。普通路径上的 `--depth` 会按本地克隆警告忽略。`remote.origin.url` 记录 bundle 的绝对路径。

## 全局配置 Schema 保护

配置 schema 兼容性按角色判定。`libra clone` 在信任配置前，以只读方式检查 GlobalConfig 与 SystemConfig 元数据。真正的配置 future schema，或未注册／名称不匹配的迁移 receipt，在命令需要该作用域时以 `LBR-CONFIG-001` fail-closed。当前 manifest 已知的 Repository-only receipt（包括 `2026090801`）不会使配置库被误判为 future，受支持的配置值仍可读取。本 build 能识别 configuration-owned legacy-reader barrier；详见[配置兼容性](config.md#配置-schema-兼容性)。

全局路径为 `LIBRA_CONFIG_GLOBAL_DB` 或 XDG 配置目录（`$XDG_CONFIG_HOME/libra/config.db`，默认 `<home>/.config/libra/config.db`），在自动迁移前回退到 legacy `<home>/.libra/config.db`；系统路径为 `LIBRA_CONFIG_SYSTEM_DB` 或 `/etc/libra/config.db`。完整的进程环境／repo-local 存储设置可以证明无需 GlobalConfig（`cloud` 还须满足 D1 设置），但不能证明无需 SystemConfig 默认值。诊断只说明受影响的 scope、ledger 与版本，不输出配置值或未信任 receipt 名称。

本阶段对未知／不支持的状态只有升级路径，不执行自动修复。安装兼容的较新 Libra：
`curl --proto '=https' --tlsv1.2 -sSf https://download.libra.tools/install.sh | sh`。
禁止手工删除或修改 SQLite receipt。仅在明确需要本地对象访问时使用 `--offline` 或 `LIBRA_READ_POLICY=offline|local`；这些模式会告警，并不授权远端同步。

检出的文件会按 tree 条目 mode 的权限位物化（`100755` 可执行、`100644` 普通），并受进程 `umask` 约束（plan issues/470 FM-01）。

## 选项

### `<REMOTE_REPO>`（必需）

要克隆的远程仓库 URL。支持 Git（`git://host/user/repo.git`）、SSH（`git@host:user/repo.git`）和 HTTP(S)（`https://host/user/repo.git`）协议，也支持本地文件系统路径。原 Cloudflare Publish 站点恢复源（`libra+cloud://…`）已随 Publish 产品拆除；使用该 URL 会得到用法错误（退出码 129），并提示改为克隆 Git 远端或使用 `libra cloud` 做仓库备份。`cloud.clone_domains.*` 配置键已冷冻，不再读取。

```bash
libra clone git@github.com:user/repo.git
libra clone https://github.com/user/repo.git
libra clone git://host/user/repo.git
libra clone /path/to/local/repo
```

### `[LOCAL_PATH]`

可选目标目录。省略时，Libra 会从仓库 URL 推断目录名（例如从 `repo.git` 或 `repo.bundle` 推断 `repo`）。`--bare` 与 `--mirror` 使用 `<basename>.git`。空名与 `..` 会被拒绝。如果无法推断，会返回错误，要求用户显式指定路径。

```bash
libra clone git@github.com:user/repo.git my-dir
```

### `-b, --branch <NAME>`

检出 `<NAME>`，而不是远程 HEAD。Libra 先查找 `refs/heads/<NAME>`，不存在时再查找 `refs/tags/<NAME>`（不接受 `refs/tags/v1` 或 `refs/heads/main` 等完整引用名）。同名分支优先于同名 tag；命中 tag 时，Libra 将 `HEAD` 分离在剥离后的目标提交上并检出该提交，不创建本地分支也不写 `branch.*` 配置，JSON 输出 `"branch": null` 且不追加空仓库警告，`--bare` 与 `--no-checkout` 同样使 `HEAD` 分离。两者皆不存在时以 `LBR-REPO-003`（退出码 128）报错并清理目标目录。

与 Git 的有意差异：Libra 不输出 Git 的多行 detached-HEAD 提示段落，缺失名称的诊断文案保持 `fatal: remote branch '<NAME>' not found in upstream <remote>`。

```bash
libra clone -b develop git@github.com:user/repo.git
libra clone -b v1.0.0 git@github.com:user/repo.git
```

### `--single-branch`

只获取通向单个分支 tip 的历史（HEAD，或 `-b` 给出的分支）。当大型仓库只需要一个分支时，可减少传输量。`--depth`、`--shallow-since`、`--shallow-exclude` 在未给出 `--no-single-branch` 时隐含此标志（对齐 `git clone`）。单分支克隆会写入 `remote.<name>.fetch=+refs/heads/<branch>:refs/remotes/<name>/<branch>`。当 `-b` 解析为标签时，单分支克隆会为该标签写入 `remote.<name>.fetch=+refs/tags/<tag>:refs/tags/<tag>`、不创建 `refs/remotes/*` 跟踪引用，即使同时给出 `--no-tags` 也会保留该起点标签，且后续 `libra fetch` 会按该 refspec 更新该标签；如需在不支持标签目标 refspec 的旧版 Libra 中使用该仓库，可执行 `libra config unset --all remote.<name>.fetch` 清除配置。经传输层（`file://`、`--no-local` 或网络远程）执行单分支克隆时，默认只自动跟随指向已取回历史的标签；普通本地文件系统路径沿用本地克隆语义，仍获取全部标签。只有 Git 远程支持这种传输优化。
源仓库 `HEAD` 处于游离状态且未给 `--branch` 时，`--single-branch` 如实复现该游离 `HEAD`，不会虚构分支：既不创建本地分支，也不创建 `refs/remotes/<name>/<branch>`，记录的 refspec 让后续 fetch 落在 `refs/remotes/<name>/_detached/*` 下。

```bash
libra clone --single-branch -b main git@github.com:user/repo.git
```

### `--no-single-branch`

克隆所有分支的历史（默认），撤销先前的 `--single-branch`（命令行最后出现者生效）。clone 默认获取所有分支，故单独使用时为 no-op。

```bash
libra clone --single-branch --no-single-branch git@github.com:user/repo.git
```

### `--bare`

创建没有工作树的裸仓库。目标目录会直接成为对象存储。省略目标时默认名为 `<basename>.git`。Libra 把 `libra.db` 与 `objects` 放在目标根目录（不写 Git 风格的 `config`/`HEAD`/`refs` 文件）。裸克隆不写 index 与工作树文件。适用于中心/服务端仓库。

```bash
libra clone --bare git@github.com:user/repo.git
```

### `--mirror`

建立源仓库的镜像（类似 `git clone --mirror`）。隐含 `--bare`，原样映射源广告的全部合法 ref（`refs/heads/*`、`refs/tags/*`、`refs/notes/*`、`refs/mr/*` 等），不保留 `refs/remotes/*` tracking ref，并写入 `remote.<name>.mirror=true` 与 `remote.<name>.fetch=+refs/*:refs/*`。适用于服务端托管或备份仓库。

```bash
libra clone --mirror git@github.com:user/repo.git repo-mirror.git
```


### `--filter <spec>` / `--shallow-since <date>` / `--shallow-exclude <rev>`

Git 用于*减少*传输内容的 fetch 整形标志。`--filter=blob:none` 是部分克隆：本地传输（`file://` 或 `--no-local`）只传输提交与 tree，并记录 promisor 配置（`remote.<name>.promisor=true`、`remote.<name>.partialclonefilter=blob:none`、`extensions.partialClone=<name>`，远端名取 `-o` 或 `clone.defaultRemoteName` 的生效值），缺失对象随后按需从该 promisor 远端拉取。`combine:blob:none+tree:1`（等价于 `--filter=tree:1 --filter=blob:none`，两种顺序均可）只传输提交与它们的根 tree，记录为 `remote.<name>.partialclonefilter=combine:blob:none+tree:1`。其余 filter 规格一律 fail-closed 并以 `LBR-UNSUPPORTED-001` 拒绝（`tree:<depth>`、`object:type=<type>`、`blob:limit=<n>`、`sparse:path=<path>`、`combine:...` 以及取值不同的重复 `--filter`）；`--filter=sparse:oid=<rev>:<path>` 从 `<rev>:<path>` 的 blob 读取稀疏规则，保留全部提交与 tree，只保留路径命中规则的 blob，并记录 `remote.<name>.partialclonefilter=sparse:oid=<rev>:<path>`；被过滤掉的 blob 随后按需从 promisor 远端拉取；该按需拉取与普通传输一样输出 `Receiving objects`，并遵循全局 `--progress` 设置（`auto` 只在终端绘制，`text` 始终绘制，`none` 从不绘制）。源未广告 `filter` 能力时回退为完整克隆（不写 promisor 配置）。在 `libra upload-pack` 服务端及经 `LocalClient` 的本地克隆/拉取路径上，若源仓库配置了 `uploadpack.allowfilter`、`uploadpackfilter.allow`、`uploadpackfilter.<type>.allow` 或 `uploadpackfilter.tree.maxDepth`，会严格校验过滤策略并拒绝被禁用或超深的请求（仅在完全未配置策略键时对直接本地克隆保持兼容放行）；按需 promisor 懒拉取会读取严格级联 `promisor.quiet=true|false` 配置（`R261209-02`）。`--shallow-since`/`--shallow-exclude` 按日期或排除 ref 限定浅历史，但 **Libra 的 fetch 只支持用 `--depth` 主动限定浅历史**，因此这两个标志被接受但**忽略并告警**。不带 `--depth` 时会获取源中可用的历史；若源本身已浅，克隆仍为浅克隆并保留源通告的边界。`--shallow-exclude` 可多次给出。

```bash
libra clone --filter blob:none git@github.com:user/repo.git
libra clone --shallow-since "2 weeks ago" git@github.com:user/repo.git
```

### `--sparse`

克隆过程中初始化 cone 模式的稀疏检出：只物化顶层文件（索引在任何写入之前就收窄，因此 `--filter=blob:none` 克隆只取回这些 blob），更深的路径保留在索引中并置上 skip-worktree 位（`libra ls-files -t` 显示为 `S`）。克隆会写入 `.libra/info/sparse-checkout` 并记录 `core.sparseCheckout=true` 与 `core.sparseCheckoutCone=true`。自 Wave AH（`CSR2-01` / `CFP-17`）起，可通过 [`libra sparse-checkout`](sparse-checkout.md) 管理规则，且 `checkout`、`switch`、`reset`、`restore` 与广义部分克隆 `merge`（支持修改与多目录重命名 `t6421#2/#3` 及 `GIT_TRACE2_PERF` `promisor`/`fetch_count` 遥测）均遵循稀疏规则。

```bash
libra clone --sparse --filter=blob:none git@github.com:user/repo.git
```

普通克隆会记录 `remote.<name>.fetch=+refs/heads/*:refs/remotes/<name>/*`；单分支克隆记录更窄的 `+refs/heads/<branch>:refs/remotes/<name>/<branch>`；`--revision` 克隆不写任何 fetch refspec（不建远端跟踪引用）。用 `config set --add remote.<name>.fetch` 追加时，已记录的条目仍保留在首行。

### `--ref-storage-format <format>`

对齐 Git 的 `--ref-storage-format`：Libra 的引用存储在 SQLite，因此 `sqlite` 被接受为 no-op，其余格式一律 fail-closed——`files` 与 `reftable` 未实现（`LBR-UNSUPPORTED-001`），未知取值按用法错误拒绝（`LBR-CLI-002`，对应 Git 的 `unknown ref storage format`）。`libra rev-parse --show-ref-storage-format` 如实输出当前后端。

```bash
libra clone --ref-storage-format=sqlite git@github.com:user/repo.git
```

### `-l, --local` / `--no-local`

对齐 Git：对**普通本地 Git 路径**选择「本地克隆」还是传输。非浅源的普通路径默认走本地克隆（`-l`/`--local` 也恢复该语义）：`--depth`、`--shallow-since`、`--shallow-exclude`、`--filter` 被忽略，并输出 Git 原文警告（`warning: --depth is ignored in local clones; use file:// instead.` 及其对应行）。已有浅边界的 Git 源走传输，以保留边界。`--no-local` 或 `file://` 走传输并尊重 `--depth`。Libra 仍从不硬链接，始终复制对象。两 flag 互相覆盖，最后出现者生效。本地 Libra 源不变：普通路径与 `file://` 上的 `--depth` 都以 `LBR-REPO-002` fail-closed。

若本地 Libra 源目录同时包含有效的 `.libra` 工作树存储和位于根目录的另一套裸存储，refs、HEAD 与对象均以 `.libra` 存储为准。根目录裸存储不会覆盖工作树，也不会被修改。该选择适用于默认本地克隆、`--bare`、`--no-local` 以及后续本地 fetch。

```bash
libra clone -l /path/to/source /path/to/dest
```

大型仓库的**本地路径克隆**（数千提交 / 数十万可达对象）经由与 `repack`/`pack-objects`/`maintenance` 相同的共享 pack 编码器完成，不再停住于 “Fetching objects”（ADR-CLH-01 / issues/496）。

### 本地硬链接

本地 Libra 源在源与目标同一文件系统时会把对象存储硬链接到克隆（`--local` 与默认本地路径；首次硬链接失败后回退复制，显式 `--local` 失败即以 `LBR-IO-002` 拒绝）；`--no-local` 保持复制的传输路径。`objects/info/alternates` 的相对条目会按 Git `copy_alternates` 改写为绝对路径。

### `--depth <N>`

创建浅克隆，将历史截断到指定提交数。`N` 必须是正整数。除非给出 `--no-single-branch`，否则隐含 `--single-branch`（对齐 `git clone`）。
按传输语义访问的 Git 源支持浅传输，包括 `file://`、`--no-local` 的本地路径，以及已有浅边界的普通本地 Git 路径。
本地 Libra 源会以 `LBR-REPO-002` 拒绝 `--depth`：该传输路径不能声明 shallow boundary，若接受会留下缺父提交的克隆。此 fail-closed 行为是已接受的终态（开发兼容登记 D20 决策），不是待补缺口。
非浅源的普通文件系统 Git 路径会忽略 `--depth` 并告警（issues/474 CL-06）。
通过 `file://` 或 `--no-local` 访问的本地 Git 源按各 want 的最短距离截断，再做一次边界计算：有父提交未被发送，或根提交恰好落在深度截止上时，该提交写入 `.libra/shallow`（issues/474 CL-04）。

```bash
libra clone --depth 1 git@github.com:user/repo.git
libra clone --depth 50 git@github.com:user/repo.git
```

### `--reject-shallow` / `--no-reject-shallow`

`--reject-shallow` 与 `--no-reject-shallow` 互为开关对，后出现者生效：`--reject-shallow --no-reject-shallow` 正常克隆浅源，`--no-reject-shallow --reject-shallow` 则拒绝。单独使用 `--no-reject-shallow` 即默认行为（no-op）。

本地 Git 浅源在创建目标目录前即被拒绝，即使同时指定 `--depth` 也一样（exit 128，对齐 `git clone --reject-shallow`）。不带该标志克隆浅源时，会把源的 `.git/shallow` 边界并入 `.libra/shallow`，使 `log` / `fsck` 可遍历。本地 Libra 源带 `--depth` 仍在对象传输前以 `LBR-REPO-002` fail-closed。

对网络远程，`--reject-shallow` 目前仅在未请求 `--depth` 时，于 fetch 后拒绝浅结果。指定 `--depth` 后会跳过该网络后置检查，即使源本身已浅；这一点比 Git 的源检查范围更窄。

Git、HTTPS 和 SSH 源可公布已有的浅边界；克隆时 Libra 会保留这些边界。若一次广告包含超过 4,096 个不同的浅边界，Libra 会拒绝，以限制对象存储检查的工作量。

upload-pack 响应中的 `shallow` 与 `unshallow` 行合计去重后，最多接受 4,096 个不同的对象 ID。
这些响应行（含重复）总数最多为 8,192，每个 ID 均按服务端对象格式校验；超限或格式错误返回 `LBR-NET-002`。

检查这些边界提交时，每个提交的解码后对象 payload 最多 4 MiB，单次克隆累计读取的解码后提交 payload 最多 64 MiB，累计最多处理 262,144 个父提交 ID。超限会中止克隆；累计上限错误会建议减少获取的引用，或请远端所有者减少浅边界。

网络 Git（`git://`）、HTTP(S) 和 SSH 克隆 fetch 会在更新引用前，对照最终浅边界校验目标对象与新获取提交的父边；未标记的缺失父提交会使克隆失败。校验使用的临时父边文件最多 1 GiB，本次 pack 的提交 ID 临时缓冲最多 64 MiB（目前最多约 2,097,152 个提交）。有效但很大的 pack 也可能触及这两项资源上限；克隆会在更新引用前报错，并不代表 pack 损坏。若深度响应的浅边界还需进一步校验，最多检查 16,384 个请求对象或标签目标。浅边界祖先遍历另分别最多访问 262,144 个不同提交和 262,144 条父边。远端对象类型探测与读取的标签数据共用每次浅响应校验 256 MiB 的解码后对象 payload 额度。任一项超限时，可减少选取的引用（例如使用 `--single-branch`），再分次 fetch 其余引用。

智能 HTTP 还会在 upload-pack POST 后重新检查浅边界；若边界自发现阶段起发生变化，克隆会在写入 pack 或引用前报告 `NetworkProtocol` 错误并提示重试，然后尝试清理部分创建的目标目录。

```bash
libra clone --reject-shallow git@github.com:user/repo.git
```

### `--reference <repo>` / `--reference-if-able <repo>` / `--shared`（`-s`） / `--no-shared` / `--dissociate`

Git 的对象共享标志用于设置 `objects/info/alternates`，让克隆从其他本地对象库借用或共享对象：

- `--reference <repo>`（可重复、自动去重，支持解析裸仓/非裸仓/`gitdir:` 指针仓）会将引用对象库写入 `objects/info/alternates`（即使同时指定 `--no-local` 也照常借用），并在 fetch 阶段经 `apply_alternates_to_negotiation` 协商已有对象以减少重复传输；缺失或无效的引用路径会 fail-closed 报错。
- `--reference-if-able <repo>`（可重复）在引用仓库可用时行为与 `--reference` 一致，缺失或不可用时静默跳过（递归克隆子模块时亦用于查找对应子模块引用）。
- `--shared`（`-s`）会将本地 Libra 源注册为受保护 alternate，用于借用读取并保护源对象不被 GC、驱逐或擦除（与 `--reference` 组合时自动去重）；对本地 Git 或网络源显式使用时告警。`clone.shared=true` 可在源符合条件时默认启用。
- `--no-shared` 覆盖 `--shared` 或配置默认值。
- `--dissociate` 保持克隆完全自包含且不保留 `objects/info/alternates`：复制所需对象而不借用 `--reference`、`--shared` 或本地源继承的 alternate。

不带 `--depth` 时，克隆获取源中可用的历史；已浅源仍保留其浅边界。

```bash
libra clone --reference /path/to/local/mirror git@github.com:user/repo.git
libra clone --dissociate git@github.com:user/repo.git
```

### `--progress`

当 `stderr` 被重定向到文件或管道（非 TTY）时，在 `stderr` 输出完成进度行（`Receiving objects: 100%`）；TTY 下使用交互式 spinner。`--progress` 是布尔开关：仓库 URL 仍是位置参数，不会被当作该开关的取值消费。显式模式用 `--progress=<MODE>`，抑制完成行用 `--progress=none`（或 `--no-progress`）。`json`、`text`、`none`、`auto` 四个旧模式 token 紧跟在裸 `--progress` 后仍会被当作模式；源目录若正好叫这些名字，用 `--` 分隔（例如 `libra clone --progress -- text dest`）。

```bash
libra clone --progress https://github.com/user/repo.git
```

### `--no-progress`

在克隆期间抑制 fetch 进度条（“Receiving objects” spinner），对齐 `git clone --no-progress`。其它输出不受影响。

```bash
libra clone --no-progress git@github.com:user/repo.git
```

### `-n`, `--no-checkout`

克隆后不把 HEAD 检出到工作区，对齐 `git clone -n` / `git clone --no-checkout`。objects、refs 与 HEAD 仍会设置，只跳过工作区检出，因此目标目录只有仓库元数据而没有检出的文件。

```bash
libra clone -n git@github.com:user/repo.git
```

### `-c`, `--config <key=value>`

在新仓库中写入配置项，对齐 `git clone -c`。可重复，按命令行顺序记录（`-c a.b=1 -c a.b=2` 两个值都会保存）。`clone.defaultRemoteName=<name>` 在初始 fetch 之前生效（远端跟踪引用使用该名字）；显式 `-o`/`--origin` 优先于它，两者都缺省时使用全局 `clone.defaultRemoteName`。空键（`-c =v`）以 `LBR-CLI-002` 拒绝。

```bash
libra clone -c core.foo=bar git@github.com:user/repo.git
```

### `--revision <REV>`

只克隆指定修订（例如 `refs/heads/main` 或 `refs/tags/v1`），并检出为游离 HEAD，对齐 `git clone --revision`。不会创建本地分支、标签或远端跟踪引用，也不写入 `remote.<name>.fetch`，因此克隆只包含该修订可达的对象。与 `--branch`、`--mirror` 互斥（`LBR-CLI-002`）。

```bash
libra clone --revision=refs/tags/v1 git@github.com:user/repo.git
```

### `--separate-git-dir <DIR>`

把仓库元数据放在 `<DIR>` 而不是 `<workdir>/.libra`，并在 `<workdir>/.libra` 留下 `gitdir: <DIR>` 指针文件，对齐 `git clone --separate-git-dir`。克隆过程（含初始检出）始终以工作区内的元数据运行，只在检出于完成后才迁移到 `<DIR>`，因此失败不会留下半迁移的仓库。`<DIR>` 必须不存在或为空目录。不能与 `--bare`/`--mirror` 组合（`options '--bare' and '--separate-git-dir' cannot be used together`，`LBR-CLI-002`）。只读仓库的命令——`status`、`log`、`cat-file` 与无参数 `branch`——会解析该指针布局并在 `<DIR>` 上工作；会写 ref 的子命令在后续卡片落地前默认拒绝。

```bash
libra clone --separate-git-dir ~/.libra-meta/repo git@github.com:user/repo.git
```

### `-o`, `--origin <NAME>`

用 `<NAME>` 命名远端（及其 `refs/remotes/<NAME>/*` 跟踪引用），取代默认的 `origin`，对齐 `git clone -o`。分支跟踪配置（`branch.<branch>.remote`）与 `remote.<NAME>.url` 都使用所选名称。该选项适用于标准克隆。

```bash
libra clone -o upstream git@github.com:user/repo.git
```

## 常用命令

```bash
libra clone git@github.com:user/repo.git
libra clone https://github.com/user/repo.git
libra clone git@github.com:user/repo.git my-dir
libra clone --bare git@github.com:user/repo.git
libra clone -b develop git@github.com:user/repo.git
libra clone --single-branch -b main git@github.com:user/repo.git
libra clone --depth 1 git@github.com:user/repo.git
```

## 人工输出

默认人工模式将分阶段进度写入 `stderr`，最终摘要写入 `stdout`。

阶段：

- `Connecting to <url> ...`
- `Initializing repository ...`
- `Fetching objects ...`
- `Configuring repository ...`
- `Checking out working copy ...`（仅非裸仓库）

成功输出：

```text
Cloned into 'repo'
  remote: origin -> git@github.com:user/repo.git
  branch: main
  signing: disabled

Tip: using existing SSH key at ~/.ssh/id_ed25519
```

裸克隆：

```text
Cloned into bare repository '/path/to/repo.git'
  remote: origin -> git@github.com:user/repo.git
  branch: main
  signing: disabled
```

空远程：

```text
Cloned into 'empty'
  remote: origin -> git@github.com:user/empty.git
  signing: disabled

warning: You appear to have cloned an empty repository.
```

`--quiet` 会抑制所有进度和最终成功摘要，包括警告。

## 结构化输出

`libra clone` 支持全局 `--json` 和 `--machine` 标志。

- `--json` 向 `stdout` 写入一个成功信封
- `--machine` 以紧凑单行 JSON 写入相同 schema
- 两者都会抑制进度输出和嵌套的 init/fetch 输出
- 成功时 `stderr` 保持干净

示例：

```json
{
  "ok": true,
  "command": "clone",
  "data": {
    "path": "/Users/eli/projects/my-repo",
    "bare": false,
    "remote_url": "git@github.com:user/repo.git",
    "remote_name": "origin",
    "branch": "main",
    "object_format": "sha1",
    "repo_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "vault_signing": false,
    "ssh_key_detected": "/Users/eli/.ssh/id_ed25519",
    "shallow": false,
    "warnings": [],
    "gitignore_converted": [".libraignore"],
    "objects_fetched": 42,
    "bytes_received": 4096
  }
}
```

空远程返回 `"branch": null` 和一个警告：

```json
{
  "ok": true,
  "command": "clone",
  "data": {
    "path": "/Users/eli/projects/empty-repo",
    "bare": false,
    "remote_url": "git@github.com:user/empty-repo.git",
    "remote_name": "origin",
    "branch": null,
    "object_format": "sha1",
    "repo_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "vault_signing": false,
    "ssh_key_detected": null,
    "shallow": false,
    "warnings": [
      "You appear to have cloned an empty repository."
    ],
    "gitignore_converted": [],
    "objects_fetched": 0,
    "bytes_received": 0
  }
}
```

### Schema 说明

- `remote_name` 是配置的远端名称（默认 `origin`，标准克隆下为 `-o`/`--origin` 的值）
- `branch` 是实际检出的分支；远程没有 refs 时为 `null`
- `gitignore_converted` 列出从 `.gitignore` 转换写出的 `.libraignore` 文件（工作区相对路径）；始终存在（裸克隆或源无 `.gitignore` 时为空）
- `shallow` 表示本次是否实际使用 `--depth` 抓取；`false` 不代表源中继承的浅边界不存在
- `source_kind` 与 `cloud_site` 是保留的可选字段；目前所有受支持的克隆源均会省略它们
- init 中的 `ref_format` 和 `converted_from` 被有意排除
- `objects_fetched` / `bytes_received` 给出 Git 源 fetch pack 的对象数与字节大小

## 设计动机

### `--recurse-submodules` 递归子模块支持

Libra 早期曾延后子模块（历史条目 D1/D4）；自 Wave AF（`GAW-04`）与 Wave AG（`CFP-01`）起已联动 [`libra submodule`](./submodule.md) 实现递归子模块克隆（`--recurse-submodules[=<pathspec>]`、`--recursive`、末次生效的 `--no-recurse-submodules`、`--shallow-submodules`、`--remote-submodules`、`--[no-]also-filter-submodules`、`clone.filterSubmodules`、`--reference-if-able` 子模块借用查找与 `-j`/`--jobs`）。详见 [`docs/development/commands/_compatibility.md`](../../development/commands/_compatibility.md) 条目 **D1** 与 **D4**。

### 克隆期间引导 vault

Libra 在 clone 期间复用与 `libra init` 相同的 `run_init()` 路径来初始化仓库 vault 与 PGP 密钥，但不再默认写入 `vault.signing=true`（`vault_signing: false`、`signing: disabled`），因此克隆出的仓库默认生成未签名提交，与 `libra init` 及 Git 对齐。由于密钥已预先就绪，后续按需开启签名只需使用 `-S`/`--gpg-sign`、配置 `commit.gpgSign=true` 或显式配置 `vault.signing=true`。

### 忽略文件转换

Libra 使用 `.libraignore` 作为忽略策略。非裸克隆期间，每个检出的 `.gitignore` 都会复制到同级 `.libraignore`。已有的用户自有 `.libraignore` 文件会被保留并作为警告展示；原始 `.gitignore` 文件保持不变。

### 用 `--depth` 进行浅克隆

浅克隆对于 CI/CD 流水线和不需要完整历史的大型 monorepo 很重要。Libra 对能协商 shallow boundary 的 Git 远程支持 `--depth N`：历史会截断到指定提交数。depth 值在解析时校验（必须是正整数），并传递到 fetch 协议层。本地 Libra 源维持 fail-closed 返回 `LBR-REPO-002`（已决终态，见开发兼容登记 D20）。对于 `--shallow-since`/`--shallow-exclude`（以及 partial-clone 的 `--filter`）：Libra 的 fetch 只支持用 `--depth` 主动限定浅历史、无 partial-clone/promisor 支持，故这些 flag 按 no-op 接受——忽略并告警；**不应用该优化**。不带 `--depth` 时会获取源中可用的历史，但已有浅源的通告边界仍会保留。每个给出的 flag 追加一条 warning（与 Git 在服务器不支持 `--filter` 时告警回退到未过滤克隆一致）。

### `--sparse` 标志

自 Wave AH（`CSR2-01` / `CFP-17`）起，稀疏检出（`libra clone --sparse` 与顶层 [`libra sparse-checkout`](sparse-checkout.md)）已正式重开并交付，支持 cone/non-cone `.libra/info/sparse-checkout` 规则、SQLite/Redb 双后端配置持久化以及跨命令 `skip-worktree` 语义（详见 [`docs/development/commands/_compatibility.md`](../../development/commands/_compatibility.md) 条目 **D10**）。

### `--single-branch` 标志

与 `--branch` 组合时，`--single-branch` 通过只获取指定分支的历史来减少 clone 期间传输的数据量。`--depth` / `--shallow-since` / `--shallow-exclude` 在未给出 `--no-single-branch` 时同样收窄。这对包含许多长期分支的大型仓库尤其有用，例如 CI 构建某个特定 release 分支时只需要一个分支。Git 也支持此能力；jj 不支持，因为它的 operation-log 模型按设计获取所有 refs。

## 参数对比：Libra vs Git vs jj

| 参数 / 标志 | Git | jj | Libra |
|---|---|---|---|
| 远程 URL（位置参数） | `git clone <url>` | `jj git clone <url>` | `libra clone <url>` |
| 目标目录 | `git clone <url> <dir>` | `jj git clone <url> <dir>` | `libra clone <url> <dir>` |
| 指定分支 | `-b` / `--branch` | `-b` / `--branch`（jj 0.17+） | `-b` / `--branch` |
| 单分支 | `--single-branch` | N/A | `--single-branch` |
| 不限单分支 | `--no-single-branch` | N/A | `--no-single-branch`（撤销 `--single-branch`；默认即所有分支） |
| 裸克隆 | `--bare` | N/A | `--bare` |
| 浅克隆（depth） | `--depth <n>` | N/A | Git 远程支持；本地 Libra 源 fail-closed (`LBR-REPO-002`) |
| 按日期浅克隆 | `--shallow-since=<date>` | N/A | Git 远程按 no-op 接受（忽略+告警；仅 `--depth` 可新增深度限制；保留源浅边界） |
| 排除浅边界 | `--shallow-exclude=<rev>` | N/A | Git 远程按 no-op 接受（忽略+告警；仅 `--depth` 可新增深度限制；保留源浅边界） |
| 镜像克隆 | `--mirror` | N/A | `--mirror`（隐含 `--bare`；无 tracking ref；普通远端设 `remote.<name>.mirror=true` 与 `+refs/*:refs/*`，Mega2 代码视图远端设 `+refs/heads/*:refs/heads/*` 并排除 `refs/libra/traces`） |
| 引用仓库 | `--reference <repo>` / `--reference-if-able <repo>` | N/A | 注册去重后的裸仓/非裸仓/gitfile alternate（`--no-local` 下亦生效）并参与 fetch 协商；`--reference-if-able` 静默跳过不可用引用 |
| 共享对象库 | `--shared` / `-s` | N/A | 本地 Libra 源注册受保护 alternate（与 `--reference` 去重）；其它源显式使用时告警 |
| 从引用仓库脱离 | `--dissociate` | N/A | 保持克隆自包含且不保留 `objects/info/alternates`，复制对象而不借用 |
| 禁用硬链接 | `--no-hardlinks` | N/A | 强制复制本地对象而非硬链接 |
| 递归 submodule | `--recurse-submodules` | N/A | 已支持（`--recurse-submodules[=<pathspec>]`、`--recursive`、`--no-recurse-submodules`、`--shallow-submodules`、`--remote-submodules`、`--[no-]also-filter-submodules`、`-j`） |
| 浅 submodule | `--shallow-submodules` | N/A | N/A |
| 独立 git dir | `--separate-git-dir=<dir>` | N/A | N/A（已移除） |
| 模板目录 | `--template=<dir>` | N/A | N/A（由 init 内部处理） |
| Quiet 模式 | `-q` / `--quiet` | `--quiet` | `--quiet`（全局标志） |
| Verbose / 进度 | `--progress` / `--verbose` | N/A | `--progress` 是 clone 的布尔开关；裸 `--progress` 在重定向 stderr 时输出完成行；`--progress=<mode>` 选择显式全局模式；`--verbose` N/A |
| 不检出 | `-n` / `--no-checkout` | N/A | `--no-checkout` |
| 稀疏检出 | `--sparse` | N/A | `--sparse`（cone 模式 `.libra/info/sparse-checkout` 与 `skip-worktree`） |
| Filter（部分克隆） | `--filter=<spec>` | N/A | 支持本地与网络 filter 协商；当源仓库配置 `uploadpack.allowfilter` / `uploadpackfilter.*` 时本地克隆强制校验策略（`R261209-02`）；`--depth` 仍可叠加 |
| Bundle URI | `--bundle-uri=<uri>` | N/A | `--bundle-uri=<uri>`（本地路径 / `file://`，单个 bundle 或 bundle list） / `--no-bundle-uri` |
| Vault 签名引导 | N/A | N/A | 始终启用（匹配 init） |
| SSH key 检测 | N/A | N/A | 自动检测 + 提示 |
| 结构化 JSON 输出 | N/A | N/A | `--json` / `--machine` |
| 错误提示 | 最少消息 | 最少消息 | 每种错误都有可操作提示 |

## 错误处理

HTTP(S) 发现发生在目标仓库创建之前。当前目录不属于 Libra 仓库时，使用默认的协议 v2 协商，并可回退接受服务端的旧版协议广告。

每个 `CloneError` 变体都映射到显式 `StableErrorCode`，不依赖消息子串推断。

| 场景 | 错误码 | 退出 | 提示 |
|------|--------|------|------|
| 无法推断目标路径 | `LBR-CLI-002` | 129 | "please specify the destination path explicitly" |
| `--bundle-uri` 与 `--depth` / `--shallow-since` / `--shallow-exclude` 同用 | `LBR-CLI-002` | 129（Git 退出 128） | 无（`fatal: options '--bundle-uri' and '--depth/--shallow-since/--shallow-exclude' cannot be used together`） |
| 克隆初始化阶段遇到损坏的远端 HEAD | `LBR-REPO-002` | 128 | "run 'libra remote set-head <remote> --auto' or verify the local repository state"（fail-closed，不写入 HEAD、分支或 reflog，不输出数据库私有路径或行内容） |
| 目标已存在且非空 | `LBR-CLI-003` | 129 | "choose a different path or empty the directory first" |
| 目标已包含仓库 | `LBR-REPO-003` | 128 | "the destination already contains a libra repository" |
| 无法创建目标目录 | `LBR-IO-002` | 128 | "check directory permissions and disk space" |
| 本地路径不存在 | `LBR-REPO-001` | 128 | "use a valid libra repository path or a reachable remote URL" |
| URL 格式错误或 scheme 不支持 | `LBR-CLI-003` | 129 | "check the clone URL or scheme" |
| 认证 / 权限拒绝 | `LBR-AUTH-002` | 128 | "check SSH key / HTTP credentials and repository access rights" |
| discovery 期间 SSH 公钥拒绝 | `LBR-AUTH-002` | 128 | 检查实际选择的密钥、SSH agent 与仓库权限；参阅 [SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh) |
| 网络不可达 | `LBR-NET-001` | 128 | "check the remote host, DNS, VPN/proxy, and network connectivity" |
| pkt-line discovery / 传输帧错误 | `LBR-NET-002` | 128 | "check that the remote serves Git data and that a proxy has not altered the response" |
| 其他 discovery 协议错误 | `LBR-NET-002` | 128 | "the remote did not complete discovery successfully; retry and inspect server/protocol settings" |
| 找不到远程分支 | `LBR-REPO-003` | 128 | "use `-b <branch>` to specify an existing branch" |
| 对象格式不匹配 | `LBR-REPO-003` | 128 | "the remote and local repository use different object formats" |
| 检出解析失败 | `LBR-REPO-003` | 128 | "check that the fetched branch or commit exists on the remote and retry" |
| 检出读取失败 | `LBR-IO-001` | 128 | "verify repository permissions and integrity, then retry the clone" |
| 检出写入失败 | `LBR-IO-002` | 128 | "check directory permissions, available disk space, and open-file limits, then retry" |
| 检出 LFS 下载失败 | `LBR-NET-001` | 128 | "check network connectivity and LFS server credentials, then retry" |
| 内部不变量 | `LBR-INTERNAL-001` | 128 | Issues URL |

线格式为 capability-first：discovery 先读 `object-format`（缺省 `sha1`）再校验 OID 宽度；无 capability 的 64-hex 广告 fail-closed，不再按长度推断 sha256。Libra↔Libra blake3 clone 协商 `object-format=blake3`，并以 discovery kind 初始化目标仓。格式不匹配映射 `LBR-REPO-003`（退出码 128），任一侧为 blake3 时附带扩展提示。覆盖测试：`blake3_clone_round_trip`、`clone_sha256_libra_local_remote_succeeds`、`protocol_object_format_mismatch_error_contract`。

**本地 Git sha256 拒绝门（B3-12）：** 本地路径 Git 源若 `extensions.objectformat=sha256`，在任何目标写入前拒绝（`LBR-CLI-002`，退出码 129）；SHA-256/BLAKE3 Libra 仓请用 `libra init --object-format` 新建。未知/损坏 `objectformat` → `LBR-REPO-002`；不可读 config → `LBR-IO-001`。网络 Git sha256 暂缓（DEFER-B3-10）。覆盖：`clone_rejects_sha256_git_source`、`clone_rejects_unknown_git_source_format`。

### `--bundle-uri=<uri>` 与 `--no-bundle-uri`

`--bundle-uri=<uri>` 在拉取远端之前从本地路径或 `file://` URI 读取单个 bundle 或 bundle list（当 URI 不指向 bundle 文件时按 bundle list 解析；可重复，后者覆盖前者；可由后续 `--no-bundle-uri` 取消）。空值（`--bundle-uri=`）作为无操作接受；但给出 `--bundle-uri`（含空值）同时给出 `--depth`、`--shallow-since` 或 `--shallow-exclude` 时，在发现远端与创建目标目录前即拒绝（`LBR-CLI-002`，退出 `129`；Git 为 `128`）。

关键语义与差异：

- 仅读取本地普通文件与 `file://` URI（Unix 上先以 `O_NONBLOCK` 打开再检查 `fstat` 是否为普通文件，不会在 FIFO 上阻塞，且受 `MAX_BUNDLE_BYTES` 上限保护）；`https://` 等未支持 scheme 发出警告后降级为正常克隆。
- bundle list 格式：严格解析 `[bundle]`（默认 `version = 1`、`mode = all`，可选 `mode = any` 与 `heuristic = creationToken`）与 `[bundle "<id>"]`（必须提供 `uri`，可选 `creationToken`）；任何不可解析行、未知 `version`/`mode` 或缺失 `uri` 均使整份列表无效。相对 URI 按列表文件所在目录解析并按规范化绝对路径去重（保留首次出现者）；先读头部（每个 ≤ 1 MiB），仅在决定安装时读取完整 bundle（同一时刻内存中只保留一个 bundle）。`all` 模式按对象库实况多轮交替检查前置条件与安装（使前一个 bundle 的内部提交可满足后续前置条件）；`creationToken` 按 token 从大到小尝试并在每次安装后回溯重试较新的待定条目，直至最新条目安装或无法前进。
- bundle list 与 Git 的差异及上限：`any` 模式按列表顺序尝试并跳过前置条件不满足的条目（Git 的顺序未定义且在首个下载成功条目处停止）；不持久化 `fetch.bundleURI`/`fetch.bundleCreationToken`；不支持嵌套 bundle list 与依赖外部 delta base 的 thin bundle（安装失败即发警告并跳过）。列表上限 1 MiB、去重后 ≤ 1024 条，单次 `--bundle-uri` 累计读取上限 4 GiB（超限时停止并警告 `bundle URI processing stopped: read budget exhausted`）。
- 任何 bundle 或列表读取、格式、解包或闭包完整性失败均降级为脱敏警告（凭据经 `redact_url_credentials` 脱敏，在克隆结束时随 `warnings` 输出），继续从远端克隆；前置条件缺失的 bundle 静默跳过。
- 安装后的 pack 在同一把 `PackInstallLock` 内逐对象校验直接引用及对象类型，不完整即立即删除新安装的 pack/idx，保证 `libra fsck` 通过。
- 已校验完整的 bundle head 作为 `have` 参与 fetch 协商，已位于其保留对象集合中的提交 want 会经集合查询直接剪枝而不重新遍历对象库，已覆盖的历史不再重复传输（全部 want 均已满足时跳过对象传输、`objects_fetched` 为 `0`，同时正常更新引用与自动跟随 tag；不在 bundle 中的附注 tag 对象在启用 tag 时仍会拉取）；不完整的 bundle 已被移除，不参与协商。`GIT_TRACE_PACKET` 暂不支持。
- 暂不写入 `refs/bundles/*`，改为在 `--json`/`--machine` 中输出可选字段 `data.bundle_uri`（`{"uri":"<脱敏值>","applied":[{"name":"...","oid":"..."}]}`；未给出、已取消或为空值时省略）。

**云备份恢复 kind（B3-14）：** `libra cloud restore` 只使用 D1 `repositories.object_format` 元数据（绝不按 `o_id` 长度推断）。见 [`cloud.md`](cloud.md#对象格式b3-09--b3-14)。

Init 错误会通过 `InitError -> CliError` 透明转发。

### 清理失败可见性

当 clone 失败时，`cleanup_failed_clone()` 会尝试删除部分创建的目录。如果清理本身也失败，该警告会通过 `with_priority_hint()` 附加到错误上，使其同时出现在人工和 JSON 错误输出中，而不是被静默吞掉。

### 非裸检出是成功条件

`setup_repository()` 使用 `execute_checked_typed()`，它返回类型化的 `RestoreError` 变体。如果检出失败，clone 会报告失败，不会静默成功并留下损坏的工作树。

## Vault 与身份

- Clone 始终使用 `vault: true` 初始化，与 `libra init` 默认值一致
- init 的 `vault_signing` 和 `ssh_key_detected` 会透明转发到 `CloneOutput`
- SSH key 检测使用 init 阶段隔离出的 `HOME`

## 兼容性说明

- `--recurse-submodules[=<pathspec>]` / `--recursive`（含 `--shallow-submodules`、`--remote-submodules`、`--[no-]also-filter-submodules`、`-j`）现已联动 [`libra submodule`](./submodule.md) 支持递归子模块克隆
- `--reference` / `--reference-if-able` 会注册去重后的对象 alternate（支持裸仓/非裸仓/gitfile 与 `--no-local`）并参与 fetch 协商；`--shared` 为本地 Libra 源注册受保护 alternate；`--no-shared` / `--dissociate` 保持克隆自包含且不保留 `objects/info/alternates`
- Clone 始终引导 vault 密钥但默认不开启自动提交签名（`vault.signing` 保持未设置）；如需启用自动签名，可在克隆后配置 `commit.gpgSign=true` 或 `vault.signing=true`
- `--depth` 值必须是正整数；0 或负数会在解析时被拒绝
- `--no-checkout` 会设置 objects/refs/HEAD 但跳过工作区检出；若想完全不要工作树（无 `.libra` 工作区布局），改用 `--bare`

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

对象传输阶段检测到的 pkt-line 错误（包括标头或 payload 截断）使用相同协议错误码及
提示。discovery 中的普通 IO 错误仍为 `LBR-IO-001`；host-key 指引见下方 SSH 章节。

pack 完整性与 pkt-line 帧格式是不同错误：在完整帧边界结束但 pack 未完整时，clone
仍使用既有 `LBR-NET-001` 传输错误与网络重试提示；fetch/pull 对此使用 `LBR-NET-002`。

## Git 与 SSH 广告帧边界

Git/SSH pkt-line 广告读取器拒绝声明长度 `0001` 至 `0003`、不完整的四字节标头，
以及声明 payload 内的截断 EOF。flush `0000`、空 payload `0004` 和最大 `ffff`
帧保持既有行为。读取边界的 typed pkt-line 错误经分类得到 `LBR-NET-002`；
普通传输 IO 和 idle 超时经分类仍为 `LBR-NET-001`。

在 `git://` 取对象前的 advertisement 阶段，fetch、clone 和 pull 已将这些错误
报告为 `LBR-NET-002`，包括零字节广告；提示为
`check that the remote serves Git data and that a proxy has not altered the response`。
长度 1–3 之前可能触发 panic；截断广告之前返回 `LBR-NET-001` 与网络/传输提示。
Git discovery 现在保留协议错误分类；SSH 广告透传与有界清理见下节。
所有读取点均要求四位 ASCII 十六进制标头。

该广告阶段不同于协商后的 upload-pack 响应：HTTP(S) discovery 广告帧分类和空 upload-pack 响应
分类不变。测试已覆盖真实本机 TCP 取对象广告读取及公开 fetch/clone/pull 错误转换，
不代表完整命令执行或有界 SSH 清理。畸形帧应检查远端 Git 服务或代理。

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
该 config 命令要求当前目录已有 Libra 仓库；clone 创建仓库前请直接检查 SSH
配置与 agent。

从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚），自动化应同时
接受该 SSH discovery 失败的 `LBR-AUTH-002` 与旧 `LBR-NET-002`。

`ssh.strictHostKeyChecking` 保留既有 `ask`、`yes`、`accept-new`、`no` 设置。
有效政策按优先级解析：非空的 `LIBRA_SSH_STRICT_HOST_KEY_CHECKING` 环境变量、
local `ssh.strictHostKeyChecking`、global、system、默认 `ask`。由于 `clone`
起始于任何仓库之外，显式 global/system 政策会先于默认 `ask` 生效。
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


## Wave AC 补充说明（`CFP-08`、`CFP-12`、`CFP-15`、`CFP-16`）

- **本地 Libra 浅克隆与 `--revision`（`CFP-08`，关闭 `DEFER-CL-06`）**：本地 Libra 源现支持 `--depth`、`--unshallow` 与 `--revision <rev>`（含完整 OID `--revision`），正确持久化 `.libra/shallow` 边界，并在修订缺失时输出 `fatal: remote revision '<rev>' not found`。
- **`--single-branch [--branch] --mirror`（`CFP-12`）**：`--single-branch` 与 `--mirror`（无论是否搭配 `-b`/`--branch`）组合时仅镜像所选分支引用。
- **`clone -c remote.<name>.fetch=<refspec>`（`CFP-15`）**：通过 `-c` 传入的 `remote.<name>.fetch` 会在首次克隆拉取中生效并持久化到目标仓库配置。
- **分离 HEAD `--single-branch` 与空 `remote.<name>.fetch`（`CFP-16`）**：对分离 HEAD 源执行 `--single-branch` 克隆不再合成 `_detached/*` 引用；当 `remote.<name>.fetch` 为空时仅拉取 `HEAD`。
## Wave AE 补充说明（`CFP-10`、`CFP-11`）

- 支持通用重复 `--filter` 组合（`--filter=combine:...`）、输出 Git 兼容的 `GIT_TRACE` `pack-objects --filter=combine` 跟踪行，并接入网络传输的 `--filter` 协商（`CFP-10`）。
- 对齐 `sparse:oid=` 错误文案（如 `'main:no-such-name'`），并在 Git、Libra 与网络远端统一校验稀疏过滤器（`CFP-11`）。
## Wave AF 补充说明（`GIC-13`、`CFP-07`、`CFP-13`、`GAW-04`）

- **`--template=<dir>`（`GIC-13` / `#942`）**：将模板目录透传至目标仓库初始化（`TC-3565`）。
- **指针布局与 `--reference`（`CFP-07` / `#740`）**：移除 `pointer_layout_permits` 后，`clone --separate-git-dir` 仓库支持全部读写命令并持久化 `core.worktree`；`--reference` 与 `LocalClient::from_path` 支持 `gitdir:` 指针解析。
- **`--ref-storage-format`（`CFP-13` / `#750`）**：支持 `files`/`reftable`/`sqlite`/`redb`，为 `files`/`reftable` 持久化 `extensions.refstorage` 与 `core.repositoryformatversion=1`。
- **递归子模块克隆（`GAW-04` / `#552`）**：已落地 `--recurse-submodules[=<pathspec>]`/`--recursive`、`--shallow-submodules`/`--no-shallow-submodules`、`--remote-submodules`、`--also-filter-submodules`/`--no-also-filter-submodules` 与 `-j`/`--jobs <N>`，联动 [`libra submodule`](./submodule.md)。

## Wave AG 补充说明（`CFP-01`、`CFP-09`、`CFP-14`）

- **完整 `bundle-uri` 与线协议追踪（`CFP-01` / `#530`）**：跨 SQLite/Redb 持久化 `refs/bundles/*`，写入并消费 `fetch.bundleURI`/`fetch.bundleCreationToken`，支持有界流式 HTTP/HTTPS bundle URI、嵌套列表、SSRF 防护、protocol v2 服务端 `bundle-uri`（`transfer.bundleURI=true`）、thin/增量 bundle 及 `GIT_TRACE_PACKET`/`GIT_TRACE_PACKFILE`。
- **裸克隆分支映射与子模块过滤透传（`CFP-01` / `#530`）**：`clone --bare` 直接将远端 `refs/heads/*` 映射至本地 `refs/heads/*` 而不再生成 `refs/remotes/origin/*`（`DEFER-CLN-08`）；子模块克隆遵循 `--[no-]also-filter-submodules`、`clone.filterSubmodules` 与 `--reference-if-able` 子模块借用查找。
- **自定义 upload-pack（`CFP-09` / `#744`）**：本地与 SSH 传输均支持 `-u`/`--upload-pack <cmd>`，并持久化 `remote.<name>.uploadpack` 供后续 `fetch` 消费。
- **真实 `--reference` alternates 协商（`CFP-14` / `#751`）**：支持 `--reference`/`--reference-if-able` 与 `--no-local`、bare/non-bare、可重复去重（含 `-s`）、gitfile 指针解析、真实 fetch alternate 协商与 `--local --dissociate`。

## Wave AH 与 `R261209-02` 补充说明（`CSR2-01`、`CFP-17`、`#686`）

- **完整稀疏检出与部分克隆联动（`#551`、`#756`）**：`clone --sparse` 写出 `.libra/info/sparse-checkout`，与顶层 [`libra sparse-checkout`](sparse-checkout.md)、稀疏 `checkout`/`switch`/`reset`/`restore`、广义稀疏部分克隆 `merge`（`t6421#2/#3`）及 `lazy_fetch_objects` 中的 `GIT_TRACE2_PERF` `promisor`/`fetch_count` 计数完整互通。
- **服务端/本地 `uploadpackfilter.*` 策略与 `promisor.quiet`（`R261209-02` / `#686`）**：通过 `LocalClient` 进行的本地 `clone`/`fetch` 会读取源仓库的 `uploadpack.allowfilter`、`uploadpackfilter.allow`、`uploadpackfilter.<type>.allow`（覆盖 `blob:none`、`blob:limit`、`tree`、`object:type`、`sparse:oid`、`combine`）与 `uploadpackfilter.tree.maxDepth` 策略并严格拒绝被禁用或超深的过滤请求（仅在完全未配置策略键时保持兼容放行）；promisor 懒拉取过程读取严格级联 `promisor.quiet=true|false`（兼容 `-c promisor.quiet=...`）以控制是否抑制 `Receiving objects` 进度。
