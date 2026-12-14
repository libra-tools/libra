# `libra mailinfo`

从一封纯文本 email patch 中提取 commit metadata、commit-message body 和
patch 文本。这是 `git mailinfo` 的小型、可脚本化子集，并与 `libra am`
共用同一个 parser。

## 用法

```text
libra mailinfo [--quoted-cr=<nowarn|warn|strip>] <MSG> <PATCH> < mail
```

`MSG` 和 `PATCH` 是输出文件路径；邮件固定从 stdin 读取，因此命令可以在
Libra 仓库外运行。

## 行为

输入上限为 64 MiB，必须是 UTF-8 single-part `text/plain`。支持 `7bit`、
`8bit`、`binary`、`quoted-printable` 和 `base64` transfer encoding；要求
`From:`、`Date:`、`Subject:`。parser 支持 folded header、UTF-8/US-ASCII
RFC 2047 B/Q encoded words、可选 mbox `From ` envelope、开头的
`[PATCH ...]` subject marker，以及标准 in-body `From:` override。

指定 `--quoted-cr=strip`（或在仓内按 `local → global → system`、仓外按
`global → system` 严格读取的 `mailinfo.quotedCr=strip`，CLI 显式值优先）时，
会删除 `quoted-printable` 与 `base64` 传输解码后行尾 CRLF 中的 CR，同时保留
LF 与行内独立 CR。配置与选项校验发生在暂存或替换 `MSG`/`PATCH` 之前，非法配置或
不支持的显式值（如 `warn`/`nowarn`）会 fail-closed 且不改写已有输出文件。未设置时
原样保留解码后的 CRLF 且不输出额外警告、不改变 `--quiet`/`--machine` 输出（相对
Git 默认 `warn` 的有意兼容差异，见 `DEFER-AM-01`）。

成功时：

- stdout 输出 `Author:`、`Email:`、清理后的 `Subject:` 和 `Date:`；
- `MSG` 只写入 `---` separator 之前的 decoded message body；非空 body
  以换行结束；
- `PATCH` 从 `---` separator 开始，包含 diffstat、`diff --git` patch 和
  尾部 signature block。

两个目标的 parent directory 必须已存在；解析 parent-directory alias 后必须
是不同文件；目标不能是 `-` 或 directory。完整输入和两个 temporary payload
都会在替换目标前完成校验与写入。每个目标都通过 atomic replace 发布，但两个
不同 filesystem path 无法组成一次跨文件原子 transaction。

## 输出控制

| 选项 | 含义 |
|---|---|
| `--quoted-cr=<action>` | 控制 `quoted-printable`/`base64` 解码后行尾 CRLF 的处理方式：`nowarn`（静默保留）、`warn`（保留并向 stderr 告警）或 `strip`（删除行尾 CR，保留 LF 与行内独立 CR）；覆盖 `mailinfo.quotedCr`，非法值 fail-closed（`SAA-01`）。 |
| `--quiet` | 写入 `MSG`/`PATCH`，不在 stdout 输出 metadata。 |
| `--json` / `--machine` | 在标准 JSON envelope 中输出 metadata、目标路径和字节数；仍会写文件。 |

JSON `data` 包含 `author`、`email`、`subject`、`date`、`message_path`、
`patch_path`、`message_bytes`、`patch_bytes`。

## 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 邮件解析成功，两个输出文件都已替换。 |
| `128` | 输入、encoding、header、patch 拆分、路径或文件 I/O 校验失败。 |
| `129` | 缺少或错误的输出参数。 |

## 示例

```bash
libra mailinfo message.txt patch.diff < 0001-fix.patch
libra --quiet mailinfo message.txt patch.diff < 0001-fix.patch
libra --json mailinfo message.txt patch.diff < 0001-fix.patch
```

## 当前限制

P2-02 最小 surface 不提供 Git `mailinfo` 的 `-k`、`-b`、`-m`、`-u`、
`--encoding`、`--scissors` 等选项，`--quoted-cr` / `mailinfo.quotedCr` 当前仅支持
`strip`（未设置时原样保留解码后的 CRLF 且不告警，而非 Git 默认的 `warn`）。通过 `encoding_rs` 支持通用 ICONV/WHATWG 字符集解码（覆盖原始 8-bit 正文与 RFC 2047 编码头，保留精确 Latin-1 `U+0000..=U+00FF` 映射，并对未知字符集 fail-closed 拒绝；`SAA-02`）。MIME multipart、attachment、未知 charset、多消息 mbox、binary patch，以及没有
`diff --git` section 的 patch 文本都会被拒绝。
