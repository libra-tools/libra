# `libra version`

输出 Libra 的版本身份，并可追加 Git 兼容工具所需的稳定默认值。

## 概要

```
libra version [--build-options]
```

该命令在仓库内外均可使用，不读取仓库、配置、对象数据库、索引或工作区。

## 说明

不带选项时，`version` 输出与 `libra -V` 相同的身份行：

```
libra <CARGO_PKG_VERSION>
```

指定 `--build-options` 时，在身份行后追加两个稳定的键值行：

```
libra <CARGO_PKG_VERSION>
default-hash: sha1
default-ref-storage-format: files
```

上游 Git `test-lib.sh` 可通过这些键探测二进制默认值。`default-ref-storage-format: files` 声明 Git 兼容的逻辑引用格式，不是 Libra 的 SQLite 或 Redb 存储后端名称。`default-hash: sha1` 不表示支持双哈希协商或 `compatObjectFormat` 互操作。

既有根选项保持不变：`libra -V` 只输出身份行，`libra --version` 还会输出 Libra 的 channel/storage 信息。

## 选项

| 选项 | 说明 |
|------|------|
| `--build-options` | 追加稳定的 `default-hash` 与 `default-ref-storage-format` 行。 |

这个文本兼容面没有新增 version 专属的结构化 JSON schema。

## 退出码

| 代码 | 含义 |
|------|------|
| `0` | 版本输出成功。 |
| `129` | 提供了未知选项或额外位置参数（`LBR-CLI-002`）。 |

## 示例

```bash
libra version
libra version --build-options

# 使用与上游 test-lib.sh 相同的逐行合同解析默认值。
libra version --build-options | sed -ne 's/^default-hash: //p'
libra version --build-options | sed -ne 's/^default-ref-storage-format: //p'
```

## 与 Git 对比

Git 提供 `git version [--build-options]`。Libra 支持版本查询以及固定上游测试框架所需的两个稳定默认键，但不宣称复现 Git 完整的平台、依赖、shell 路径、CPU 或构建提交元数据块。
