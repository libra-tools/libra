# `libra repack` 开发设计

## 命令实现目标

`libra repack` 把仓库对象合并进单个 pack，是本地对象存储优化的用户入口。实现的核心目标是**只保留一个正确的磁盘 pack 写入器**：`repack`、`pack-objects` 以及 `maintenance` 的 `loose-objects` / `incremental-repack` 任务共用 `internal/pack_writer.rs`，产出的 pack 必须能被 `libra index-pack` / `libra verify-pack` 校验通过（继承 SHA-256）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- Synopsis：`libra repack [-a|--all] [-A] [-d|--delete] [-l|--local] [-q|--quiet] [--window <N>] [--depth <N>]`。
- 已支持：`-a`/`--all`（打包全部可达对象，但排除本地 `.keep` packs 中已有的对象；默认只打包 reachable-loose 对象）、`-A`（reachable selection 与 `-a` 相同）、`-d`/`--delete`（删除已入包的 loose 对象；与 `-a` 组合时删除被 replacement 或保留的 kept packs 完全覆盖的旧 pack，kept packs 已覆盖全部可达对象时无需新 replacement，部分覆盖或 `.keep`/borrower 保护时保留）、`-l`/`--local`（跳过 alternates 对象）、`--window`/`--depth`（已接入共享编码器）、`-q`/`--quiet`、`--json`/`--machine`（`data.pack` / `objects_packed` / `loose_removed` / `packs_removed` / `window` / `depth`）。可达性来源与 gc 一致（refs / reflogs / index）。
- `repack -A` 语义（I674-01 / #674）：repack -A is not an alias of -a. With -d it writes unreachable objects from candidate old packs as durable loose objects before deleting the old .pack and .idx. Without -d the packing set matches -a. Failure keeps both old files. A .keep sentinel still retains the pack.
- 有意收窄（未实现）：几何式 repack（`--geometric`）、bitmap 生成。
- 退出码：`0`（完成，含「无可打包对象」的 no-op）；非零（仓库外运行、或写包失败）。
- 新增语义必须同步 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md)、用户文档 [`docs/commands/repack.md`](../../commands/repack.md) 和测试。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::Repack`（可见命令，`after_help = REPACK_EXAMPLES`），分发到 `command::repack::execute_safe`。
- 源码分层：
  - `src/command/repack.rs`：参数（`RepackArgs`）、可达集与 loose 集的计算、`-d` 删除、文本/JSON 输出（`RepackOutput`）。`-a`/`-A` 在本地 `objects/pack` 枚举带 `.keep` 的 `.pack`，用既有 `parse_idx_entries` 一次性构建 kept-object 集合并从 `to_pack` 排除，同时按 provider 路径保留各自的选中 OID 集合；kept index 缺失、不可读或损坏时 fail closed，且该扫描不进入 alternates。selection 与后续旧 pack 删除是两个独立保护层。`-d` 在独占删除锁内、任何 loose/old-pack 删除前，先恢复捕获的仓库 hash kind，再用 `verify_pack_index` 与 `verify_pack_decode` 对 kept `.pack`/`.idx` 做 hash-kind、完整解码及 pack/index 对账，并要求当前 index 仍覆盖该 provider 的全部选中 OID；缺失、不可读、损坏、不匹配或有效但缺少选中对象的替换均中止删除。kept provider 同时参与 old-pack coverage，并在本次删除中受路径保护。
  - `src/internal/pack_writer.rs`：共享写入器。`encode_pack_bytes` 驱动 `git-internal` 的 `PackEncoder`；`encode_hashes_to_pack` 从存储加载对象为 `Entry` 并编码为 pack 字节；`write_pack_with_index` 以自身 trailer checksum 命名 `pack-<sha>.{pack,idx}`，用 `command::index_pack::build_index_v2` 生成索引。
  - 复用 `command::maintenance::{collect_reachable_objects, list_loose_objects, parse_object_hash}`，避免重复实现可达性遍历。
- 关键正确性：`PackEncoder::new` 在构造时从 thread-local hash kind 播种 trailer hasher，因此必须在 `set_hash_kind` **之后**、于 spawn 的任务内构造，并显式传入 `HashKind`，不依赖跨 `.await` 的 thread-local。这也修复了此前 `maintenance` 手写 writer 的 bug（sha1 硬编码、且把各对象 id 而非 pack 字节混入 trailer，导致产出的包 `index-pack` 校验失败）。

```mermaid
flowchart TD
    A["Commands::Repack<br/>src/cli.rs"] --> B["repack::execute_safe<br/>src/command/repack.rs"]
    B --> C["collect_reachable_objects<br/>refs/reflogs/index"]
    B --> D["list_loose_objects"]
    C & D --> E{"--all?"}
    E -->|yes| F["to_pack = 全部可达 − 本地 .keep pack 对象<br/>再应用 -l alternate 过滤"]
    E -->|no| G["to_pack = 可达 ∩ loose"]
    F & G --> H["pack_writer::write_pack_with_index<br/>PackEncoder → pack-<sha>.pack + build_index_v2 → .idx"]
    H --> I{"--delete?"}
    I -->|yes| J["删除 to_pack 中的 loose 文件"]
    I -->|no| K["保留 loose"]
```

## 测试与验收

- `LIBRA_SKIP_WEB_BUILD=1 cargo test --test command_test repack`：
  - `repack -a -d` 产出的包经 `index-pack` 校验通过（关键回归：旧 writer 在此失败），loose 被清、`log`/`cat-file` 仍可读；
  - 幂等（无 loose 时 `repack` 输出「Nothing new to pack」）；
  - `--json` 输出结构；仓库外失败。
- `cargo test --test command_test maintenance` 保持全绿（gc / incremental-repack 已改调共享写入器）。

- 2026-12-06（Wave AD `PLM-08` / `#674`）：新增 `--cruft` / `--cruft-expiration`（写出 `.mtimes` v1 cruft pack）与 `-b` / `--write-bitmap-index`（写出 `.bitmap` v1 可达性位图索引，位于 `crates/libra-core/src/internal/pack_bitmap.rs`）。

- 2026-12-08 Wave AH（`GIC-02` / `#557`）：接入级联 `repack.writeBitmaps` 配置。
