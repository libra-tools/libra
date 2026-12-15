# `libra multi-pack-index`

为现有的 pack 索引文件生成 Git 兼容的多包索引（`objects/pack/multi-pack-index`）。

## 语法

```sh
libra multi-pack-index [--object-dir <dir>] write
```

## 说明

multi-pack-index write creates pack/multi-pack-index

`libra multi-pack-index` 是隐藏管线命令，扫描 `objects/pack/` 下的 v1 与 v2 `.idx` 文件，并原子写出兼容 Git 的 MIDX v1 文件（`objects/pack/multi-pack-index`）。

支持范围与失败边界：

- 仅支持 SHA-1 仓库与 MIDX v1 格式；在 SHA-256 仓库上直接以非零退出并拒绝写入。
- 读取 v1 与 v2 `.idx`，并在写入前严格校验每个 `.idx` 的长度、表边界与 SHA-1 校验和；遇到被截断或损坏的 `.idx` 时以非零退出。
- 当 `objects/pack/` 中没有任何 `.idx` 文件时以非零退出。
- 不生成 bitmap、reverse-index 或 preferred-pack 块。

## 选项

- `--object-dir <dir>`：指定包含 `pack/` 的对象目录（默认 `.libra/objects`，必须解析到当前仓库的对象目录）。

## 示例

```sh
# 为当前仓库 objects/pack 下的所有 .idx 生成 multi-pack-index
libra multi-pack-index write

# 显式指定对象目录
libra multi-pack-index --object-dir .libra/objects write
```
