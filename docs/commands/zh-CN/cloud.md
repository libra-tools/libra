# `libra cloud`

云备份和恢复操作（D1/R2）。

## 概要

```
libra cloud sync [--force [--clear-self-managed-metadata-cache]] [--batch-size <N>]
libra cloud sync --managed --subject <SUBJECT_ID> (--display-name <NAME> | --repo-id <REPO_ID> --incarnation <N> [--base-generation <N>]) [--host <ORIGIN>] [--capture-mode atomic|lock] [--external-writes-stopped] [--atomic-source <DIR>] [--profile repository-v1|committed-files-v1] [--protocol-digest <SHA256>] [--policy-revision <REV>] [--profile-revision <REV>] [--chunk-size <BYTES>] [--resume-upload-id <UPLOAD_ID>] [--idempotency-key <UUID7>]
libra cloud sync --managed --abort-upload-id <UPLOAD_ID> [--host <ORIGIN>]
libra cloud restore [--repo-id <ID> | --name <NAME>] [--metadata-only]
libra cloud restore --managed [--host <ORIGIN>] (--list-subjects | --list-repos --subject <SUBJECT_ID> | --subject <SUBJECT_ID> --repo-id <REPO_ID> --incarnation <N> --target <NEW_DIR> | --activate-quarantined <REPO_DIR> --confirm-activate)
libra cloud status [--verbose]
libra cloud snapshot [--output <DIR>] [--capture-mode atomic|lock] [--external-writes-stopped] [--atomic-source <DIR>] [--profile repository-v1|committed-files-v1] [--chunk-size <BYTES>] [--repo <DIR>] [--verify-only]
libra cloud delete [--host <ORIGIN>] (--list-subjects | --list-deletable --subject <SUBJECT_ID> | --subject <SUBJECT_ID> --repo-id <REPO_ID> --incarnation <N> --expected-fencing-epoch <EPOCH> [--expected-generation <GEN>] --confirm-delete [--idempotency-key <KEY>])
```

## 说明

`libra cloud` 使用 Cloudflare D1（serverless SQLite）存储对象索引和元数据，并使用 Cloudflare R2（S3 兼容对象存储）存储 git 对象，从而提供备份和恢复能力。这支持将完整仓库备份到云端，并带有增量同步能力。

同步工作流通过本地 `object_index` 表中的 `is_synced` 标志跟踪已上传对象。默认同步只选择本地标志仍为未同步（`is_synced = 0`）的已索引对象，因此重复同步很高效。默认同步不与 D1 比对，所以把 `LIBRA_D1_DATABASE_ID` 指向新建或替换的 D1 数据库后，应运行 `libra cloud sync --force`：`--force` 会重新同步所有已索引的本地对象，也是 R2 bucket 侧数据丢失后的恢复路径。对象同步完成后，仓库元数据（references/branches）会序列化为 JSON 并上传到 R2，并通过内容哈希检查避免不必要上传。

克隆和抓取时，Libra 会为收到的 pack 中的对象建立索引。如果旧仓库存在索引缺口，`cloud status` 会将缺少索引记录的可达对象计入待同步数量。两种同步模式都会遍历所有待备份引用的历史，包括远程跟踪分支和标签，先补齐可达对象的索引，再选择要上传的对象。已有记录的语义类型和同步标志会保留。如果本地缺少可达对象，例如浅克隆边界之外的父提交或部分克隆中尚未下载的 blob，请先抓取完整历史或下载缺失对象，再运行同步。

每个仓库由 UUID（`libra.repoid` 配置键）标识，并可选一个人类可读项目名（`cloud.name` 配置键或目录名）。项目名注册在 D1 `repositories` 表中，用于恢复时查找。

恢复可以用 UUID（`--repo-id`）或项目名（`--name`）定位仓库。它会从 D1 下载对象索引，可选地从 R2 下载对象，恢复元数据（references），并从 HEAD 填充工作目录。

可选的 `agent.commit_trailer=true` 提交关联另有仓库本地 catalog；使用
`--no-agent-trailer` 时，还会写入本地 `.libra/agent-commit-links.v1` 恢复日志。
现有 cloud refs metadata 和 D1 capture graph 均不备份提交关联表或该日志。
因此 cloud restore 成功不代表无 trailer 的 agent 关联已恢复；空关联表也
不能证明原本没有关联。可达提交的 trailer 可作为后续重建线索，
仍须重新核验仓库及会话作用域。

### 对象格式（B3-09 / B3-14）

`cloud sync` 在凭据、D1 或 R2 之前读取本地 `agent_session.agent_kind`。不在当前采集允许名单里的种类（`claude_code`、`cursor`、`codex`、`gemini`、`opencode`、`copilot`、`factory_ai`、`grok`），包括已经可以本地采集的 `hermes`，会以 `LBR-CONFLICT-002`（退出码 128）停止。`--force`、`--json` 和 `--progress=json` 都不能绕过，也不会打印同步成功。允许的种类仍走原来的同步顺序。允许名单与构建 D1 `agent_kind` CHECK 的是同一份列表，所以一个种类恰在当前 D1 表接受时才放行，云镜像尚未支持的后续种类同样被拒绝。拒绝附带两条提示：仓库中存在这类仅本地的采集会话时，`cloud sync` 会持续拒绝，直到后续 Libra 版本为该种类提供完整云支持；在此之前，请用你自己选择的外部备份工具备份整个仓库（包括 `.libra` 目录）。停用 hook 或删除采集会话都不是受支持的绕过方式。

D1 初始化之后、第一次远端写入之前，`cloud sync` 用只读的 `sqlite_master` 查询读取已有 D1 `agent_session` 与 `agent_capture_session_v2` 表的 `agent_kind` CHECK。D1 表从不重建，所以在支持 `grok` 之前建立的表仍只列原来的七种。即使仓库没有本地采集会话，每次同步也都会探测。已有表不接受某个本地种类，或 CHECK 无法读取（`agent_kind` 约束不是唯一一组带引号种类的 `agent_kind IN (...)` 列表，或 schema 查询失败）时，同步在上传任何内容之前以 `LBR-CONFLICT-002` 停止。提示给出唯一的恢复方式：新建 D1 数据库，把 `LIBRA_D1_DATABASE_ID` 指向它，再运行 `libra cloud sync --force` 全量回填（默认同步只上传尚未标记为已同步的对象）。不存在的表会按当前 DDL 创建，不会被拒绝。

紧接该探测、仍在任何远端写入之前，`cloud sync` 以短的本地读取确定边界与项目名，再对 refs 与对象逐页短读（不会长时间阻塞其它本地写入），把本次要上传的对象身份、refs、已配置的 `cloud.name` 与 agent-capture catalog 冻结到 `.libra/cloud-sync/snapshots/<run>` 下的私有快照 spool。之后的上传、metadata JSON、在 D1 登记的项目名与 `is_synced` 标记只来自该 spool，因此快照完成之后新写入的对象、ref 或 `cloud.name` 修改留待下一次同步。refs 按上传顺序逐页写入 spool，metadata JSON 从该文件按有界分块计算哈希并上传（超过 8 MiB 时为分段上传），因此 ref 再多也无需全部驻留内存；上传的字节与记录的 `cloud.metadata_hash` 与此前相同。上传读取的字节在生效前会与冻结的长度和哈希核对，记录的 `cloud.metadata_hash` 在上传前清除、上传成功后才写入，因此它不会描述与实际上传不同的内容（写入失败时同步会报告，下一次同步会重新上传 metadata）。失败的分段上传会被中止（中止失败时与原错误一并报告），被取消的分段上传会在后台尽力中止（该中止失败时会给出命名该对象的警告：stderr，或 `--progress=json` 下的 `cloud_sync.metadata.warning` 事件）；同步在分段上传中途被强制终止或断开时，已上传的分段仍可能留在存储桶中，因此接收超过 8 MiB metadata 的存储桶需要配置中止未完成分段上传的生命周期规则。若其它 Libra 命令在取快照期间向仓库数据库提交了修改，快照会重新取（至多三次），这些修改因而可能被包含；若数据库持续变化，同步会在发送任何内容之前停止，重新运行即可。对象只有在上传与本地状态更新都成功后才标记为已同步，否则计为失败并在下次重试。每次同步都新建 run 目录，权限仅限所有者（目录 0700、文件 0600），并带 `owner.json` 标记；本次运行结束时无论成功或失败都会删除。`.libra`、`.libra/cloud-sync` 或其 `snapshots` 目录任一为符号链接、解析到 `.libra` 之外、属于其他用户或可被组/他人写入时，`cloud sync` 拒绝使用（可用 `chmod go-w` 修正）。在 Windows 上，`.libra` 与 spool 目录必须带只授予你与 SYSTEM 的受保护访问列表；继承上级权限的 `.libra` 会被拒绝，并给出把它设为私有的 `icacls` 命令。run 目录无法删除时同步成败不变：成功的同步以警告给出该目录（`--json` 下在 `data.warnings`），失败的同步把同一说明加入其错误。该目录含本次运行的对象身份（id、类型、大小、仓库 id、时间戳）、refs、项目名、owner 标记（pid、主机、开机标识）与冻结的 agent-capture catalog（`catalog.json`：session、checkpoint、prune 与 import tombstone、traces head、subagent claim、revision 与 link、旧版 Claude 镜像行）；关于留在磁盘上且 cloud sync 能安全检查的 run 目录，每条警告或错误都会列出其中实际存在的文件及各自内容（不仅归你所有的残留报告为未检查，不列出文件）。该目录从不复用，可手动删除。每次同步开始时会检查早期同步留下的 run 目录（崩溃或进程被强杀所致）：只有 owner 标记能证明该次运行的进程已退出——由本机、本次开机、（Linux 上）同一 PID 命名空间的 `libra cloud sync` 写入，且该进程已不存在——时才删除。其它残留——标记缺失或无法读取、其它主机、其它开机、进程仍在运行，以及 Windows 上的所有残留（Windows 上无法证明 owner 已退出）——都会保留并在同样的位置连同原因报告；确认那次运行已停止后可手动删除。清理只读取 owner 标记，从不跟随符号链接，也不检查不是仅归你所有的目录或标记（改为报告为未检查）。Windows 上 owner 标记中的计算机名取自操作系统，`icacls` 修复命令以安全标识符（`*S-1-5-…`）指定你的账户。spool 无法写入（例如磁盘已满）时，同步在向 D1 或 R2 发送任何内容之前停止。

备份会把仓库的 `core.objectformat` 写入 D1 `repositories.object_format`（并标记 `object_index` 行）。恢复只以该元数据作为 sha1/sha256/blake3 权威，绝不根据 `o_id` 长度猜测。缺少元数据且存在任意 64-hex 对象 id 的快照会以 `LBR-REPO-002`（退出码 128）fail-closed，并提示在源仓重跑 `libra cloud sync`；无元数据且全部为 40-hex 的旧快照仍按 sha1 兼容。早于 REL-B3-02 的客户端不得通过宽度猜测恢复带元数据的新备份。

### 本地 object-index 持久性与后台 drain 诊断

`object_index` 记账与持久修复标记（`.libra/object-index-repair/`）是本地 durability 机制，与是否配置 cloud 备份无关。当命令收尾阶段的后台 object-index drain 失败或超时时：

- 若仓库**未配置 cloud**（7 个必需的 D1/R2 键均未设置），Libra 仍照常写入本地修复标记供下条命令重试，仅发出一条 `tracing::warn!`（记录失败对象数与是否超时），**不再**向 stderr 打印云后果提示，也不会导致 `--exit-code-on-warning` 返回退出码 9。
- 若仓库**已配置**或**部分配置** cloud（或只读探针返回 `Unknown` 按 fail-open 处理），Libra 保留原 post-envelope stderr 告警（说明 `libra cloud sync` 在修复成功前会 fail-closed），`--exit-code-on-warning` 仍返回退出码 9。
- 当后续仓库命令的**预检修复标记回放**失败或仍有剩余标记时，Libra 仍无条件发出不含 cloud 字样的本地 `object-index` 持久性告警（说明下一条仓库命令会重试）；由于这是尚未记账的真实本地信号，`--exit-code-on-warning` 在任何 cloud 配置状态下均仍返回退出码 9。

#### object-index 重试睡眠预算（`LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS`）

单条 object-index 记账与批量 marker 回放共用按顶层调用隔离的墙钟退避睡眠预算，取代早期的固定 12 次退避：

- **诊断环境变量：** `LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS`（默认 `2000` ms，clamp 到 `0..=60000`）。设为 `0` 可关闭退避睡眠；非法/非数字值回落默认 `2000` ms 并记录一次 `tracing::warn!`。
- **按调用共享：** 单次 CLI 调用内入队或回放的所有对象共用同一 deadline，退避为 `min(50 ms * 2^(n-1), 400 ms)` 加 ≤25% 抖动且不超过剩余预算。
- **预算耗尽不是数据丢失：** 睡眠预算耗尽后，剩余对象各自执行一次无退避尝试（仍受既有 200 ms 锁超时约束），放弃时输出一次含 `attempts`、`elapsed_ms`、`budget_ms` 与失败计数的 `tracing::warn!`，并保留本地修复标记供下一条仓库命令自动回放。

## 全局配置 Schema 保护

配置 schema 兼容性按角色判定。`libra cloud` 在信任配置前，以只读方式检查 GlobalConfig 与 SystemConfig 元数据。真正的配置 future schema，或未注册／名称不匹配的迁移 receipt，在命令需要该作用域时以 `LBR-CONFIG-001` fail-closed。当前 manifest 已知的 Repository-only receipt（包括 `2026090801`）不会使配置库被误判为 future，受支持的配置值仍可读取。本 build 能识别 configuration-owned legacy-reader barrier；详见[配置兼容性](config.md#配置-schema-兼容性)。

全局路径为 `LIBRA_CONFIG_GLOBAL_DB` 或 XDG 配置目录（`$XDG_CONFIG_HOME/libra/config.db`，默认 `<home>/.config/libra/config.db`），在自动迁移前回退到 legacy `<home>/.libra/config.db`；系统路径为 `LIBRA_CONFIG_SYSTEM_DB` 或 `/etc/libra/config.db`。完整的进程环境／repo-local 存储设置可以证明无需 GlobalConfig（`cloud` 还须满足 D1 设置），但不能证明无需 SystemConfig 默认值。诊断只说明受影响的 scope、ledger 与版本，不输出配置值或未信任 receipt 名称。

本阶段对未知／不支持的状态只有升级路径，不执行自动修复。安装兼容的较新 Libra：
`curl --proto '=https' --tlsv1.2 -sSf https://download.libra.tools/install.sh | sh`。
禁止手工删除或修改 SQLite receipt。仅在明确需要本地对象访问时使用 `--offline` 或 `LIBRA_READ_POLICY=offline|local`；这些模式会告警，并不授权远端同步。

## 选项

### 子命令：`sync`

将本地仓库同步到云端。把对象上传到 R2，并把索引写入 D1。

| 标志 | 说明 |
|------|------|
| `--force` | 同步所有已索引的本地对象，不考虑本地/D1 同步状态。适用于有意重新 upsert 每个对象，或在 R2 bucket 侧数据丢失后恢复。 |
| `--batch-size <N>` | 每批处理的对象数。默认：`50`。必须至少为 1。较小批次会产生更频繁的进度输出；较大批次会减少开销。 |
| `--clear-self-managed-metadata-cache` | 清除本地 `cloud.metadata_hash` 缓存，使未变更的 refs 重新上传到新的自托管 R2 存储桶。必须搭配 `--force`（缺失时立即以 `LBR-CLI-002` 拒绝），不得与 `--managed` 混用，且仅在全部自托管预检通过后修改本地配置。 |

```bash
# 增量修复同步
libra cloud sync

# 强制重新同步全部内容
libra cloud sync --force

# 使用较小批次获得更详细进度
libra cloud sync --batch-size 10
```

### 子命令：`restore`

从云端恢复仓库。下载 D1 中的对象索引、R2 中的对象，并恢复元数据和工作目录。

| 标志 | 说明 |
|------|------|
| `--repo-id <ID>` | 要恢复的仓库 UUID。与 `--name` 互斥。`--repo-id` 和 `--name` 必须提供一个。 |
| `--name <NAME>` | 要恢复的人类可读项目名。在 D1 `repositories` 表中查找。与 `--repo-id` 互斥。 |
| `--metadata-only` | 只把对象索引恢复到本地数据库。不从 R2 下载对象，也不恢复工作目录。适合在完整恢复前检查仓库包含什么。 |

```bash
# 按仓库 ID 恢复
libra cloud restore --repo-id a1b2c3d4-e5f6-7890-abcd-ef1234567890

# 按项目名恢复
libra cloud restore --name my-project

# 只恢复元数据（对象索引）
libra cloud restore --name my-project --metadata-only
```

### 子命令：`status`

显示当前仓库的云同步状态。

| 标志 | 说明 |
|------|------|
| `--verbose` | 显示单个未同步对象的详情（最多 20 个）。 |

```bash
# 显示同步状态摘要
libra cloud status

# 显示带未同步对象列表的详细状态
libra cloud status --verbose
```

## 常用命令

```bash
# 首次同步到云端
libra cloud sync

# 检查同步进度
libra cloud status

# 显示待处理对象的详细状态
libra cloud status --verbose

# 失败后强制重新同步
libra cloud sync --force

# 在新目录中按名称恢复仓库
libra init
libra cloud restore --name my-project

# 不下载对象，预览会恢复什么
libra cloud restore --name my-project --metadata-only
```

## 人工输出

**`cloud sync`**（有对象需要同步）：

```text
Starting cloud sync...
Found 42 objects to sync.
Progress: 42/42 synced, 0 failed
Objects: 42 synced, 0 failed
Syncing metadata...
Metadata synced (3 references).
Syncing agent capture catalog to D1...
Agent capture sync: 2 sessions (0 failed), 6 checkpoints (0 failed), 3 subagent companion rows (0 failed).
Sync complete.
```

**`cloud sync`**（没有需要同步的对象）：

```text
Starting cloud sync...
No objects to sync.
Syncing metadata...
Metadata unchanged, skipping upload.
Syncing agent capture catalog to D1...
Agent capture sync: 0 sessions (0 failed), 0 checkpoints (0 failed), 0 subagent companion rows (0 failed).
Sync complete.
```

**`cloud restore`**：

```text
Starting restore for repo: a1b2c3d4-e5f6-7890-abcd-ef1234567890
Found 42 objects in cloud for repo.
Restored 42 object indexes to local database.
Restore complete: 38 downloaded, 4 skipped (already exist), 0 failed
Restoring metadata...
Metadata restored.
Restoring working directory to HEAD (abc1234)
Successfully restored working directory files.
```

**`cloud restore --metadata-only`**：

```text
Starting restore for repo: a1b2c3d4-e5f6-7890-abcd-ef1234567890
Found 42 objects in cloud for repo.
Restored 42 object indexes to local database.
Metadata-only restore complete.
```

**`cloud status`**：

```text
Cloud Sync Status:
  Repo ID:       a1b2c3d4-e5f6-7890-abcd-ef1234567890
  Total objects: 42
  Synced:        40 (95%)
  Pending:       2

By object type:
  blob: 30/32 synced
  tree: 8/8 synced
  commit: 2/2 synced
```

**`cloud status --verbose`**：

```text
Cloud Sync Status:
  Repo ID:       a1b2c3d4-e5f6-7890-abcd-ef1234567890
  Total objects: 42
  Synced:        40 (95%)
  Pending:       2

By object type:
  blob: 30/32 synced
  tree: 8/8 synced
  commit: 2/2 synced

Unsynced objects:
  abc123def456... (blob, 1024 bytes)
  789012abc345... (blob, 512 bytes)
```

## 结构化输出

`cloud status` 和 `cloud sync` 支持 `--json` 与 `--machine`。
`--json` 输出命令信封，`--machine` 以单行 NDJSON 输出相同信封。

```json
{
  "ok": true,
  "command": "cloud.status",
  "data": {
    "repo_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "total_objects": 42,
    "synced": 40,
    "pending": 2,
    "synced_percent": 95,
    "by_type": [
      {
        "object_type": "blob",
        "total": 32,
        "synced": 30,
        "pending": 2
      }
    ]
  }
}
```

设置 `--verbose` 时，status payload 还会包含最多 20 个 `unsynced_objects` 条目，每个条目带 `oid`、`object_type` 和 `size`。

成功同步时，`cloud sync --json` / `--machine` 输出 `cloud.sync`：

```json
{
  "ok": true,
  "command": "cloud.sync",
  "data": {
    "repo_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "project_name": "my-project",
    "total_unsynced": 42,
    "synced_count": 42,
    "failed_count": 0,
    "metadata": {
      "status": "synced",
      "references": 3
    },
    "agent_capture": {
      "status": "completed",
      "sessions_synced": 2,
      "sessions_failed": 0,
      "checkpoints_synced": 6,
      "checkpoints_failed": 0
    }
  }
}
```

`data.warnings`（字符串数组）只在本次运行有需要报告的事项时出现：本次无法删除的快照 spool 目录，以及早期同步留下而被保留（无法证明 owner 已退出）、未检查（非仅归你所有或为链接）或无法删除的每个 run 目录。

成功恢复时，`cloud restore --json` / `--machine` 输出 `cloud.restore`：

```json
{
  "ok": true,
  "command": "cloud.restore",
  "data": {
    "repo_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "metadata_only": false,
    "total_objects": 42,
    "indexes_restored": 42,
    "object_restore": {
      "downloaded": 30,
      "skipped": 12,
      "failed": 0
    },
    "metadata": {
      "status": "restored"
    },
    "agent_capture": {
      "status": "restored"
    }
  }
}
```

对于 `cloud restore --metadata-only`，payload 保留 `metadata_only: true`，并省略 `object_restore`。

`cloud sync --progress=json` 向 stderr 输出 NDJSON 进度事件（stdout 上没有旧的人类进度文本）。缺少云备份配置时，`cloud sync` 会先以 `LBR-CLOUD-001` 失败，不再在失败前打印 `Starting cloud sync...`（人类模式 stdout）或向 stderr 发出 `{"event":"cloud_sync.start"}` 事件。事件名覆盖对象、元数据和 agent-capture 阶段，例如：

```json
{"event":"cloud_sync.start"}
{"event":"cloud_sync.objects.total","total":42}
{"event":"cloud_sync.objects.progress","synced":42,"total":42,"failed":0}
{"event":"cloud_sync.objects.finished","synced":42,"failed":0}
{"event":"cloud_sync.metadata.synced","references":3}
{"event":"cloud_sync.agent_capture.finished","sessions_synced":2,"sessions_failed":0,"checkpoints_synced":6,"checkpoints_failed":0,"subagent_rows_synced":3,"subagent_rows_failed":0}
{"event":"cloud_sync.complete"}
```

只有 `cloud_sync.complete`（以及人类可读输出最后的 `Sync complete.` 一行）表示同步成功，且只在对象、metadata 与 agent capture 目录镜像全部成功之后出现；任何环节失败的同步都不会输出两者，各阶段事件以 `finished` 加计数表示阶段结束。早期版本发出 `cloud_sync.objects.complete` 与 `cloud_sync.agent_capture.complete`，并在对象阶段结束、metadata 与目录镜像运行之前打印 `Sync complete: N synced, M failed`。

agent-capture 行失败时输出
`{"event":"cloud_sync.agent_capture.warning","error":"agent-capture catalog sync failed; inspect the local capture catalog and retry `libra cloud sync`"}`：
消息固定，不含 session/checkpoint id，也不含远端 D1 文本（旧版本按 id 输出的
`cloud_sync.agent_capture.session_warning` / `checkpoint_warning` 事件会回显这些内容）。
其它 agent-capture 失败同样只输出一个这样的事件，其 `error` 为该失败固定、不含内容的原因——
例如带 D1 code 与连通性补救提示的 D1 请求失败，或被拒绝的具体本地 catalog 形态。
每次 agent-capture 失败最终都以携带同一原因的 `LBR-CONFLICT-002` 错误
`agent capture mirror failed: <reason>` 结束。

完成计数只包含本次增量同步实际发送的行；subagent companion 计数覆盖耐久 source claim、
append-only source revision 与 boundary/content link 行。agent catalog 在任何远端写入之前与同步快照的其余部分一起冻结：
其各行（session、checkpoint、prune 与 import tombstone、traces head、subagent claim、revision 与 link、旧版 Claude 镜像行）
在快照自己的连接上逐页以独立短语句读取，与对象身份、refs 和项目名处于同一数据库未变的窗口内，并以云端投影的形式（云端从不
接收的字段不写入）写入 run 目录中仅 owner 可访问的 `catalog.json`。读取期间若有其它 writer 提交，快照会重新获取；语句之间不持有任何锁，因此不会阻塞 hook/import 提交；
尚未提交事务的 writer 不会出现在快照中。冻结的 catalog 只有在对象上传之后对当前库的全部复核都通过时才发布：整个仓库不得有任何
未同步对象（快照之后新增而尚未上传的对象同样拒绝发布）、catalog 形态、自 traces head 的 checkpoint 可达与耐久、所需对象均在
已完成的上传代内、恢复行预算与远端对象复核，最后在第一次远端 catalog 变更之前，于一个数据库未变的窗口内（不跨页持锁）
重读当前 catalog，须与冻结副本完全一致，随后再次执行未同步对象检查。因此快照之后被擦除的 session、新写入的 tombstone
或任何改动过的 catalog 行都会使发布被拒绝并提示重试，较早的快照不会让已擦除或已撤权的数据复活；拒绝时不写任何远端 catalog 行。普通路径的 capture 阶段只查询 checkpoint 可达 OID 的 object-index
行，因此无关的大型仓库对象历史不会消耗 100,000 行 capture 安全上限。远端按有界分页读取，只把缺失或严格更新的代际用有界多行请求
发送。session、checkpoint、可变 claim 与 link 的先后关系使用事务内递增的显式 sync revision，而不是墙钟时间。这些计数器只在各 clone 内单调，因此 Libra 还会记录最近一次成功 sync 或 restore 对应的精确远端 completed generation；已有可变行只有在该 generation 确实是本地已知祖先时才能前进，否则 sync 会 fail-closed 并要求先 restore。进入 `publishing` 的转换也会对同一 generation 执行 compare-and-swap。checkpoint 在 prune 重写 retained traces/tree，或已验证的 doctor repair 修正 tree/metadata/traces OID 时推进代次；其它 immutable 字段必须一致，因此旧 clone 不能写回修复前的行。
全部远端冲突和对象耐久性预检通过后、第一次远端 capture-catalog mutation 前，才会把 generation manifest 标成
`publishing`；活跃 writer 保留 fence，若进程崩溃，则服务端时间戳的五分钟发布租约到期后，后续 sync 可原子接管。每个 batch 都受唯一 writer
token fence，完整 companion 图重新读取并验证后才会标成 `complete`。因此中断的发布可由
下一次 sync 安全续传或接管。manifest 同时绑定 fenced traces head、object-index catalog
generation 与 **checkpoint 可达 object-index 投影**的 canonical digest/count；capture 阶段既不下载也不计数无关的大型 Git 历史，只用有界批次
查询所需 OID，并以固定的 32 对象并发页在完成前重算 R2 payload 的内容 hash；缺失或损坏的 payload 会由已验证的本地对象
覆盖并回读，之后 manifest 才可完成。不可变 revision 冲突、同代 checkpoint/claim/link 分歧均
fail-closed；revision 与 link 依赖先发布，单调 claim high-water 最后发布。每个 D1 请求
有 30 秒 timeout，整个 agent-capture 阶段有 120 秒 deadline。任意 mirror 失败都会让
`cloud sync` 非零退出，machine 输出也不会先发一个成功 envelope。

从旧版本升级的仓库可继续 sync 与 restore。sync 镜像或 restore 写入的每个 session 行都会省略
legacy（未版本化或 V1）import-ownership 字段，其它 session metadata 保持不变；旧版本已镜像的行
保持原样且仍可 restore。远端 catalog 尚未持有的 legacy V1 `source/sha256/...` subagent claim 与
revision，连同其 content checkpoint 的关联 link，只保留在本地，因为其未加钥的 source digest
不得写入新的 cloud catalog 行；这些 checkpoint 本身仍会镜像，restore 所需的不可变 checkpoint
metadata blob 仍携带该 digest。只要存在此类证据，每次成功 sync 还会输出
一个固定 warning
`{"event":"cloud_sync.agent_capture.warning","error":"legacy V1 subagent evidence keyed by an unkeyed source digest stays local-only and was not mirrored; its checkpoints and all other agent-capture rows were synced"}`，
退出码仍为 0。

普通 `agent clean` checkpoint retention 会在 ref/catalog 重写的同一本地事务写入耐久 prune
tombstone。cloud sync 先发布该 fence，再按 current claim、revision、link、checkpoint 的可续传
顺序删除；每个中断边界仍是合法 publishing 状态，回退后的本地 claim 会由后续单调 claim batch
重建。D1
拒绝随后对已 tombstone identity 的 checkpoint 写入，因此旧 clone 无法复活它。session erase
刻意不创建这种普通 prune fence。restore 会在下载任何对象或应用通用 refs metadata **之前**，
用一个稳定的 completed 远端代次检查本地普通 prune tombstone；验证 capture 所有权期间，通用
metadata 会暂缓 `traces` ref。completed generation 会安装其 fenced ref；若 generation 与 capture
行都不存在，则应用暂缓的 legacy metadata ref，保证 pre-manifest traces 仍可达。存在无 manifest
的 capture 行时会要求先用当前版本 sync，不会在冲突所有权之间猜测。若上一份 completed 远端代次仍包含其中的 checkpoint，restore 会拒绝并提示
先运行 cloud sync，而不会复活该 checkpoint 的对象、ref、catalog 或 companion 行。若 D1 是因为 session erase
而保留一个本地不存在且无 fence 的 checkpoint，
sync 会在启动新 capture generation 前失败，并保留上一份 completed 远端快照；这与已记录的
跨设备 erase deferred 语义一致。

sync 会拒绝发布 restore 无法读取的 generation：session、checkpoint、prune tombstone、claim、revision、link 与 fenced object-index 投影共享同一个
100,000 行聚合安全预算；restore 对其消费的行采用同样的聚合上限。capture 范围的完整 object-index 读取采用 keyset 分页，并在前后核对由
trigger 维护的 catalog generation。普通全仓库 object restore 仍采用分页，但不受 capture catalog
的 100,000 行上限约束。超过共享 capture 上限会给出可操作错误，而不会把无界远端输入留在内存。
分页期间发生 insert/update/delete 会使本次读取失效并最多重试三次，避免边界行重复或遗漏。
一次性 v2 adoption 会先清理旧 best-effort mirror 留下的无 session checkpoint orphan，再执行
严格依赖校验；当前本地的 session/checkpoint 对随后可一致发布。

restore 会在全部有界分页前后读取同一个 completed manifest（代际变化时最多重试三次），
先预检完整 companion 代际，再在一个本地 SQLite transaction 内依次应用
session、checkpoint、skeleton claim、revision、link 与最终 claim 前推。冲突或 FK/写入
错误会保持原有本地代际不变；更新的本地 session/checkpoint/link 不会倒退；较新的 checkpoint
代次只能更新 prune 或已验证 doctor repair 会重写的 traces/tree/metadata 字段。空 checkpoint
catalog 只有在 fenced traces head 也为空时才合法；restore 会拒绝没有对应 catalog 行的崩溃窗口 head。
没有 completed manifest 的旧远端 capture 行必须先用当前版本执行一次 `libra cloud sync`
完成接管；没有任何 capture 行的旧远端仍是有效的纯 Git 备份，restore 会跳过这个可选层。
restore 只读探测远端 capture schema，不安装写屏障也不收养行，因此失败/只读 restore
不会禁用旧客户端写入。当前客户端使用版本化的 v2 远端 session/checkpoint 表；D1 会先安装 legacy
写屏障，再取得一次性的 generation-0 adoption 快照，因此旧客户端无法在复制与完成标记
之间竞态写入。无 fence 的单行 v2 写入也会 fail closed；当前发布只走带 writer token
的批量写入。restore 会从 generation-stable snapshot 读取 object index，并拒绝 fenced
投影已不匹配 manifest digest 的 catalog 状态；后续无关 object-index 新增不会使未变化的
checkpoint 投影失效。任一 agent-capture restore 失败都以 `LBR-NET-002` 与
`agent capture restore failed: <reason>` 退出；固定原因保留其具体补救提示（用 `libra cloud sync`
发布 prune tombstone、待 cloud sync 空闲时重试、120 秒 deadline，或核对 cloud 连通性与凭据），
绝不回显远端行或 D1 文本。它从 manifest 绑定的 traces head
验证可达性，并把该 head 与 catalog 原子恢复，不信任独立上传的通用 ref metadata。已有本地对象会被解码并校验 hash；损坏路径会原子重下，并在
catalog transaction 开始前验证完整 traces 链及每个 checkpoint tree/blob。session 擦除 tombstone
现已传播：`cloud sync` 在同一 generation fence 下把本地 `agent_import_tombstone`
行发布到 D1 并级联删除被擦除 session 的 mirror 行；restore 则 tombstone 优先——
被擦除的 session 绝不回灌，其 fence 会持久化到恢复方本机，重复删除/恢复幂等。
R2 payload 字节尚未物理删除（唯一剩余 deferral）。显式本地
`--restore-erased` import 仍会保留新的复制 incarnation，使 session generation 与
child source namespace 不会和旧保留行冲突。

`cloud sync` 默认模式仍使用旧的人类进度输出。`cloud restore` 和 `cloud sync` 的失败继续通过 Libra 的标准 CLI 错误机制处理。

在任一 cloud 操作读取或修改本地 `object_index` 前，CLI preflight 会重放先前对象写命令因后台索引
更新失败而保留的、有界原子 repair marker。只有精确索引行插入或调和成功后才删除
marker。重放只打开一次仓库数据库，每次调用最多枚举 repair 目录中的 100,000 个原始条目，
并执行有界多行 upsert；若仍有下一页，本次会保留已完成的进展，但 cloud 命令
fail-closed，后续仓库命令继续回放下一页。重放者与排队 writer 在索引行更新及 marker
退役期间持有同一个来自固定 65,536 个 OID 分片命名空间、进程崩溃可恢复的 ownership lock；因此迟到 writer 看到
marker 已被重放退役时会跳过，不会在实际删除后复活索引行。若 marker 在重放打开前已被
并发退役，则按已完成处理。canonical 最终 marker 的文件名与内容都严格校验。当前原子写使用
独立的同级 staging 目录；有界重放会清理 marker 目录中的旧 `.tmp*` 遗留，避免它们占满每一页并
永久遮住真实修复工作。每次 staging 扫描最多检查 1,024 个条目、删除 256 个超过 24 小时的
普通临时文件，既保留活动 writer 又最终回收崩溃遗留；marker OID 长度还必须匹配仓库配置的
SHA-1 或 SHA-256 对象格式。marker 只会在配置后端对象写入
成功后创建，因此当分层后端淘汰本地缓存、payload 仅存在于远端时，它仍是充分的写入来源
证明；sync 在上传前仍会读取并校验 payload。若 marker 损坏、仍有下一页或数据库更新仍失败，cloud 操作会在读取凭据、上传、输出成功进度或
JSON 成功信封之前以 `LBR-IO-002` fail-closed；因此 `--force` 不能替代本地 catalog
修复。

后台队列记账按 CLI 调用隔离：并发的直接 `ClientStorage` 调用既不会延长该命令的 drain 等待，
也不会让该命令发出警告或以 9 退出。命令归属更新与直接库调用还使用两个独立的有界 FIFO
lane，因此既有的直接调用 backlog 不会占用 cloud preflight 的有限 drain 预算。marker
发布与 destructive cleanup 通过仓库级 generation fence 串行化；cleanup 从精确候选复核到
事务提交始终持有该 fence。启用 `--sync-data` 时，marker 退役会 fsync 所在目录。

## 环境变量

云操作需要以下密钥。Libra 先读取仓库本地 `vault.env.*` 条目，再读取全局 `vault.env.*`，最后读取匹配的环境变量。如果某个必需键在所有层级都缺失，命令会报告该键，并要求你在重试前配置它。

### D1（所有操作必需）

| 键 | 说明 |
|----|------|
| `LIBRA_D1_ACCOUNT_ID` | Cloudflare 账号 ID |
| `LIBRA_D1_API_TOKEN` | 具有 D1 访问权限的 Cloudflare API token |
| `LIBRA_D1_DATABASE_ID` | D1 数据库 UUID |

### R2（sync 和完整 restore 必需）

| 键 | 说明 |
|----|------|
| `LIBRA_STORAGE_ENDPOINT` | S3 兼容 endpoint URL |
| `LIBRA_STORAGE_BUCKET` | Bucket 名称 |
| `LIBRA_STORAGE_ACCESS_KEY` | Access key ID |
| `LIBRA_STORAGE_SECRET_KEY` | Secret access key |
| `LIBRA_STORAGE_REGION` | 区域（默认 `auto`） |

注意：对 `restore` 使用 `--metadata-only` 时，只需要 D1 变量。

## 设计动机

### 为什么特定选择 D1/R2？

Libra 出于几个原因面向 Cloudflare 生态。D1 提供 serverless SQLite，与 Libra 本地基于 SQLite 的架构一致：相同查询模式和数据模型可以同时用于本地和云端。R2 提供 S3 兼容对象存储且没有 egress 费用，这对对象经常被下载的 VCS 很关键。二者结合提供了完全 serverless、无需管理基础设施的备份后端。

### 为什么不用通用云存储？

Libra 已经通过 `LIBRA_STORAGE_*` 环境变量为分层对象缓存提供通用 S3 兼容存储支持。`cloud` 命令用途不同：它负责完整仓库备份，包括元数据（references、HEAD、config）。这需要用于对象索引的结构化数据库（D1），而不只是 blob store。通用后端需要在每种存储 provider 之上实现元数据层，增加复杂度且收益不明确。需要备份到其他 provider 的用户可以改用对象级存储分层。

### 为什么有 `batch-size` 参数？

对象同步需要为每个对象上传到 R2，然后在 D1 中建立索引。对于拥有数千对象的大型仓库，这可能需要很长时间。`--batch-size` 参数控制打印一次进度报告前处理多少对象。较小批次反馈更及时；较大批次减少每批开销。默认 50 在两者之间取得平衡。允许批次大小为 1，以便调试时获得最大粒度。

### 为什么 `--repo-id` 和 `--name` 互斥？

仓库 UUID 稳定且无歧义，但不便于人类使用。项目名便于人类使用，但可能冲突或被重命名。将它们设为互斥并要求提供一个，确保用户明确选择查找策略。UUID 存在本地配置（`libra.repoid`）中，是权威标识；名称是存储在 D1 `repositories` 表中的便利别名。

### 为什么 restore 会尝试填充工作目录？

裸对象恢复（索引 + 对象）会让仓库处于对象存储中已有文件、但工作目录为空的状态。对大多数用户而言，恢复的目标是回到可工作的状态。Libra 在恢复对象后会自动检出 HEAD（或用 `main` 分支作为 fallback）。这符合用户预期，也避免额外手动步骤。`--metadata-only` 标志会为只需要索引的用户跳过这一步。

## 参数对比：Libra vs Git vs jj

| 操作 | Libra | Git | jj |
|------|-------|-----|----|
| 同步到云端 | `cloud sync` | N/A（使用 `push` 到远程） | N/A（使用 `push` 到远程） |
| 强制同步 | `cloud sync --force` | N/A | N/A |
| 批次大小 | `cloud sync --batch-size <N>` | N/A | N/A |
| 从云端恢复 | `cloud restore --name <N>` | `clone <url>` | `git clone <url>` |
| 按 ID 恢复 | `cloud restore --repo-id <ID>` | N/A | N/A |
| 只恢复元数据 | `cloud restore --metadata-only` | N/A | N/A |
| 同步状态 | `cloud status` | N/A | N/A |
| 详细状态 | `cloud status --verbose` | N/A | N/A |
| 后端 | Cloudflare D1 + R2 | Git remotes（SSH/HTTPS） | Git remotes（SSH/HTTPS） |
| 增量同步 | 自动（is_synced 标志） | 自动（pack negotiation） | 自动（通过 Git） |
| 对象校验 | 恢复时哈希检查 | 传输时哈希检查 | 传输时哈希检查 |
| 元数据备份 | 自动（references JSON） | 包含在 push/fetch 中 | 包含在 push/fetch 中 |

注意：Git 和 jj 都没有内置云备份命令。它们依赖推送到远程仓库进行备份和协作。Libra 的 `cloud` 命令填补了不同空位：无需 Git 服务器，即可将完整仓库状态（包括本地分支、config 和对象索引）备份到 serverless 云后端。

## 错误处理

| 代码 | 条件 |
|------|------|
| `LBR-REPO-001` | 不是 libra 仓库 |
| `LBR-CLOUD-001` | 云备份未配置（`config` 类别，退出码 128）：所需的 D1/R2 键在 env 与 `vault.env.*` 中缺失（`details.missing_keys` 按规范顺序列出缺失键；可用交互式 `libra config set --local vault.env.<KEY>` 或 stdin `printf '%s' "$SECRET" \| libra config set --stdin --local vault.env.<KEY>` 配置；云备份为可选项，`libra cloud status` 无需凭据） |
| `LBR-CLI-002` | Batch size 必须至少为 1 |
| `LBR-CLI-002` | restore 未提供 `--repo-id` 或 `--name` |
| `LBR-CLI-002` | 未传 `--managed` 却携带托管专属标志、传 `--managed` 却混用自管专属标志（`--force`、`--batch-size`、`--clear-self-managed-metadata-cache`、`--name`、`--metadata-only`）、`--abort-upload-id` 携带冲突参数，或 `--clear-self-managed-metadata-cache` 缺少 `--force` |
| `LBR-CLI-002` | `--display-name` 不符合托管仓库命名规则（包括空值与纯空白值）；在任何采集与请求之前拒绝，并给出违反的规则项；能从输入推导出可用写法时给出该写法，否则说明无法推导并给出一个示例 |
| `LBR-CLI-003` | D1 中未找到给定名称的仓库 |
| `LBR-CONFLICT-002` | 项目名已被另一个仓库占用 |
| `LBR-CONFLICT-002` | sync 期间 agent-capture 镜像失败（`agent capture mirror failed: <reason>`） |
| `LBR-CONFLICT-002` | 本地采集会话使用了云采集允许名单之外的种类（例如 `hermes`）；在凭据、D1 或 R2 之前拒绝，`--force` 亦然，直到后续版本为该种类提供云支持（期间用外部工具备份整个仓库） |
| `LBR-CONFLICT-002` | 已有 D1 采集表的 `agent_kind` CHECK 拒绝某个本地种类或无法读取；在任何远端写入之前拒绝（新建 D1 数据库并运行 `libra cloud sync --force`） |
| `LBR-NET-002` | agent-capture restore 失败（`agent capture restore failed: <reason>`） |
| `LBR-IO-001` | D1 client 初始化失败 |
| `LBR-IO-001` | 创建 D1 表失败 |
| `LBR-IO-001` | 数据库查询失败 |
| `LBR-IO-002` | R2 上传失败 |
| `LBR-IO-002` | R2 下载失败 |
| `LBR-IO-002` | 恢复对象哈希不匹配 |
| `LBR-IO-002` | 保存恢复对象到本地存储失败 |
| `LBR-IO-002` | 元数据同步/恢复失败 |
| `LBR-IO-002` | cloud 操作前无法重放耐久的本地 object-index repair marker；若原因为锁超时，错误信息会指出锁持有者（pid 与用途）或说明无法判定持有者——等待该进程结束后重试（锁等待采用 Git 式二次退避，最长 10 秒），且不要删除 `.libra/object-index-repair-locks` 下的锁文件。只读命令在锁忙时静默跳过回放并由下一条命令重试；`cloud sync` 保持阻塞等待并 fail-closed |
| `LBR-REPO-003` | 托管快照拒绝不受支持的源仓库状态（`SOURCE_UNSUPPORTED`：非空 `.libra/private/capture-spool/ready` 或旧路径 capture spool、未决 `worktree_intent_journal` / `worktree_lifecycle` / remove intent、活跃 `sequence_state` / `rebase_state` / `bisect_state` 或 merge/rebase/bisect 标记、外部 alternates、浅克隆边界、`.libra/*` 内部符号链接、绝对/逃逸工作树符号链接、`committed-files-v1` 下无 `HEAD` 提交或非法树路径/根目录 `catalog.v1` 冲突、特殊文件/权限位、缺失或指向活仓的原子快照边界，或锁模式捕获期间发生并发修改） |
| `LBR-REPO-002` | 托管快照或托管恢复完整性校验失败（`INTEGRITY_MISMATCH`：seal/manifest_root/object_map_digest/chunk/文件/松散对象 OID 篡改、SQLite 完整性/外键失败、符号链接逃逸或目标文件系统路径冲突）；不交付任何半成品目标目录 |
| `LBR-CLI-003` | 托管快照 `--output` 或托管恢复 `--target` 路径已存在（即使为空目录也拒绝） |
| `LBR-AUTH-001` | 托管存储缺少有效的网站 CLI 登录会话（`libra login --host <origin>`）或会话已过期/撤销 |
| `LBR-AUTH-002` | 托管存储服务端拒绝主体访问或所需角色（`ROLE_REQUIRED`，例如非 owner 尝试 `cloud delete`） |
| `LBR-NET-001` | 托管存储 TLS 证书校验失败或远端不可达 |
| `LBR-NET-002` | 托管存储协议、能力或数据库方言不匹配（`PROTOCOL_UNSUPPORTED`、`DIALECT_UNSUPPORTED` 或返回候选/原型能力字段） |
| `LBR-CONFLICT-002` | 托管存储操作被门控、配额、fencing、幂等或会话状态阻止（`WRITE_CLOSED`、`DRILL_SUBJECT_DENIED`、`QUOTA_EXCEEDED`、`BASE_CHANGED`、`STALE_EPOCH`、`INCARNATION_CHANGED`、`IDEMPOTENCY_CONFLICT`、`RETIREMENT_PENDING`、`SESSION_CLOSED`、`LEASE_EXPIRED`、`REPOSITORY_NAME_INVALID`、`REPOSITORY_NAME_TAKEN`） |

## 托管仓库存储

除自托管 Cloudflare D1/R2 备份外，`libra cloud` 还支持使用网站 CLI 登录会话（`libra login --host <origin>`）接入 Libra 托管仓库存储服务。托管路径绝不读取或修改自托管的 `object_index.is_synced` 与 `cloud.metadata_hash`，也不依赖自托管 D1/R2 凭据。

### 子命令：`snapshot`

将本地仓库一致导出为打包内容块（默认 64 MiB，上限 96 MiB）与规范 ASCII JSON 清单页（`["p1", page_no, rows]`），计算流式 `manifest_root`、`stage_digest` 并输出 CS-00 四分类盘点报告。

- `--capture-mode atomic`（默认，fail-closed）：要求通过 `--atomic-source <DIR>` 或 `LIBRA_MANAGED_ATOMIC_SNAPSHOT_DIR` 提供带有限大小 `.libra-atomic-snapshot.json` 边界标记的独立已核验原子文件系统快照（拒绝将 `--atomic-source` 指向活仓本身）。
- `--capture-mode lock --external-writes-stopped`：获取 `.libra/managed-snapshot.lock` 与共享维护锁，通过单连接只读 `BEGIN DEFERRED` 事务读取 `libra.db` 与 `.libra/private/capture.db` 并以键集分页流式逻辑导出（绝不复制原始 SQLite/WAL/freelist 字节），对常规文件强制 `O_NOFOLLOW` 与 `dev`/`ino` 核验，并在释放锁前同连接复核 `PRAGMA data_version` 且完整二次枚举工作树、对象树、空目录与符号链接集合。锁模式要求外部写入已停止；若外部改写呈现同内容、同 inode、同时间戳的 A→B→A 形态，须依赖原子文件系统快照。
- 输出交付：`--output <DIR>`（支持单段相对路径）先写入随机同级私有暂存目录，再通过内核原子不可覆盖重命名（`RENAME_EXCL` / `RENAME_NOREPLACE`）交付，已存在的空目录或非空目录均以 `LBR-CLI-003` 拒绝。
- 默认排除与执行面隔离：
  - **全目录深度**（与恢复端共享 Unicode 大小写折叠、HFS+ 忽略码点剥离与精确 NTFS 8.3 短名别名规则）排除：`.env`、`.env.*`、`.envrc`、嵌套 `.git`/`.libra`、`.gitmodules`（在 `repository-v1` 与 `committed-files-v1` 导出时一律直接排除，绝不写入恢复工作区或隔离激活清单；非常规文件/符号链接 `.gitmodules` 以及指向 `.gitmodules` 的符号链接以 `SOURCE_UNSUPPORTED` fail-closed）以及全部外部 agent 配置目录（`.claude`/`.codex`/`.opencode`/`.cursor`/`.pi`/`.gemini`/`.windsurf`）。
  - 排除配置与内部状态：`.libra/vault*`、`.libra/hooks`、加密配置项、敏感配置键（统一复用 Libra 敏感键规则，覆盖 `http.*.extraheader`、URL 内嵌 userinfo 凭据以及 `token`/`access_token`/`api_key`/`signature`/`x-amz-signature` 等 URL 查询参数凭据）与运行时锁/spool 绝不离机导出。
  - 静态隔离（不以活跃形式导出，序列化清单上限 4 MiB）：含执行指令的 `.gitattributes` 与 `.libra_attributes`（全深度，读失败 fail-closed；非规范 Unicode/NTFS/HFS 别名直接排除）以及执行面配置键（`core.hooksPath`、`core.fsmonitor`、`core.pager`、`core.editor`、`core.gitproxy`、`sequence.editor`、`filter.*`、`alias.*`、`hooks.*`、`include.*`、`includeif.*`、`gpg.*.program`、`credential.*`、`pager.*`、`url.*.insteadof`、`protocol.*.allow`、`remote.*.{uploadpack,receivepack}`、`submodule.*.update`、`{diff,merge}tool.*.{cmd,path}` 等）。
- `--profile committed-files-v1`：严格从 `HEAD` 提交树对象读取已提交常规 blob（忽略未提交的工作区脏改与未跟踪文件，并同样执行全深度秘密/agent/VCS/属性/`.gitmodules` 过滤）。无 `HEAD` 提交的空仓/未生分支、非法（`..`/绝对/`:`）树路径或根目录 `catalog.v1` 冲突一律返回稳定 `SOURCE_UNSUPPORTED`（`LBR-REPO-003`）。
- 拒绝状态（`SOURCE_UNSUPPORTED` / `LBR-REPO-003`）：非空 `.libra/private/capture-spool/ready`（及旧 spool 路径）、`libra.db` 中未决 `worktree_intent_journal` / `worktree_lifecycle` 行或 worktree 删除 intent、活跃 `sequence_state` / `rebase_state` / `bisect_state` 行或 merge/rebase/bisect 文件标记、外部 alternates（`alternates` / `http-alternates`）、浅克隆边界、`.libra/{index,objects,lfs,lfs/objects,hooks,libra.db,private,private/capture.db}` 内部符号链接、绝对或逃逸/循环工作树符号链接，以及特殊文件或特权位。

### 托管上传：`sync --managed`

将一致快照通过 `/api/repository-storage/{sessions,chunks,commit}` 上传并发布，始终启用完整 TLS 证书与主机名校验（仅测试环境可通过 `LIBRA_MANAGED_CA_CERT` 附加隔离 CA）。同主体已存在的分块会被直接 pin 复用而无需重传；`publish` 响应丢失时通过 `op: "result"` 与同幂等键安全恢复。

- 严格标志互斥（`LBR-CLI-002`）：
  - `--managed` 不得与自托管参数（`--force`、`--batch-size`（含显式 `--batch-size 50`）、`--clear-self-managed-metadata-cache`）混用。
  - 未传 `--managed` 时携带任意托管专属上传标志（`--host`、`--subject`、`--repo-id`、`--display-name`、`--incarnation`、`--base-generation`、`--capture-mode`、`--external-writes-stopped`、`--atomic-source`、`--profile`、`--protocol-digest`、`--policy-revision`、`--profile-revision`、`--chunk-size`、`--resume-upload-id`、`--abort-upload-id`、`--idempotency-key`）一律以 `LBR-CLI-002` fail-closed，绝不静默回退到自托管 D1/R2 备份。
- 仓库名称（`--display-name <NAME>`，仅新建仓库时使用）：服务端只接受小写字母 `a-z`、数字 `0-9` 与连字符 `-`，长度 1 至 63，不以连字符开头或结尾，不以 `xn--` 开头。大写字母在校验与存储前折叠为小写。不合规的名称在创建任何状态之前被拒绝，返回 HTTP 400 `REPOSITORY_NAME_INVALID`（响应带 `reason`：`length`、`characters`、`hyphen_edge` 或 `reserved_prefix`）。同一主体内未释放的仓库，名称按小写折叠后唯一；名称已被占用时返回 HTTP 409 `REPOSITORY_NAME_TAKEN`。名称创建后不可修改。重建已释放的仓库（`--repo-id` 加 `--incarnation`）沿用原名称；该名称被同主体的另一个仓库占用期间，重建以 `REPOSITORY_NAME_TAKEN` 被拒，须等该仓库删除并完成释放后重试。
- 本地名称校验与拒绝提示：`libra cloud sync --managed` 在采集任何内容、发出任何请求之前，按同一规则校验 `--display-name`。只要传入了值就按规则校验，空值与纯空白值也不例外；只有完全不传该标志才按缺少标志报错。不合规的名称与其他标志错误一样以 `LBR-CLI-002` 拒绝；错误信息指出违反的规则项（`length`、`characters`、`hyphen_edge` 或 `reserved_prefix`），复述规则；能从输入推导出可用写法时给出该写法（转为小写、其余字符替换为 `-`、连续连字符合并、去掉首尾连字符、截断到 63 个字符），例如输入 `My_Repo!` 时提示 `Try --display-name my-repo`，否则说明无法推导并给出一个示例。JSON 错误报告的 `details.reason` 给出违反的规则项。名称不做首尾空白裁剪。仅含大写字母差异的名称会被折叠为小写并继续执行：发送的是折叠后的名称，结果中也会报告该名称，即人类可读输出里的 `Name:` 行与 `--json` 下的 `display_name` 字段（仅在本次运行新建仓库时出现）。服务端仍返回 `REPOSITORY_NAME_INVALID` 时，错误信息带上响应中的 `reason` 与规则，响应未给出 `reason` 时则如实说明。返回 `REPOSITORY_NAME_TAKEN` 时，错误信息说明同一主体内另一个未释放的仓库已占用该名称，可改用其他 `--display-name`，或删除那个仓库并在其释放完成后重试。重建（`--repo-id`）被 `REPOSITORY_NAME_TAKEN` 拒绝时，错误信息说明该仓库保存的名称现已被同主体的另一个仓库占用，重建沿用原名称、无法改名，出路是等那个仓库删除并完成释放后重试，或继续使用那个仓库。这两类服务端拒绝均以 `LBR-CONFLICT-002` 退出，不会重试，JSON 错误报告的 `details.managed_code` 保留服务端代码；响应带有 `reason` 时，报告的 `details.reason` 一并给出。
- 中止未完成上传会话（`--abort-upload-id <UPLOAD_ID>`）：调用 `POST /api/repository-storage/sessions { "op": "abort", "upload_id": "<UPLOAD_ID>" }` 关闭未完成上传会话并将后台回收标记为待处理（`cleanup: "pending"`），由后台异步清理暂存对象并回收预留配额。完全支持在任意 `.libra` 仓库之外执行，仅接受 `--managed` 与 `--host`，对已中止/已过期会话重复执行幂等，`--json` 输出命令名 `cloud.sync.managed.abort`。
- 从托管存储切换到全新自托管 D1/R2 目标时，可运行 `libra cloud sync --force --clear-self-managed-metadata-cache` 显式清除旧 `cloud.metadata_hash` 缓存，确保未变 refs 同样上传至新 R2 存储桶。`--clear-self-managed-metadata-cache` 必须搭配 `--force`（缺失时立即以 `LBR-CLI-002` 拒绝），且仅在全部自托管预检通过（批大小、本地采集种类白名单、D1/R2 凭据与客户端初始化、远端 D1 `agent_kind` CHECK 探测以及待处理 `object_index` repair marker）后才执行 `ConfigKv::unset("cloud.metadata_hash")`。

```bash
# 中止未完成的托管上传会话（仓库外亦可执行）
libra cloud sync --managed --abort-upload-id upload-0195a...
```

### 托管恢复：`restore --managed`

完全在任意 `.libra` 仓库之外运行（无需 `libra init`，无需复制任何本地配置）。

- 严格标志互斥（`LBR-CLI-002`）：全部托管恢复标志（`--host`、`--list-subjects`、`--list-repos`、`--subject`、`--incarnation`、`--target`、`--expected-protocol-digest`、`--expected-profile`、`--activate-quarantined`、`--confirm-activate`）均须搭配 `--managed`；传 `--managed` 时严禁混用自管标志（`--name`、`--metadata-only`）。

- 发现：`--list-subjects` 分页列出所有授权主体及角色；`--list-repos --subject <SUBJECT_ID>` 分页列出可恢复的已发布仓库。
- 目标路径保护：`--target <NEW_DIR>` 必须是现有私有父目录下尚不存在的新路径（即使已存在空目录也会以 `LBR-CLI-003` 拒绝）。恢复先写入同级私有暂存目录，全部核验通过后再通过内核原子不覆盖重命名（`RENAME_EXCL` / `RENAME_NOREPLACE`）交付，任何失败不留半成品目标。
- 完整核验：校验 16 字段 `seal`、`manifest_root`、绑定 `Libra-Object-Version` 的 `object_map_digest`、逐块与逐文件 SHA-256（支持 HTTP `Range` 续传及 `LEASE_EXPIRED` 安全重申）、按声明 `object_format` 校验松散 Git 对象 OID、符号链接防逃逸、目标文件系统冲突检查，以及 SQLite `PRAGMA integrity_check` / `foreign_key_check`。
- 执行面隔离：恢复后的仓库绝不自动启用 hooks、含执行指令的 `.gitattributes`、`.gitmodules` 或执行类配置键（如 `core.pager`、`core.editor`、`core.hooksPath`、`filter.*`）。`.gitmodules` 在导出时直接排除（绝不写入恢复工作区或隔离激活清单），归档中若存在任何原始 `.gitmodules` 条目或指向 `.gitmodules` 的符号链接（含 Unicode 大小写折叠、精确 NTFS 8.3/ADS 与 HFS+ 忽略码点别名）都会被无条件以 `INTEGRITY_MISMATCH` 拒绝。隔离副本静态存放于 `.libra/managed-quarantine/entries.v1.json`；在受信任环境中显式执行 `libra cloud restore --managed --activate-quarantined <REPO_DIR> --confirm-activate` 会先校验所有目标路径并在事务+回滚保护下严格按白名单类型（`config`、`hook`、`attributes`）激活，绝不将 `.gitmodules` 激活落盘到工作区。

### 子命令：`delete`

仅主体 `owner` 可执行的显式托管仓库删除，完全在任意 `.libra` 仓库之外运行且绝不触碰自托管 D1/R2。

- `--list-subjects` 列出主体及角色；`--list-deletable --subject <SUBJECT_ID>` 列出全部活跃仓库（包括尚未发布、即 `current_generation: null` 的仓库）及其 `incarnation` 与 `fencing_epoch`。
- 必须显式提供 `--confirm-delete`（缺失时在发出任何网络写入前以 `CONFIRM_DELETE_REQUIRED` / `LBR-CLI-002` 拒绝）。向 `POST /api/repository-storage/delete` 发送条件 fenced 删除请求并返回 `202 Accepted`（202 响应丢失时使用同一幂等键自动重试）。即使主体配额已满也可删除；进行中的恢复读取会自然排干后再由后台回收释放对象与仓库名额。
