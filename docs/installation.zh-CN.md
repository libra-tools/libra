# 安装 Libra

## 脚本安装器

macOS/Linux 推荐安装方式：

```bash
curl -fsSL https://download.libra.tools/install.sh | sh
```

使用 `--channel <stable|beta>`（或 `LIBRA_CHANNEL`；两者同时设置时 `--channel`
优先）选择发布通道。Windows PowerShell 使用 `-Channel <stable|beta>`（或
`LIBRA_CHANNEL`；`-Channel` 优先），默认均为 `stable`：

```bash
# POSIX 安装器：签名 stable（默认）或签名 beta
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --channel stable
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --channel beta
# 等价环境变量形式：LIBRA_CHANNEL=beta
```

```powershell
# Windows PowerShell：显式指定通道（scriptblock 形式可传参）
& ([scriptblock]::Create((irm https://download.libra.tools/install.ps1))) -Channel beta
# 或：$env:LIBRA_CHANNEL="beta"
```

### 发布通道与存储后端

发布通道（`stable` 与 `beta`）描述的是二进制的**构建配方与签名发布 manifest**，
既不是 Git 引用存储格式，也不会自动迁移既有仓库。在当前 `v0.30.812` 过渡状态下：

| 通道 | 发行构建特性（`.github/workflows/release.yml`） | 编入的后端 | 新建仓库默认后端 | `libra --version` 第 2 行 |
|---|---|---|---|---|
| `stable`（默认） | `--no-default-features --features storage-sqlite,gui,keyring` | 仅 SQLite | `sqlite`（`.libra/libra.db`） | `channel: stable (default storage: sqlite)` |
| `beta` | `--no-default-features --features storage-sqlite,storage-redb,storage-queue,gui,keyring` | SQLite + Redb + queue | `redb`（`.libra/redb/git.gen-*.redb`、`.libra/storage-format.json`） | `channel: beta (default storage: redb)` |

- **每个通道各自独立的签名 manifest。** 两个通道都通过
  `https://download.libra.tools/libra/releases/<channel>/manifest-v1.json` 的
  Ed25519 签名 manifest 解析版本，使用内嵌公钥验签，并逐字节核对二进制
  `sha256` 与 `size`。
- **`beta` 绝不回退到未验签下载。** 在 `beta` 上，manifest 缺失、主机缺少 Ed25519
  验签工具（`install.sh` 需要支持 Ed25519 的 OpenSSL 及 sha256 工具）或签名不
  匹配都会直接中止安装。`LIBRA_ALLOW_FALLBACK=1` 仅是 `stable` 过渡态的显式选择，
  在 `beta` 上绝不生效。
- **`upgrade.channel` 持久化。** 从 `beta` 安装还会把 `upgrade.channel="beta"` 写入
  `{LIBRA_HOME}/upgrade/settings.json`（保留当前 `mode`），而 `stable` 不改变已有
  升级通道设置。`libra upgrade --channel beta` 或 `libra upgrade --channel stable`
  显式切换更新通道（目标版本较旧时需加 `--allow-downgrade`）。
- **物理后端与通道相互独立。** 既有仓库始终按其自身记录的权威后端
  （`storage-format.json` manifest 或既有 `libra.db`）打开，与切换通道无关。
  `LIBRA_STORAGE_BACKEND=sqlite` 或 `LIBRA_STORAGE_BACKEND=redb`（须已编入二进制）
  只对没有 manifest、`libra.db` 或 Redb 碎片的*新仓库*选择后端；在既有仓库上
  设置冲突值会显式失败关闭（`LBR-CLI-003`），而不是覆盖后端。切换通道或升级
  **不会**在 SQLite 与 Redb 之间迁移仓库；在当前过渡状态下 SQLite **尚未移除**。
  `vault.db` 在两种后端下均经 `libvault` 保持 SQLite。
- **哪些构建会把新仓库默认设为 Redb。** 只有双后端 `beta` 配方
  （`storage-sqlite,storage-redb,storage-queue`，编译时不启用 `stable-channel`）以及
  显式启用 `redb-default` 的构建，才会让*新仓库*默认使用 `redb`。编入
  `stable-channel` 但**不带** `redb-default` 的双后端构建，新仓库仍默认 SQLite，
  并输出 `channel: stable (default storage: sqlite)`；同时仍接受
  `--ref-storage-format=redb`，并在该构建的 Redb 运行时解锁生效后，对新仓库接受
  `LIBRA_STORAGE_BACKEND=redb`。仅编入 Redb 本身并不改变默认值。
- **实际交付文件。** 官方脚本安装只交付 `libra`（及可选的 `lba` symlink/shim），
  **不交付** `libra-migrate`（其 Cargo target 要求同时启用 `storage-sqlite` 与
  `storage-redb`，四平台发行矩阵不构建它）。不要执行不带显式 `--repo`、
  `--dry-run` 预检、独立备份和经批准迁移构建的裸 `libra-migrate --to sqlite` 或
  `libra-migrate --to redb`。

检查已安装二进制，并区分逻辑引用格式与物理后端：

```bash
libra --version               # 恰好输出两行：libra <version>，随后一行 channel: <stable|beta> (default storage: <sqlite|redb>)
# 例如 stable 发行版：libra 0.30.812 / channel: stable (default storage: sqlite)
# 例如 beta 发行版：  libra 0.30.812 / channel: beta (default storage: redb)
libra -V                      # 只输出 libra <version>
libra version --build-options # 输出 libra <version>、default-hash: sha1、default-ref-storage-format: files
```

不带 `redb-default` 的双后端 `stable-channel` 构建与纯 SQLite 的 stable 发行版一样输出
`channel: stable (default storage: sqlite)`；启用 `redb-default` 后通道名仍为 `stable`，
但默认存储变为 `redb`。请始终以你实际运行的二进制输出为准。

`libra version --build-options` 供 Git `test-lib.sh` 探测使用：其中的
`default-ref-storage-format: files` 声明的是 Git 兼容的**逻辑引用格式**默认值，
不是 Libra 的 SQLite 或 Redb 物理存储后端。Libra 在两种引擎下都把引用存入仓库
数据库；`init`/`clone` 的 `--ref-storage-format`（`files`、`reftable`、`sqlite`、
`redb`）与 `rev-parse --show-ref-storage-format` 属于该引用格式元数据范畴。

### 信任模型：签名 stable 通道

两个安装器的默认路径都通过 **Ed25519 签名的 stable manifest**
（`https://download.libra.tools/libra/releases/stable/manifest-v1.json`）解析版本：
先用内嵌于安装器的公钥验证 manifest 签名，再按签名内的 `sha256` 与 `size`
逐字节校验下载的二进制。任何验证失败都会中止安装且不落盘——被攻破的镜像
无法替换二进制。

以下三类路径**不经过**签名 manifest 验证，且全部显式：

- **`-v <version>` / `-Version`** —— 指定历史版本会绕过 stable 通道，安装器会打印告警；
- **自定义镜像**（`LIBRA_BASE_URL` / `-DownloadBaseUrl`）—— 同样告警；
- **过渡态** —— 签名链尚未启用（stable manifest 不存在）或主机无法验签
  （`install.sh` 需要支持 Ed25519 的 OpenSSL ≥ 1.1.1 及 sha256 工具；
  `install.ps1` 自带验签器）时，安装器停下并要求显式确认或
  `LIBRA_ALLOW_FALLBACK=1` 才回退到未验证的旧路径，绝不静默降级。

上述三类过渡例外**只适用于 `stable` 通道**；`beta` 通道始终拒绝未验签回退
（见[发布通道与存储后端](#发布通道与存储后端)）。

内嵌公钥**没有任何运行时覆盖入口**：已发布安装器的信任根无法被任何 flag
或环境变量改变。安装脚本本身经同一 CDN 分发，脚本整体被替换不在本检查
覆盖范围内——带外信任锚（公布脚本哈希）在 UP-01 设计稿中单独跟踪。

安装器把 `libra` 放到 `$LIBRA_HOME/bin`（默认 `~/.libra/bin`），写入 shell
环境文件，并创建可选的相对 symlink：

```text
~/.libra/bin/lba -> libra
```

两个名称执行同一个二进制。整个 Libra home 目录移动后，相对目标仍有效。

## Windows

```powershell
irm https://download.libra.tools/install.ps1 | iex
```

`install.ps1` 为**当前用户**安装（无需管理员权限）：把 `libra.exe` 放到
`%LOCALAPPDATA%\libra\bin`，将该目录加入用户 `PATH`，并在第一个可写的 shim
目录（`%LOCALAPPDATA%\Microsoft\WindowsApps`，否则 `%USERPROFILE%\.local\bin`）
写入 `libra.cmd` 与可选的 `lba.cmd` 简写。

Windows 上非特权安装无法使用 symlink，因此别名是 `.cmd` shim 而非符号链接；
其余安全契约与 POSIX 一致：

- 安装器写出的每个 shim 都带 `@rem libra-managed-shim` 标记。该标记既让重装
  幂等（识别自己写的 shim），也让它能识别**不是自己写的**文件。
- 没有该标记的既有 `lba.cmd`，以及任何既有的 `lba.exe`、`lba.bat`、`lba.ps1`，
  一律不覆盖——`lba` 足够短，可能属于别的工具，而 Windows 会优先解析这些扩展名。
- `-NoAlias`（或 `LIBRA_NO_ALIAS=1`）跳过该简写。要传递此开关，请保存并执行
  安装脚本，而非将它管道传给 `iex`：

  ```powershell
  irm https://download.libra.tools/install.ps1 -OutFile install.ps1
  .\install.ps1 -NoAlias
  ```

- 写入 shim 失败只告警，不会导致安装失败。

## Alias 安全性与幂等性

- 全新安装默认创建 `lba`。
- 重复运行已安装的同一版本时，会修复缺失 alias，不下载或替换 `libra`。
- 有效的 `lba -> libra` 或 `lba -> $LIBRA_INSTALL_DIR/libra` symlink 会被接受，
  并刷新为相对形式。
- 名为 `lba` 的普通文件、目录或指向其他目标的 symlink 属于用户，绝不覆盖。
  安装器会警告并继续。
- 平台或文件系统无法创建 symlink 时，`libra` 安装仍成功；警告后使用完整
  `libra` 命令。

安装器不会创建二进制副本、hard link、shell function 或 profile alias。`lba` 只是
`libra` 旁的可选文件系统 symlink。

## 关闭 alias

单次调用使用 flag：

```bash
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --no-alias
```

自动化安装可用环境变量：

```bash
curl -fsSL https://download.libra.tools/install.sh | LIBRA_NO_ALIAS=1 sh
```

opt-out 不会删除已有 alias，只阻止本次安装创建或刷新。如需删除已知属于
Libra 的 symlink，请显式执行：

```bash
test "$(readlink "$HOME/.libra/bin/lba" 2>/dev/null)" = libra &&
    rm "$HOME/.libra/bin/lba"
```

## 源码构建与官方批准二进制通道

在没有预编译二进制的平台（例如 Intel macOS，`x86_64-apple-darwin`，不在 Linux
amd64、Linux arm64、macOS arm64、Windows amd64 这四平台发行矩阵内）上，从源码
构建是必要的。但是公开分支、版本标签或源码压缩包只是**源码候选**：标签可见或
checkout 成功都不代表已获放行批准。源码构建绝不会产生官方安装标记，绝不启用
`libra upgrade` 自动升级，也不承诺附带 `lba` 别名或 `libra-migrate` 程序。

### 源码候选与已批准源码核验

正式普通源码安装遵循本计划的源码候选规则（禁止只有标签、无独立核验步骤的说明）：

1. **选定已批准发行记录。** 在该版本官方安装/发行页面的对应条目上选择通道、平台、
   精确版本与已批准放行记录号 `RELEASE_ID`（绝不盲目选择最新标签）。正式记录绑定
   仓库、通道、精确标签、版本、完整提交、平台、用途、源码清单摘要与 `Cargo.lock`
   摘要，并带有审批代次、有效期与撤销状态。候选推送和自行编译没有生产资格。
2. **从独立渠道获取 `SOURCE_VERIFY`。** 使用经独立可信渠道交付、经过独立核验的
   `SOURCE_VERIFY` 核验器二进制。绝不从候选源码树内部运行自带验证脚本来证明该
   候选树自身有效。
3. **先核验源码树，再运行 Cargo。** 把本次安装的源码放入仓库之外的独立只读目录
   `SOURCE`，执行：

   ```bash
   "$SOURCE_VERIFY" verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary
   ```

   Windows PowerShell 使用 `& "$SOURCE_VERIFY" verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary`。
   （仅当持有已批准独立迁移工具记录时改用 `--purpose migrate-tool`；该记录不授权
   普通 `libra` 安装。）核验器会自行获取当前名册与吊销状态，重算源码与锁文件
   摘要，拒绝时以非零状态退出。
4. **暂停、撤销与失败处理（立即停止）。** 若核验失败、非零退出、处于暂停、已过期
   或被撤销——或者标签已推送但尚无公开 GO——**不得启动 Cargo，也不得改用更新标签
   兜底**。保持源码树、`Cargo.lock` 与既有已安装二进制不变。让先前可用二进制继续
   留在 `PATH` 上，只按已核验流程处理暂停或回滚，并在取得新的、当期有效的放行
   记录与核验回执后才重试。若在构建之后、切换之前批准被撤销，同样不得切换到新二进制。
5. **只构建已核验输入，使用全新安装根。** 核验通过后，在独立于源码目录和 Cargo
   配置覆盖的干净构建目录中，基于固定树与锁文件构建：将已核验源码（步骤 3 的
   `SOURCE`）保持只读并放在 `/path/to/verified-source`，在空的临时（scratch）目录中运行 Cargo
   （绝不要在源码树内部运行——Cargo 从当前目录而非 `--manifest-path` 读取
   `.cargo/config.toml` 等配置），用 `--manifest-path` 与 `--locked` 把构建绑定到已核验的
   manifest，并用外部 `CARGO_TARGET_DIR` 承载全部构建输出，使已核验的源码树不被写入。
   将 `CARGO_INSTALL_ROOT` 设为全新的空目录，并先核对 `bin/libra`（或 `bin/libra.exe`），
   再修改调用方路径：

   ```bash
   cd /path/to/empty-scratch-dir

   # 默认源码特性：纯 SQLite 默认后端，通道为 "stable"
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --bin libra
   CARGO_TARGET_DIR=/path/to/external-target CARGO_INSTALL_ROOT="/path/to/fresh-empty-root" cargo install --path /path/to/verified-source --locked --bin libra

   # 可选：与 beta 通道一致的配方（双引擎，新仓默认 Redb）
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --no-default-features --features storage-sqlite,storage-redb,storage-queue,gui,keyring --bin libra

   # 可选：纯 Redb 构建（不含 storage-sqlite 特性）
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --no-default-features --features storage-redb,storage-queue,gui,keyring --bin libra
   ```

   通过 `"/path/to/fresh-empty-root/bin/libra" --version` 与
   `"/path/to/fresh-empty-root/bin/libra" version --build-options` 检查结果。
   若未设置 `CARGO_INSTALL_ROOT`，`cargo install` 会写入 Cargo 默认 bin 目录；
   因此务必核对你实际调用的二进制绝对路径。
6. **独立 `libra-migrate` 是单独目标。** 若明确需要从源码构建 `libra-migrate`
   （且已具备批准的工具用途），其 target 要求同时编入两种后端：

   ```bash
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release -p libra --no-default-features --features storage-sqlite,storage-redb,storage-queue --bin libra-migrate
   CARGO_TARGET_DIR=/path/to/external-target CARGO_INSTALL_ROOT="/path/to/another-fresh-root" cargo install --path /path/to/verified-source --locked --no-default-features --features storage-sqlite,storage-redb,storage-queue --bin libra-migrate
   ```

   自行构建的 `libra-migrate` 是没有维护签名的源码候选工具，不会获得任何特殊
   权限；不要把它与经批准的维护/恢复实物混为一谈。

**`SOURCE_VERIFY` 的当前 Wave 1 状态：** 独立核验器二进制与已签名源码放行名册
正由 `SQR-472` 和 `DEP-SQR-04` 在候选源码树之外交付。在某个版本尚未公布官方
`SOURCE_VERIFY` 与对应 `RELEASE_ID` 之前，任何 `git clone` 或标签构建都只能视为
未批准的本地候选构建，而非官方批准的源码安装。撤销查询或求助请使用该版本在
<https://libra.tools> 和 <https://github.com/libra-tools/libra/releases> 的官方
发行条目，并提供平台、精确版本、提交 SHA 与错误详情。

## 相关选项

| 选项 / 变量 | 效果 |
|-------------|------|
| `--channel <stable\|beta>` | 选择签名发布通道（默认 `stable`；`--channel` 优先于 `LIBRA_CHANNEL`） |
| `-Channel <stable\|beta>` | PowerShell 对应的 `--channel`（`-Channel` 优先于 `LIBRA_CHANNEL`） |
| `LIBRA_CHANNEL` | 发布通道环境变量（`stable` 或 `beta`） |
| `-v`, `--version <VERSION>` | 安装指定版本（指定历史版本会绕过默认通道 manifest 并打印告警） |
| `-d`, `--dir <PATH>` | 覆盖二进制目录 |
| `LIBRA_INSTALL_DIR` | 二进制目录的环境变量形式 |
| `--no-modify-path` | 写 env 文件，但不编辑 shell rc 文件 |
| `--no-alias` | 本次不创建或刷新 `lba` |
| `LIBRA_NO_ALIAS=1` | `lba` 的环境变量 opt-out |
| `LIBRA_ALLOW_FALLBACK` | 仅 `stable` 过渡态回退未验证旧路径的开关（`=1`）；**在 `beta` 上禁用/忽略** |

在 checkout 中运行 `sh install.sh --help` 可查看完整选项和环境变量列表。
