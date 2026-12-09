# `libra mktag`

对标签对象文本执行额外校验并写入对象库（对应 `git mktag`）。

## 概要

```bash
libra mktag [OPTIONS]
```

## 说明

`libra mktag` 从标准输入读取原始 tag 对象文本（上限 `16 MiB`），校验头部结构并在默认 `--strict` 模式下执行 Git fsck 校验及目标对象校验，将原始字节原样写入仓库对象库并向 stdout 打印生成的 tag 对象 ID。

- 在默认 `--strict` 模式下：强制校验基本框架（`object <oid>`、`type <commit|tree|blob|tag>`、`tag <name>`、头部无 NUL 字节及正文分隔）、按 `git check-ref-format` 校验标签名、校验 `tagger <ident>` 身份与时间戳（`fsck_ident`）、拒绝未知额外头部字段，并验证目标对象存在于本地对象库且类型与 `type` 字段一致。
- 在 `--no-strict` 模式下：保留基本框架校验，同时关闭严格 `fsck` 身份/标签名检查以及目标对象存在性/类型校验（非 `--quiet` 时向 stderr 打印警告），用于兼容宽松或 `t6050-replace` 场景。
- `--strict` 与 `--no-strict` 按命令行最后出现者生效。
- 原样保留原始字节进行哈希与落盘，在 SHA-1、SHA-256、BLAKE3 与 SQLite/Redb 双后端下与 `git mktag` 产出完全一致的 OID。

相关命令：[`libra tag`](tag.md)、[`libra hash-object`](hash-object.md) 与 [`libra verify-commit`](verify-commit.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `--strict` | | 对标签头部与目标对象启用严格校验 | 开启（默认） |
| `--no-strict` | | 关闭严格 fsck 头部检查与目标对象存在性/类型校验 | 关闭 |
| `-q, --quiet` | `-q` | 抑制标准 stdout 输出，保留 stderr 上的警告与错误 | 关闭 |
| `--json` | `-J` | 向 stdout 输出结构化 JSON 信封（`pretty`、`compact`、`ndjson`） | 关闭 |
| `--machine` | | 严格机器模式 NDJSON 输出（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
# 从标准输入校验并写入 tag 对象
libra mktag < tag.txt

# 跳过严格 fsck 与目标对象存在性校验
libra mktag --no-strict < tag.txt

# 同时传入时以最后出现的标志为准
libra mktag --no-strict --strict < tag.txt

# 输出包含新创建 tag OID 的结构化 JSON
libra --json mktag < tag.txt
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出统一信封：

```json
{
  "ok": true,
  "command": "mktag",
  "data": {
    "tag": "d6602ec5194c87b0fc87103ca4d67251c76f233a"
  }
}
```

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 从 stdin 读取原始 tag 文本并写入 OID | `libra mktag` | `git mktag` | N/A |
| `--strict`（默认）fsck 与目标对象校验 | 支持 | 支持 | N/A |
| `--no-strict` 宽松创建（`t6050-replace`） | 支持 | 支持 | N/A |
| SHA-1/SHA-256 原样字节哈希 | 支持（含 BLAKE3） | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| tag 对象校验并通过并写入成功 | — | `0` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 标签头格式非法或未通过 `--strict` `fsck` / `tagger` / 标签名校验 | `LBR-CLI-002` | `128` |
| 严格模式下目标对象不存在 | `LBR-CLI-003` | `128` |
| 目标对象类型不匹配或对象损坏 | `LBR-REPO-002` | `128` |
| 标准输入读取失败或超出 16 MiB 上限 | `LBR-IO-001` | `128` |
| 写入 tag 对象失败 | `LBR-IO-002` | `128` |
