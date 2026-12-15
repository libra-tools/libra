# `receive-pack` 内部协议与发布语义（Issue #1048 / `I1048-06`）

## 协议阶段

1. **命名空间与仓库预检**：调用 `namespace::resolve_namespace_from_env`；非法 namespace 在写出任何 pkt-line 或修改任何状态前以退出码 `128` 失败。
2. **只读广告（v0/v1）**：按目标仓库的 `core.objectformat` 与有效 namespace 读取当前引用，以未加 `refs/namespaces/...` 前缀的 refname 输出 `<oid> <ref>\0report-status delete-refs object-format=<kind>\n`（空仓输出 `<zero> capabilities^{}\0...`），以 `0000` flush-pkt 结束并刷新 stdout。广告后直接 EOF 或空 `0000` flush 会只读退出 `0`，不写任何文件或引用（支持客户端 discovery 与 push 分属两个子进程）。
3. **命令段校验**：有界读取 `<old> <new> <ref>` pkt-line 至 `0000` flush。校验首行能力集合（拒绝未通告的 `atomic` 等能力）、OID 格式、非全零对、以 `refs/` 开头的合法 refname 及去重。任何命令行畸形、非法 refname 或未通告能力都在不写对象、不写引用的前提下失败退出 `128`。
4. **Pack 验证、索引与安装**：若批次包含非删除更新，有界读取 pack 流（上限 1 GiB），校验 `PACK` 魔数、版本、完整 trailer 校验和，并在持有 `pack-<checksum>.install.lock`（`src/utils/pack_install_lock.rs`）期间通过 `index_pack::build_index_v1`/`v2` 完整解码并索引至临时文件，应用共享仓库权限后重命名发布 pack 与 idx。损坏或截断的 pack 会清理临时文件、向请求了 `report-status` 的客户端返回 `unpack <reason>` 与逐引用 `ng <ref> unpack failed`，并保持所有引用不变。
5. **目标对象存在性校验与单引用 CAS**：确认所有非删除更新的目标对象均存在于对象库中后，重新打开目标库读取实时引用状态（不信任先前广告快照），按命令顺序执行单引用 CAS：
   - 命名空间模式：调用 `namespace::cas_update_namespace_ref_with_conn`，匹配返回 `ok <ref>`，旧 OID 冲突返回 `ng <ref> stale old oid`。
   - 默认模式：检查 `receive.denyCurrentBranch`（按完整 `refs/heads/<branch>` 判定，与命名空间互不串扰），随后执行单引用 CAS。
6. **`report-status` 响应**：输出 `unpack ok\n`、每个引用的 `ok <ref>\n` 或 `ng <ref> <reason>\n`（均使用客户端原始未加前缀 refname）及 `0000` flush-pkt。

## Pack 发布与 GC 恢复契约

与 `fetch` 的现有 pack 安装模型一致，pack/index 的落盘与发布**先于**引用 CAS 事务：

- 损坏、截断或索引失败的 pack 在临时阶段被拒绝并清理，不会发布 pack 也不会修改任何引用。
- 若 pack 已完整校验并发布，但后续某条引用的 CAS 失败（如 `stale old oid`），已发布的有效 pack 对象可能留在 `objects/pack/` 中成为不可达对象，引用本身绝不会出现半更新；这些不可达对象沿用既有 `libra gc` / `maintenance` 回收与 `libra fsck` 修复契约处理，不宣称为「pack 与引用共享同一个数据库原子事务」。
