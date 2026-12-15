# `libra upload-pack`

隐藏的 Git wire protocol v0/v1 stdio 只读服务端 plumbing 命令，用于通告引用并流式返回 pack（支持 `--namespace` / `GIT_NAMESPACE` 命名空间隔离）。

## 语法

```sh
libra [--namespace=<path>] upload-pack <directory>
```

## 说明

`libra upload-pack` 是面向本地与 `ext::` 传输的隐藏只读 plumbing 命令，实现 Git stdio upload-pack 协议 v0/v1。

支持的能力与失败边界：

- 在发出任何线协议输出或打开存储前解析 `--namespace` / `GIT_NAMESPACE`（`--namespace=""` 清空环境变量）。
- 启用命名空间时，仅通告该命名空间内的引用并去掉 `refs/namespaces/<ns>/` 前缀（附注标签附加 `<ref>^{}` 剥离行）；命名空间为空时输出 `<zero> capabilities^{}\0<caps>\n`。
- 未启用命名空间（或 `--namespace=""`）时，通告 `HEAD`（符号引用附带 `symref=HEAD:<target>`）、默认引用（`refs/heads/*`、`refs/remotes/*`、`refs/tags/*`）以及 `namespace_reference` 中的全部命名空间引用（保留完整 `refs/namespaces/<ns>/<ref>` 名称）。
- 通告能力 `multi_ack multi_ack_detailed side-band side-band-64k ofs-delta no-progress include-tag object-format=<kind> agent=libra/<version>`；当启用 `uploadpack.allowfilter = true` 时额外通告 `filter`。
- 在 SQLite 与 Redb 双后端上强制执行 Git 兼容的过滤器策略（`R261209-02` / `#686`）：读取 `uploadpack.allowfilter`、`uploadpackfilter.allow`、各类型 `uploadpackfilter.<type>.allow`（`blob:none`、`blob:limit`、`tree`、`object:type`、`sparse:oid`、`combine`）与 `uploadpackfilter.tree.maxDepth`，禁用或超出深度上限的过滤请求会通过 `ERR <msg>\n` pkt-line 拒绝。
- 广告后立即 EOF 或空 flush 包（`0000`）按只读发现退出 `0`，不修改任何仓库状态。
- 对单条 pkt-line（65,520 字节）、want 条数（10,000）、have 条数（100,000）、请求段总字节（16 MiB）与协商轮次（256）施加严格上限，拒绝命名空间外 OID 与畸形请求且不向 stdout 输出任何非协议文本，并通过流式编码器输出 pack 避免无界内存缓冲。

## 选项

- `--namespace=<path>`：全局隐藏命名空间覆写（`--namespace=""` 清空 `GIT_NAMESPACE`）。
- `<directory>`：目标 Libra 仓库路径（工作树或 `.libra` 存储目录）。

## 示例

```sh
# 针对指定命名空间运行隐藏 upload-pack
libra --namespace=team-a upload-pack /path/to/repo

# 通过 GIT_NAMESPACE 环境变量执行 stdio 发现或拉取
GIT_NAMESPACE=foo/bar libra upload-pack /path/to/repo
```
