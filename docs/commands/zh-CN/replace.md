# `libra replace`

在读取对象时用另一个对象替换它 —— `git replace` 的一个聚焦子集。

## 用法

```
libra replace [-f] <object> <replacement>
libra replace -d <object>...
libra replace [-l] [<pattern>]
```

## 说明

一条替换记录表示：当要读取 `<object>` 时，改为返回 `<replacement>`。替换发生在对象加载层（`load_object`），因此经由它的所有读取者 —— `log`、`show`、`rev-parse` 的 peel 等 —— 都透明地遵守，而不只是某一个调用点。

- **创建**（`libra replace <object> <replacement>`）—— 记录替换。两个对象都必须存在；类型必须一致，除非用 `-f`。已存在的替换只有 `-f` 才覆盖。对象不能替换自己。
- **删除**（`-d <object>...`）—— 逐项删除替换。每个 `<object>` 都不做 peel 解析：任意对象类型的短 OID 均可，全长 40/64 位十六进制即使对象不存在也接受（以便删除仍存在的替换引用）。每成功一项输出 `Deleted replace ref '<oid>'`；无法解析或没有替换的项会被记录，后续项继续处理，全部处理完后以 `LBR-CLI-003`、退出码 128 失败（Git 此处退出码为 1，属有意差异）。
- **列出**（`libra replace` / `-l [<pattern>]`）—— 不带参数的裸 `libra replace` 默认进入 `-l` 列表模式（`CSN-03`）。每行打印一个被替换对象的 id（Git 的默认短格式），可按 `wildmatch` 模式过滤，模式对整个对象 id 做整名匹配（`*`、`?`、`[...]` 为通配符，默认模式为 `*`）。`--format=medium/long` 同时显示替换 oid 与类型；`-l` 最多接受一个模式。

替换存于 `refs/replace/<oid>`（或由 `GIT_REPLACE_REF_BASE` 指定的命名空间，默认 `refs/replace/`），并与 [`libra update-ref`](update-ref.md) 同步（`CSN-03`）。[`libra cat-file`](cat-file.md) 及对象读取层透明遵守替换解析，可通过全局 `--no-replace-objects` 或 `GIT_NO_REPLACE_OBJECTS=1` 关闭替换（`CSN-03`）。

## 选项

| 选项 | 说明 |
|------|------|
| `-f`, `--force` | 覆盖已存在的替换，并允许类型不一致。 |
| `-d`, `--delete` | 删除给定对象的替换。 |
| `-l`, `--list` | 列出被替换对象 id（可按 `<pattern>` 过滤）。 |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 成功。 |
| `128` | 不在仓库内、对象非法、删除不存在的替换、类型不一致而未加 `-f`、已存在替换而未加 `-f`，或 IO 错误。 |

## 示例

```bash
# 让历史在原位读到一个修订后的提交
libra replace <old-commit> <new-commit>
libra log         # 现在显示替换

libra replace -l                 # 列出被替换对象
libra replace -d <old-commit>    # 停止替换
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 创建 | `libra replace <o> <r>` | `git replace <o> <r>` |
| 删除 | `libra replace -d <o>` | `git replace -d <o>` |
| 列出 | `libra replace -l` | `git replace -l` |

差异与补充：替换使用 `refs/replace/`（可通过 `GIT_REPLACE_REF_BASE` 覆写）并与 `libra update-ref` 同步；裸 `libra replace` 默认 `-l`；全局 `--no-replace-objects` 与 `GIT_NO_REPLACE_OBJECTS` 在 `cat-file` 与对象读取层禁用替换解析（`CSN-03`）。`-l` 支持 `--format=short|medium|long` 且按整名 `wildmatch` 过滤；`--edit`、`--graft`、`--convert-graft-file` 已实现，graft 的目标/父提交会剥离 annotated tag 到 commit。

## Wave AH 补充说明（`LSD-15`）

- **全局 `GIT_REPLACE_REF_BASE` 命名空间（`#960`）**：`libra-core::internal::replace` 统一解析并校验 `GIT_REPLACE_REF_BASE`，在 `replace`、`load_object`、`log`、`show`、`cat-file`、`rev-parse`、`for-each-ref` 与 `update-ref` 全链路一致生效（`TC-1735`/`TC-1736`）。
