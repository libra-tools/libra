# `libra commit-tree`

Plumbing：从已有 tree 创建 commit 对象 — 不影响索引、工作树、HEAD 或 ref（lore.md §1.15）。

## 概要

```
libra commit-tree <tree> [-p <parent>]... [-m <paragraph>]... [-F <file>]...
```

## 说明

把一个 tree、parents 和 message 封装成 commit 对象，写入对象库，并打印 OID。除此之外不做任何更改：需要用 `libra update-ref` 显式发布结果（其 protect/archive 策略会保护 `refs/heads/*`）。结合 `update-index` / `write-tree` / `read-tree` 的 `--index-file` scratch 标志，可以闭合 Git 惯用的离工作树 revision composition 流程：

```bash
BLOB=$(libra hash-object -w --stdin < content)
libra update-index --index-file scratch.idx --add --cacheinfo "100644,$BLOB,path/file"
TREE=$(libra write-tree --index-file scratch.idx)
COMMIT=$(libra commit-tree "$TREE" -p HEAD -m "composed")
libra update-ref refs/heads/topic "$COMMIT"
```

`<tree>` 接受 tree OID；commit-ish/refs/tags 会 peel 到其 tree（这是已记录的 Libra 对 Git 的超集）。`-p` 可重复（保持顺序；重复 parent 会警告并忽略，类似 Git）；parent 必须能作为 commit 加载。message 来自可重复的 `-m` 段落、`-F` 文件（`-` = stdin）或裸管道 stdin；`-m` 与 `-F` 可组合（所有 `-m` 段落在前，然后是 `-F` — argv 交错顺序不保留，已记录）。消息字节与换行语义对齐 Git：每段 `-m` 原样追加并在未以换行结尾时补单个 `\n`，多段 `-m` 之间追加单个 `\n` 分隔且不先剥除已有尾随换行（例如 `-m $'a\n\n' -m b` 生成 `a\n\n\nb\n`）；`-F <file>`（`-` = stdin）与裸管道 stdin 原样读取、不追加尾随换行（若前面已有非空内容，则先追加单个 `\n` 分隔）。`-F <file>` 以非阻塞方式打开并校验为普通文件（遇到 FIFO、目录、socket 或设备立即拒绝而不阻塞），全部消息来源共享 16 MiB 累计大小上限。1.9/1.10 trailer block 会逐字节参与哈希；`--json` 输出 `{"commit": "<oid>"}`。

空 message 与仅含空白的 message 都会被接受并精确保留原始字节，与 Git plumbing 一致。零字节空 message 可使用裸空 stdin、`-m ""`、空 `-F -` stdin 或空普通 `-F <file>`；生成的 raw commit object 以头/体分隔符 `\n\n` 结束，分隔符后消息严格为 0 字节。裸 `"\n"`、`"   \n"` stdin、`-m "\n"` 与仅含换行的普通 `-F <file>` 也分别保留消息体 `0a`、`2020200a`、`0a` 与 `0a`。

## 与 Git 的有意差异

- v1 中 commit 永远不签名（git 在这里会遵守 `commit.gpgsign`）；vault 签名是已记录的后续项。
- 同时使用 `-m` 与 `-F` 时，所有 `-m` 段落先于 `-F` 拼接，不保留 argv 交错顺序。
- TTY 中没有 `-m`/`-F` 会成为用法错误，而不是交互式等待（agent-safe）。

## 退出码

| 代码 | 含义 |
|------|------|
| `0` | Commit 对象已写入；OID 已打印。 |
| `128` | 致命错误（tree/parent 无法解析、不在仓库中、写入失败）。 |
| `129` | 用法错误（TTY 中没有 message 来源或参数无效）。 |

## 示例

```bash
libra commit-tree $TREE -m 'root commit'
libra commit-tree $TREE -p HEAD -m subject -m 'Reviewed-by: Alice <a@e>'
echo msg | libra commit-tree $TREE -p A -p B
libra commit-tree HEAD -m 'same tree, new message'
```
