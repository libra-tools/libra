# `upload-pack` 内部协议与只读边界（Issue #1048 / `I1048-08`）

## 协议阶段

1. **命名空间与仓库预检**：调用 `namespace::resolve_namespace_from_env`；非法 namespace 在发出任何 pkt-line 或打开仓库前以退出码 `128` 失败且 stdout 为空。通过 `try_get_storage_path(Some(dir))` 只读打开目标仓库，不修改进程 cwd，不触发数据库迁移或写入。
2. **只读广告（v0/v1）**：按目标仓库的 `core.objectformat` 与有效 namespace 读取最新引用快照（每个新进程重新读取，不依赖先前进程的缓存）：
   - 启用 namespace：列出 `namespace_reference` 中该命名空间的全部引用并去掉 `refs/namespaces/<ns>/` 前缀；附注 tag 剥离后紧跟 `<peeled_oid> <ref>^{}`；空命名空间输出 `<zero> capabilities^{}\0<caps>\n`。
   - 无 namespace（含 `--namespace=""`）：先输出 `HEAD`（符号引用附带 `symref=HEAD:<target>`），再按字典序输出默认 `refs/*` 及 `namespace_reference` 全部完整 `refs/namespaces/<ns>/<ref>` 名称与剥离行。
   - 末尾输出 `0000` flush-pkt 并刷新 stdout。
3. **广告后断开与有界协商**：
   - 广告后立即 EOF 或空 `0000` flush-pkt 直接以退出码 `0` 返回，零写入。
   - 有界读取 `want <oid> [caps]`（上限 10,000 条、单条 pkt-line ≤ 65,520 B、总请求字节 ≤ 16 MiB），首行校验能力白名单，每条 want OID 必须存在于本命名空间已广告的 OID 集合中；随后按 `0000` 结束 want 段并进入有界 `have <oid>` / `done` 轮次（上限 100,000 条 have、256 轮）。
   - 任何畸形 pkt-line、非法命令、未广告 OID 或未通告能力均以退出码 `128` 失败，诊断仅写 stderr，绝不向 stdout 写入非协议文本。
4. **流式 Pack 生成**：
   - 收到 `done` 后先输出 `NAK\n`（普通模式且存在公共 `have` 时输出 `ACK <oid>\n`）。
   - 计算 `have` 排除闭包与 `want` 可达对象集合（含请求 `include-tag` 时本命名空间内目标可达的附注 tag），仅在内存中保留 `(ObjectHash, ObjectType)` 列表，再经有界通道（容量 32）喂入 `pack_writer::encode_pack_stream` 流式编码。
   - 根据协商结果输出 raw pack（无 side-band 时，可直接供 `git index-pack --stdin` 解包）或 sideband-1 分片 pkt-line（`side-band` 995 B / `side-band-64k` 65,515 B，末尾加 `0000` flush）。

## 只读不变量

`upload-pack` 始终以只读模式打开配置存储、Git 存储与对象库，在任何正常、断连或畸形请求路径上都不创建 pack、不更新引用、不写 reflog，也不修改数据库状态。
