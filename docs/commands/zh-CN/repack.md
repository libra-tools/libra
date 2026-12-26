# `libra repack`

把仓库对象合并到单个 pack。

## 概要

```
libra repack [-a|--all] [-A] [-d|--delete] [-l|--local] [-q|--quiet]
             [--window <N>] [--depth <N>] [--cruft] [--cruft-expiration <APPROXIDATE>]
             [-b|--write-bitmap-index]
```

## 说明

`repack` 将仓库对象编码进一个新的 `pack-<checksum>.pack`（以及匹配的 `pack-<checksum>.idx`），位于 `.libra/objects/pack/` 下。它使用与 `maintenance` tasks 相同的共享 pack writer，因此 Libra 在磁盘上写出的每个 pack 都经过一个格式良好的编码器 — 生成的 pack 可通过 `libra index-pack` 和 `libra verify-pack` 往返验证。

默认只打包当前为 **loose** 的可达对象；已经位于现有 pack 中的对象保持原位。`--all` 会扩大集合到所有可达对象，生成一个合并后的单一 pack，但排除本地带 `.keep` 标记的 pack 中已有的对象。`-A` 使用相同的选择规则，因此不会把这些 kept objects 重复写入 replacement pack。带 `-d` 时，`-A` 在删除旧 pack 之前，先把其中未被 replacement 或保留的 kept packs 覆盖的对象写成 loose。loose 写入、持久化或 borrower 失败时保留旧 pack 与 index，并以非零退出。`.keep` 文件仍保留该 pack；repack 不改写其 `.keep`、`.pack` 或 `.idx` 文件。

`-d` 删除任何 loose object 或旧 pack 之前，Libra 会在独占删除锁内重新验证每个已选择的
kept provider：`.pack` 与 `.idx` 必须可读，index 必须符合仓库 hash kind 并匹配 pack 内容，
且完整 pack 必须可解码。重验后的 index 仍必须包含 selection 阶段从该 provider 记录的每个
对象 ID；即使替换后的 pack/index 本身有效，只要缺少任一选中对象也会拒绝。整个重验过程
显式使用已捕获的仓库 hash kind。provider 缺失、不可读、损坏或 pack/index 不匹配都会在
这些删除之前中止。

可达性从 refs、reflogs 和 index 计算 — 与 `libra maintenance run --task gc` 完全相同 — 因此仅被 reflog 引用的对象永远不会被丢弃。

未给 `--window`/`--depth` 时，取值来自 `pack.window` / `pack.depth` 配置，默认为 10 / 50（与 Git 一致）。window 作为滑动 delta 搜索窗口转发给共享 pack 编码器：`0` 禁用 delta 压缩，更大的值会花更多时间寻找更小的 delta。`--depth` 被接受并校验以对齐 Git CLI；上游编码器应用固定的链长上限 50（已登记的上游依赖 ER-MX-03），因此任何被接受的值都会产出合法 pack。

## 选项

| 选项 | 说明 |
|------|------|
| `-a`, `--all` | 把所有可达对象（包括已存储在 pack 中的对象）打包进一个新的单一 pack，但排除本地 `.keep` packs 中已有的对象。 |
| `-A` | 使用与 `-a` 相同的选择规则（包括 `.keep` 排除）；与 `-d` 一起使用时，先把旧 pack 中的不可达对象写成 loose。 |
| `-d`, `--delete` | 打包后删除现在已位于新 pack 中的 loose objects。只删除 object id 位于新 pack 中的文件。与 `-a` 组合时，对象全部被 replacement 或保留的 kept packs 覆盖的旧 pack 也会被删除。任何必需的 replacement pack 与索引都会先写入并同步落盘；kept packs 已提供完整覆盖时无需新 replacement。删除前会逐个 pack 重新确认覆盖，任一对象未被覆盖则保留该 pack。有其他仓库通过 alternates 借用本对象库时拒绝删除（`LBR-CONFLICT-002`）。 |
| `-l`, `--local` | 跳过仅存在于 alternate 对象目录中的对象（`pack-objects --local` 语义）；alternate 专属对象保持原位。 |
| `-q`, `--quiet` | 抑制信息摘要。 |
| `--window <N>` | delta 压缩窗口大小（默认：`pack.window`，再默认 10；`0` 禁用 delta）。 |
| `--depth <N>` | 最大 delta 链深度（默认：`pack.depth`，再默认 50）。 |
| `--cruft` | 将不可达对象打包至独立的 cruft pack 并生成配套的 `.mtimes` v1 边车文件（`PLM-08`）。 |
| `--cruft-expiration <APPROXIDATE>` | 在 `--cruft` 模式下清理早于 `<APPROXIDATE>` 的不可达对象（`PLM-08`）。 |
| `-b`, `--write-bitmap-index` | 随新 pack 一并写出 Git v1 可达性位图索引（`.bitmap`，需配合 `-a`、`-A` 或 `--cruft`；`PLM-08`）。 |

带 `--json` / `--machine` 时，命令输出一个信封，其 `data` 对象包含 `pack`（新 pack 名称）、`objects_packed`、`loose_removed`、`packs_removed`，以及解析后的 `window` / `depth`。

## 退出状态

- `0` — repack 完成（包括无需打包的 no-op 情况）。
- 非零 — 命令在仓库外运行，或 pack 无法写入。

## 兼容性

这是 Git `git repack` 的聚焦子集。Libra 每次运行通过共享 writer 写出新 pack，支持 `--window`/`--depth` delta 调优（以及 `-a -d` 的冗余 *pack* 删除、`-A -d` 的不可达对象 loose 化与 `.keep` 保留；Wave AD `PLM-08` 新增 `--cruft`/`--cruft-expiration` `.mtimes` v1 与 `-b`/`--write-bitmap-index` `.bitmap` v1）；geometric repacking（`--geometric`）未实现。见 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md)。

## 示例

```
# 把 loose reachable objects 打包成一个 pack。
libra repack

# 把每个可达对象合并进一个 pack。
libra repack -a

# 重新打包所有内容，删除已打包的 loose copies 和被完全覆盖的旧 packs。
libra repack -a -d

# 同上，但跳过仅存在于 alternate 中的对象。
libra repack -a -d -l

# 不做 delta 压缩地合并（CPU 开销更小，pack 更大）。
libra repack -a -d --window=0

# 花更多时间做 delta 搜索，得到更小的 pack。
libra repack -a -d --window=50 --depth=100

# 机器可读摘要。
libra --json repack -a -d
```

## 另见

- [`libra maintenance`](maintenance.md) — 计划优化任务（其 `loose-objects` 和 `incremental-repack` tasks 共享此 writer）。
- [`libra index-pack`](index-pack.md) — 为现有 pack 构建 index。
- [`libra verify-pack`](verify-pack.md) — 验证 pack 及其 index。

## Wave AH 补充说明（`GIC-02`）

- **`repack.writeBitmaps` 配置（`#557`）**：生成 pack bitmap 时遵循级联 `repack.writeBitmaps` 配置（`TC-3424`）。
