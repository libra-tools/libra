[English](README.md) | 中文

![Libra](docs/image/libra-banner.png)

<div align="center">

# Libra — 面向 AI Agent 的 AI 原生扩展版本控制系统

**版本化整个软件创造生命周期，而非仅仅是代码。**

</div>

Libra 是 AI 原生版本控制系统，将兼容 Git 的代码历史与外部 AI 编程 Agent 捕获结合起来。它记录受支持 Agent 的会话、检查点元数据，并在会话内容可捕获时将脱敏快照存入 `refs/libra/traces`，让开发者可以查阅变更背景，并随仓库保存这些历史。

Libra 的对象格式和传输协议兼容 Git，可融入现有开发流程。捕获 hook 支持 Claude Code、Codex 和 OpenCode；这些工具负责运行编程 Agent，Libra 负责记录其工作。

<div align="center">

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/libra-tools/libra/actions/workflows/base.yml/badge.svg)](https://github.com/libra-tools/libra/actions/workflows/base.yml)
[![Discord](https://img.shields.io/badge/Discord-加入社区-%235865F2?logo=discord&logoColor=white)](https://discord.gg/MTbb5rDYsC)
[![X](https://img.shields.io/badge/X-%40git_mono_AI-%231DA1F2?logo=x&logoColor=white)](https://x.com/git_mono_AI)
[![文档](https://img.shields.io/badge/文档-docs.libra.tools-29B1FF)](https://docs.libra.tools)

</div>

---


> **coverage-v2 源码版本：** 下文 coverage-v2 说明对应 Libra 0.30.50 源码线及后续兼容版本，不宣告稳定版已发布；可用性以[官方发布](https://github.com/libra-tools/libra/releases)及 `libra --version` 为准。其它章节保留各自的版本要求；coverage-v2 不证明 native 来源，也不准入原生 reasoning artifact。

Libra 0.30.50 的 coverage-v2 采集会保留脱敏后的 OpenCode 可读
reasoning typed turn，普通 v1 字节保持不变。中断的旧动作先结算原回执，之后的新动作
可一次性重采 reasoning。如果已有 v2 历史的 Session 来源被拒绝，采集会停止；请使用
`libra agent doctor` 检查并新建 Session。native 证明字段仍需独立来源验证，详见
[采集命令文档](docs/commands/zh-CN/agent.md#coverage-v2-采集libra-03050)。


## 核心差异

| 能力 | 传统版本控制（Git） | Libra |
|-----------|----------------------|-------|
| **版本化内容** | 代码历史 | 代码历史 + 捕获的 Agent 检查点和脱敏会话记录 |
| **AI 协作** | 手动提交信息 | 外部 Agent 会话与检查点历史 |
| **知识复用** | 代码快照 | 可随仓库历史查阅的捕获上下文 |
| **安全** | 外部 GPG/SSH 配置 | 内置 Vault，每个仓库独立隔离密钥 |
| **Agent 集成** | 不适用 | Claude Code、Codex 和 OpenCode 捕获 hook |
| **自动化** | 外部 CI/CD | 仓库级 Cron 与 VCS 事件规则 |

---

## 快速开始

### 安装

```bash
# macOS（Apple Silicon）/ Linux（amd64、arm64，推荐；默认发布通道 stable，默认存储后端 SQLite）
# Intel macOS 无预编译二进制，请按下方源码构建说明编译。
# 安装器先验证 Ed25519 签名的 release manifest 及二进制 sha256/size 再安装；
# 信任模型见 docs/installation.zh-CN.md。
curl -fsSL https://download.libra.tools/install.sh | sh

# Beta 通道（同时编入 SQLite 与 Redb 双后端，新建仓库默认 Redb；强制 Ed25519 验签，绝不回退未验签路径，并持久化 upgrade.channel=beta）
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --channel beta
# 或通过环境变量：curl -fsSL https://download.libra.tools/install.sh | LIBRA_CHANNEL=beta sh

# Windows（PowerShell）— 默认 stable 或指定 beta
# irm https://download.libra.tools/install.ps1 | iex
# & ([scriptblock]::Create((irm https://download.libra.tools/install.ps1))) -Channel beta
# 或通过环境变量：$env:LIBRA_CHANNEL="beta"; irm https://download.libra.tools/install.ps1 | iex

# 跨通道切换（只改变更新通道，不会自动转换既有仓库的物理后端；降级目标须显式加 --allow-downgrade）
# libra upgrade --channel beta
# libra upgrade --channel stable

# Homebrew（macOS / Linux，追踪 stable / SQLite）
brew install libra-tools/libra/libra
```

<!-- verify-source-approval -->
**源码构建在独立核验通过前只是源码候选。** 公开分支、版本标签或源码压缩包只用于
定位*源码候选*，并不代表已批准安装。正式普通源码安装必须先从该版本的官方发行/安装
页面条目选定通道、平台、精确版本与放行记录号 `RELEASE_ID`，并在运行 Cargo 之前
使用独立获取的核验器完成核验：
`"$SOURCE_VERIFY" verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary`
（`SOURCE_VERIFY` 为经独立渠道核验的核验器绝对路径，`SOURCE` 为本仓库之外的独立
只读源码目录）。若核验失败、被暂停、被撤销或已过期，必须立即停止：不得改用其他或
“最新”标签，不得覆盖现有可用二进制，并保留先前可用版本。求助路径：参见
[docs/installation.zh-CN.md](docs/installation.zh-CN.md) 与
[官方发行页面](https://github.com/libra-tools/libra/releases)；反馈时请提供平台、
精确版本/提交及错误码。在某个版本尚未提供官方 `SOURCE_VERIFY` 核验器与已签名的
源码放行记录时，源码构建仍属于本地候选构建（不带官方安装标记，绝不自动升级）。

```bash
# 从源码编译（需要 Rust；默认 Cargo 特性只构建默认 SQLite 的 libra）。
# 必须先通过上方的 SOURCE_VERIFY 核验只读源码树 /path/to/verified-source（含 Cargo.lock 摘要），
# 然后 Cargo 才能启动；仅有 checkout 或标签仍是未批准的源码候选。
# 请在空的临时（scratch）目录中运行 Cargo，绝不要在源码树内部运行，以免未经验证的
# .cargo/config.toml 悄悄改变已核验的构建配方。
cd /path/to/empty-scratch-dir
CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --bin libra
```

构建产物为 `/path/to/external-target/release/libra`，可直接运行；也可在同一个空 scratch
目录中，将其安装到全新的专用 `CARGO_INSTALL_ROOT`：
`CARGO_TARGET_DIR=/path/to/external-target CARGO_INSTALL_ROOT=/path/to/fresh-empty-root cargo install --path /path/to/verified-source --locked --bin libra`
（二进制位于 `/path/to/fresh-empty-root/bin/libra`）。不要在 checkout 目录内执行裸
`cargo build`/`cargo install`：Cargo 的配置发现基于当前目录而非 `--manifest-path`，
未经验证的源码树中的 `.cargo/config.toml` 会静默改变实际构建内容。Cargo 默认特性
（`default = ["storage-sqlite", "gui"]`）使默认源码构建为 SQLite 默认后端，`libra --version`
恰好输出两行：`libra <version>` 与随后的一行 `channel: stable (default storage: sqlite)`。
若要从源码构建与 `beta` 发行配方一致、同时编入双后端且新仓默认 Redb 的二进制，请传入
`--no-default-features --features storage-sqlite,storage-redb,storage-queue,gui,keyring`。

脚本安装器还会创建可选短命令 `~/.libra/bin/lba -> libra`（相对 symlink）。
重复安装同一版本会修复缺失的 alias，不替换二进制。使用 `--no-alias` 或
`LIBRA_NO_ALIAS=1` 可关闭；已存在的用户自有 `lba` 绝不会被覆盖。详见
[安装器行为与选项](docs/installation.zh-CN.md)。

官方脚本安装器只交付 `libra`（以及可选的 `lba` 短命令），不安装 `libra-migrate`
（它不在四平台发行二进制矩阵中）。切换通道或升级不会转换既有仓库的物理后端。
如需将既有 Redb 仓库迁移到 SQLite（或反向迁移），不要依赖切换通道，也不要执行
不带 `--repo` 的裸 `libra-migrate --to ...`（它会向上搜索目录并误选仓库）：
必须使用经批准的核验迁移构建，显式指定仓库（`--repo`），先做 `--dry-run` 预检，
并准备独立的可用备份。

### 存储后端与发布通道

在当前 `v0.30.812` 过渡状态下，以下三个概念必须严格区分，不能混为一谈：

1. **物理仓库后端（`sqlite` 与 `redb`）** —— 仓库元数据实际存放的引擎：
   - SQLite 后端仓库把元数据存放在 `.libra/libra.db`（另有捕获存储）。纯
     `storage-sqlite` 构建、`stable` 发布通道，以及不带 `redb-default` 的双后端
     `stable-channel` 构建，新建仓库均默认使用 `sqlite`。
   - Redb 后端仓库使用 `.libra/redb/git.gen-00000001.redb`、
     `.libra/private/capture.gen-00000001.redb` 与 `.libra/storage-format.json`。
   - 只有两种配方会把**新仓库**默认设为 `redb`：双后端 `beta` 配方
     （`storage-sqlite,storage-redb,storage-queue`，编译时不启用 `stable-channel`），
     以及显式启用 `redb-default` 的任何构建。编入 `stable-channel` 但**不带**
     `redb-default` 的双后端构建，新仓库仍默认 `sqlite`，并报告
     `channel: stable (default storage: sqlite)`；同时仍接受 `--ref-storage-format=redb`，
     并在该构建的 Redb 运行时解锁生效后，对新仓库接受 `LIBRA_STORAGE_BACKEND=redb`。
   - 凡编译默认为 `redb` 的构建，新仓库仍可用 `LIBRA_STORAGE_BACKEND=sqlite` 覆盖；
     既有仓库始终按其已记录的权威后端打开，冲突的 `LIBRA_STORAGE_BACKEND` 会
     显式拒绝（`LBR-CLI-003`），不会强行覆盖或迁移仓库。
   - `vault.db`（加密的签名密钥与认证凭据）在**所有**后端下都经 `libvault` 使用
     SQLite；存在 `vault.db` 不代表仓库元数据引擎是 SQLite。
2. **构建 / 发布通道（`stable` 与 `beta`）** —— 你安装的发行配方与二进制能力
   （既不是 Git 引用格式，也不是自动迁移命令）：
   - `stable` 发行二进制以 `--no-default-features --features storage-sqlite,gui,keyring`
     构建（仅编入 SQLite；默认存储为 `sqlite`）。
   - `beta` 发行二进制以 `--no-default-features --features
     storage-sqlite,storage-redb,storage-queue,gui,keyring` 构建（同时编入两种
     引擎；新建仓库默认存储为 `redb`）。
   - 编入 `stable-channel`（因此报告 `stable`）但不带 `redb-default` 的双后端构建，
     新仓库仍默认 `sqlite`；只有 `redb-default` 或 `beta` 配方才会把新仓库默认值
     切换为 `redb`。
   - `LIBRA_STORAGE_BACKEND=sqlite`（或已编入的 `redb`）只对没有既有 manifest、
     `libra.db` 或 Redb 碎片的*新仓库*选择后端；在既有仓库上与权威后端冲突时会
     显式失败关闭（`LBR-CLI-003`），绝不静默切换引擎。
   - 后续的 SQLite 退役里程碑（在 `v0.30.812` / Wave 1 尚未生效）可能调整通道
     默认值；SQLite 在 Wave 1 **尚未移除**。
3. **逻辑引用存储格式** —— Git 引用格式兼容元数据（`extensions.refstorage`），
   不同于物理引擎。Libra 在两种后端下都把引用持久化在仓库数据库内；
   `--ref-storage-format` 接受 `files`、`reftable`、`sqlite` 或 `redb`。

检查当前二进制身份与默认值：

```bash
libra -V                      # 只输出：libra <version>
libra version                 # 与 -V 相同的身份行
libra --version               # 恰好输出两行：libra <version>，随后一行 channel: <stable|beta> (default storage: <sqlite|redb>)
# 例如 stable 发行版：libra 0.30.812 / channel: stable (default storage: sqlite)
# 例如 beta 发行版：  libra 0.30.812 / channel: beta (default storage: redb)
libra version --build-options # 身份行 + default-hash: sha1 + default-ref-storage-format: files
```

`beta` 发行配方（双引擎、不启用 `stable-channel`）输出 `channel: beta (default storage: redb)`。
不带 `redb-default` 的双后端 `stable-channel` 构建与纯 SQLite 的 stable 发行版一样输出
`channel: stable (default storage: sqlite)`；启用 `redb-default` 后通道名仍为 `stable`，
但默认存储变为 `redb`。`libra --version` 是你实际运行的二进制编译期默认值的权威来源。

`libra version --build-options` 输出的 `default-ref-storage-format: files` 是供
上游 Git `test-lib.sh` 探测的 Git 兼容逻辑引用格式默认值，**不是** SQLite 或
Redb 物理存储后端名称。查看编译后的通道/默认存储用 `libra --version`；确认
既有仓库的物理后端请查看 `.libra/storage-format.json`（或仓库 manifest）。

### 初始化你的第一个仓库

```bash
# 创建新的 Libra 仓库
libra init my-project
cd my-project

# 或从现有 Git 仓库转换
libra init --from-git-repository /path/to/existing/git/repo
```

### 使用 Agent 捕获

```bash
# 登记 OpenCode exporter 信任（请按实际安装位置调整目录）
libra agent rpc trust --dir "$HOME/.opencode/bin"
libra agent rpc trust opencode

# 安装当前仓库的捕获插件，然后检查安装状态
libra agent add opencode
libra agent list
libra agent doctor

# 在当前仓库中启动 OpenCode，完成一轮对话后退出
opencode

# 查看已捕获的会话和检查点
libra agent session list
libra agent checkpoint list
```

如果实际安装位置与上面的路径不同，请使用 OpenCode 可执行文件所在的目录。
安装插件后再启动 OpenCode；`--pure` / `OPENCODE_PURE=1` 会禁用捕获。

> 查看 [Agent 命令指南](docs/commands/zh-CN/agent.md)，了解支持的 Agent、提供商配置和会话管理。

---

## 核心特性

### 🧠 外部 Agent 捕获与 traces 历史

`libra agent` 记录受支持的外部编程 Agent 的会话和检查点。检查点元数据保存在本地索引中；会话内容可捕获时，脱敏快照作为仓库对象存储，可从 `refs/libra/traces` 到达。可用 `libra agent session`、`checkpoint` 和 `doctor` 查阅捕获状态，用 `libra agent push` 将 traces 推送到远端。

`libra review` 和 `libra investigate` 在隔离工作空间中调用受支持的外部 Agent CLI，执行只读审查与调查。`libra agent bridge --stdio` 通过 JSON-RPC 提供仓库级 DeepSeek Harness bridge。详见 [review](docs/commands/zh-CN/review.md)、[investigate](docs/commands/zh-CN/investigate.md) 和 [agent](docs/commands/zh-CN/agent.md) 指南。

原有 `libra code` UI/执行器和 `libra publish` 站点宿主已在 0.23.x 移除。外部 Agent 捕获使用 `libra agent`；仓库备份使用 `libra cloud`。

```
.libra/
├── libra.db              # SQLite 后端仓库：VCS 状态（Redb 仓库使用 redb/ 与 private/capture.gen-*.redb）
├── storage-format.json   # Redb 仓库存在：manifest / 后端权威记录
├── vault.db              # 加密的签名密钥与认证凭据（所有后端下均经 libvault 使用 SQLite）
├── objects/              # 对象存储（loose + pack，与 Git 兼容）
└── sessions/agent/       # 本地 Agent 捕获事件日志
```

### 🔄 Git 兼容基础

Libra 使用兼容 Git 的对象、索引和 pack 格式，支持与 GitHub、GitLab、Gitea 等服务器进行 Git 远程协作。命令和参数的支持程度各不相同；具体行为与限制见[兼容性矩阵](COMPATIBILITY.md)。

关键区别：Git 管理文件。Libra 管理**创造**。

### 🔐 Vault 安全

默认情况下，`libra init` 会创建仓库级加密密钥库并生成 **GPG 签名密钥**。**SSH 认证密钥**需另行运行 `libra config generate-ssh-key --remote origin` 生成。签名和认证密钥按仓库隔离，详见[配置指南](docs/commands/zh-CN/config.md)。

### 🛡️ 沙箱诊断

`libra sandbox status` 报告申请使用 Libra 内部沙箱的操作可用的后端与执行策略。外部编程 Agent 仍使用各自的执行与安全策略。

### ☁️ 分层云存储与备份

- **分层存储**：将大对象卸载到 S3/R2/RustFS，本地 LRU 缓存
- **云端备份**：将仓库对象、引用和已捕获的 Agent 历史同步到 Cloudflare D1 + R2
- **可移植**：在另一台机器上恢复已备份的仓库状态和捕获上下文

---

### 远端 Mega2 浏览器

`libra mega2 browser --server http://127.0.0.1:9000` 打开左侧目录树、右侧只读文件
内容的终端界面。Enter/右方向键展开目录，选中文件自动预览，Tab 切换左右焦点。
预览按代码/配置文件类型进行语法高亮，`--no-color` 可关闭颜色。
文本预览上限为 256 KiB，无需 clone 或本地仓库；脚本使用的 `--list`/`--json`
仍只返回一层目录。按键和限制见[浏览器指南](docs/commands/zh-CN/mega2.md)。
按 `a` 新建目录、`m` 移动文件或目录、`e` 重命名目录，或先按 `t` 再按 `a` 新建 tag；均无需 Shift。
名称和 tag 说明通过居中弹出框输入。移动使用独立的目标目录选择器：右方向键浏览、
第一个 Enter 选择目标、第二个 Enter 确认；Esc 返回或取消。

## 支持的外部 Agent

当前支持 **Claude Code**、**Codex** 和 **OpenCode** 捕获。运行 `libra agent list --schema-version 2 --json` 可查看安装状态和导入/导出能力。

当前 macOS 普通 OpenCode 捕获基线为官方 **OpenCode 2.0.29** 与 **Libra 0.30.49**。Session 目录过滤、受支持包管理器启动器中的原生可执行文件选择及 metadata-only 空导出警告需要 **Libra 0.30.50 或后续版本**。请按 [exporter 信任与捕获插件配置](docs/commands/zh-CN/agent.md)完成准备；`opencode --pure` 会禁用捕获。安全的普通检查点会丢弃不支持的 reasoning state 及其关联文本/时间，状态仍为 `Unproven` / `Partial`。含不支持 reasoning state 的历史导入仍返回 `LBR-AGENT-020`。该普通路径不准入原生 `signature`、`redactedData` 或 `reasoningEncryptedContent` artifact，也不证明完整 reasoning 覆盖；原生来源证明仍未通过。

> 查看 [Agent 命令指南](docs/commands/zh-CN/agent.md)，了解提供商配置、捕获边界和会话管理。

---

## 社区与资源

| 资源 | 链接 |
|----------|------|
| **官网** | [libra.tools](https://www.libra.tools) |
| **文档** | [docs.libra.tools](https://docs.libra.tools) |
| **Discord** | [加入社区](https://discord.gg/MTbb5rDYsC) |
| **X / Twitter** | [@git_mono_AI](https://x.com/git_mono_AI) |
---

## 贡献指南

我们欢迎来自开发者、AI 研究人员和所有热爱软件创造未来的人的贡献。在提交 Pull Request 之前，请确保你的代码通过我们的质量检查：

```bash
# 运行 clippy，所有警告视为错误
cargo clippy --all-targets --all-features -- -D warnings

# 检查代码格式（需要 nightly 工具链）
cargo +nightly fmt --all --check

# 如需要自动修复格式
cargo +nightly fmt --all

# 运行默认验收测试
cargo test --all
```

Windows 安装方法见 [Windows 安装说明](docs/installation.zh-CN.md#windows)。

详细贡献指南请参见 [贡献指南](docs/contributing.md)。

---

## 许可证

MIT 许可证 — 详情见 [LICENSE](LICENSE)。

Copyright (c) 2025-2026 Web3 Infrastructure Foundation.

Copyright (c) 2026 GitMono Limited.

---

<div align="center">

**[开始使用](https://docs.libra.tools/en/docs/getting-started) · [加入 Discord](https://discord.gg/MTbb5rDYsC) · [关注 X](https://x.com/git_mono_AI)**

</div>
