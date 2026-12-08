# `libra verify-commit`

校验一个或多个提交的 OpenPGP（GPG / 仓库 Vault）或 SSH 签名。

## 概要

```bash
libra verify-commit [OPTIONS] <COMMIT>...
```

## 说明

`libra verify-commit` 是一个只读 plumbing 命令，用于校验每个指定提交内嵌的密码学签名（`gpgsig` / `gpgsig-sha256`）。

- 配置了 `gpg.program` 时，OpenPGP 签名通过外部 GPG 校验；未配置时回退至仓库 Vault OpenPGP 公钥校验。
- SSH 签名（按 `-----BEGIN SSH SIGNATURE-----` 护甲识别）通过 `gpg.ssh.program` 结合 `gpg.ssh.allowedSignersFile`（带提交者时间戳 `-Overify-time` 与可选 `gpg.ssh.revocationFile`）校验。
- 传入多个 `<COMMIT>` 时按顺序逐一校验。即使前面某个提交不存在、未签名或签名无效，命令仍会继续校验其余参数，最终以退出码 `1` 结束。

相关命令：[`libra commit`](commit.md)（`-S` / `--gpg-sign`）、[`libra log`](log.md)（`--show-signature`）与 [`libra show`](show.md)（`--show-signature`）。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `<COMMIT>...` | | 要校验的一个或多个提交修订 | 必需 |
| `--raw` | | 将验签器原始状态输出（如 `[GNUPG:]` 状态行）打印到 stderr，替代人类可读诊断（与 `--no-raw` 末次生效） | 关闭 |
| `--no-raw` | | 输出人类可读的签名诊断而非原始状态行（与 `--raw` 末次生效） | 开启 |
| `--verbose` | `-v` | 校验前先向 stdout 打印已签名提交对象去除 `gpgsig`/`gpgsig-sha256` 后的原始内容（与 `--no-verbose` 末次生效） | 关闭 |
| `--no-verbose` | | 校验前不向 stdout 打印提交对象内容（与 `-v`/`--verbose` 末次生效） | 开启 |
| `--json` | `-J` | 输出结构化 JSON 验签结果 | 关闭 |
| `--machine` | | 以单行紧凑 NDJSON 输出结果（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |
| `--quiet` | `-q` | 抑制人类可读的 stdout/stderr 诊断输出（仍通过退出码返回验签结果） | 关闭 |

## 示例

```bash
libra verify-commit HEAD                        # 校验 HEAD 的签名
libra verify-commit --raw HEAD                  # 向 stderr 输出原始 GPG 状态行
libra verify-commit -v HEAD                     # 打印未签名提交内容并校验签名
libra verify-commit HEAD HEAD~1                 # 按顺序校验多个提交
libra --json verify-commit HEAD                 # 输出结构化 JSON 校验结果
```

## 人类可读输出

默认将验签器诊断信息（如 `gpg: Good signature from ...` 或 `Good "git" signature for ...`）以及警告输出到 stderr。指定 `--raw` 时向 stderr 输出原始状态行（如 `[GNUPG:] GOODSIG ...`）且不附加警告行。指定 `-v` / `--verbose` 时，对每个已签名提交会先将去除签名头后的原始提交载荷打印到 stdout，再向 stderr 输出验签结果。

当某个修订无法解析为提交时，向 stderr 打印：

```text
error: commit '<rev>' not found.
```

## 结构化输出

指定 `--json` 或 `--machine` 时输出统一 JSON 信封，包含总体 `verified` 字段与逐提交 `results[]`：

```json
{
  "ok": true,
  "command": "verify-commit",
  "data": {
    "verified": true,
    "results": [
      {
        "input": "HEAD",
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "verified": true,
        "status": "good",
        "signer": "Alice <alice@example.com>",
        "output": "gpg: Good signature from \"Alice <alice@example.com>\"\n",
        "raw_status": "[GNUPG:] GOODSIG ...\n"
      }
    ]
  }
}
```

每项结果字段：

- `input`：命令行传入的修订字符串。
- `commit`（可选）：解析后的完整提交 OID（`status` 为 `"not_found"` 时省略）。
- `verified`：布尔值，表示该提交签名是否通过校验。
- `status`：取值为 `"good"`、`"bad"`、`"unsigned"` 或 `"not_found"`。
- `signer`（可选）：从验签输出提取的签名者身份。
- `output`：人类可读验签输出（或未找到提交的错误信息）。
- `raw_status`（可选）：原始验签状态行（为空时省略）。
- `warnings`（可选）：非致命警告列表（为空时省略）。

若任一提交校验失败，仍会向 stdout 输出 `data.verified: false` 的 JSON 信封，并以退出码 `1` 退出。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 校验一个或多个提交 | `libra verify-commit <commit>...` | `git verify-commit <commit>...` | N/A |
| 原始状态输出 | `--raw` / `--no-raw` | `--raw` | N/A |
| 打印未签名提交内容 | `-v` / `--verbose` / `--no-verbose` | `-v` / `--verbose` | N/A |
| GPG 与 SSH 签名校验 | 支持（`gpg.program`、`gpg.ssh.*`、仓库 Vault OpenPGP 回退） | 支持 | N/A |
| 自定义 `--format` 输出 | 暂未暴露 | `--format` | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 所有提交均签名有效 | — | `0` |
| 任一提交未签名、签名无效或未找到 | —（输出诊断/JSON 后静默退出） | `1` |
| 未提供 `<COMMIT>` 参数 | `LBR-CLI-001` | `129` |
| 提交对象损坏无法加载 | `LBR-REPO-002` | `128` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |

## Wave AH 补充说明（`CSN-04`）

- **非 UTF-8 与 `encoding` 头提交验签（`#762`）**：直接基于原始提交载荷字节校验签名，完整保留 `encoding <charset>` 头与非 UTF-8 消息（`TC-0792`）。
