# `libra receive-pack`

隐藏的 Git wire protocol v0/v1 stdio 服务端 plumbing 命令，用于接收推送的 pack 并更新引用（支持 `--namespace` / `GIT_NAMESPACE` 命名空间隔离）。

## 语法

```sh
libra [--namespace=<path>] receive-pack <directory>
```

## 说明

`libra receive-pack` 是面向本地与 `ext::` 传输的隐藏 plumbing 命令。启用 `--namespace` 或 `GIT_NAMESPACE` 时，receive-pack applies namespace ref updates through report-status，将命名空间引用通过单引用 CAS 写入 SQLite `namespace_reference` 表，并在协议通告与 `report-status` 中保持客户端未加前缀的 refname（`refs/heads/...`、`refs/tags/...`）。

支持的能力与失败边界：

- 仅通告 `report-status delete-refs object-format=<kind>`，不通告 `atomic`；客户端请求未通告能力会在写盘前被拒绝。
- 在发出任何线协议输出或打开存储前解析 `--namespace` / `GIT_NAMESPACE`（`--namespace=""` 清空环境变量）。
- 先在 `PackInstallLock` 保护下校验并索引收到的 pack、确认目标对象存在，再逐引用重读并执行单引用 CAS。
- 广告后立即 EOF 或空 flush 包按只读发现处理，不写入任何状态。
- 对单条 pkt-line（65,520 字节）、命令段（16 MiB / 10,000 条）与 pack 流（1 GiB）施加严格上限。

## 选项

- `--namespace=<path>`：全局隐藏命名空间覆写（`--namespace=""` 清空 `GIT_NAMESPACE`）。
- `<directory>`：目标 Libra 仓库路径（工作树或 `.libra` 存储目录）。

## 示例

```sh
# 针对指定命名空间运行隐藏 receive-pack
libra --namespace=team-a receive-pack /path/to/repo

# 通过 GIT_NAMESPACE 环境变量执行 stdio 发现或推送
GIT_NAMESPACE=foo/bar libra receive-pack /path/to/repo
```
