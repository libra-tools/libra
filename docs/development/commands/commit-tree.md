# commit-tree 命令开发设计

## 命令实现目标

lore.md §1.15（Git-plumbing 形态）：把既有 tree + parents + message 包成
commit **对象**，零 index/worktree/HEAD/ref 副作用；与
`update-index/write-tree/read-tree --index-file`（scratch 索引，
GIT_INDEX_FILE 等价物）合成离线修订组合环路。发布走 `update-ref`
（refs/heads 写入已受 1.13 protect/archive 策略守护）。

## 对比 Git 与兼容性

- 级别：`partial`。`-p` 可重复（重复告警忽略，父必须 load 为 commit）；
  `-m` 段落可重复 + `-F`（`-` = stdin）+ 裸管道 stdin；`-m`+`-F` 可混用但
  按组序拼接（argv 交错不保留——文档化差异）；消息字节与换行规则对齐 Git
  `builtin/commit-tree.c:60-90,140-145`：`-m` 经 `complete_line` 仅在非空且
  未以 `\n` 结尾时补单个 `\n`、多段 `-m` 之间直接追加 `\n` 而不先剥除前段
  尾随换行，`-F <file>` 与裸 stdin 原样读取不追加换行；`-F <file>` 采用非阻塞
  打开 + fd `is_file()` 校验拒绝 FIFO/设备/目录，所有消息来源共享 16 MiB
  累计上限；tree 操作数复用严格 tree-ish
  resolver，支持 commit/tag/ref 与 `^{tree}` 等 typed peel（Libra 超集）。
  签名身份与日期复用 `commit::create_commit_signatures`，已支持
  `GIT_AUTHOR_*`/`GIT_COMMITTER_*` 与 `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE`。
- 空消息与仅含空白的消息均与 Git plumbing 一致地接受并精确保留字节：零字节
  消息可来自裸空 stdin、`-m ""`、空 `-F -` 或空普通 `-F <file>`，raw object
  以 `\n\n` 头/体分隔符结束且分隔符后 0 字节；裸 `"\n"`、`"   \n"`、
  `-m "\n"` 与换行 `-F <file>` 同样保留各自原始消息体。有意差异：v1 恒不签名
  （git 此处尊重 commit.gpgsign——vault 签名为后续项；注意 `CS-02` 起 `libra init`
  不再默认写入 `vault.signing=true`，新仓库默认不签名下 porcelain 全签而
  plumbing 不签的不对称已文档化）；TTY 无消息源即 usage 错误（agent 安全：
  绝不挂起等输入）。

## 设计要点

- **消息序列化陷阱（审阅 must-fix）**：git-internal 的
  `Commit::to_data()` 在 committer 行后**不加分隔符**——头/体空行分隔必须是
  message 字段自身的前导 `\n`。与 porcelain 同走 `format_commit_msg(msg,
  None)`（= `"\n{msg}"`）。cat-file 断言钉住。潜在同源坑：
  `internal/ai/history.rs` 的三处 `Commit::new` 未走该包装（预先存在，
  记录于此，独立修复项）。
- 复用面：`read_tree::resolve_tree_ish`（pub(crate) 化）、
  `commit::create_commit_signatures`（pub(crate) 化）、`save_object`。
- `--index-file`：三命令的 Index::load/save 改道 scratch 路径；显式旗标 +
  文件缺失 = 空索引（write-tree 得 canonical empty tree——GIT_INDEX_FILE
  对齐）；对象仍写常规对象库（内容寻址，无副作用）。

## 延后（有因）

有状态 revision-tree handle（行文的另一形态；首个跨调用状态需
handle 生命周期/TTL 驱逐/授权设计轮；草图：
revision_tree_open/update/write/seal 覆于服务持有的 Index map）；
`mktree`（被 --index-file + write-tree 严格支配）；vault 签名 `-S`；
`LIBRA_INDEX_FILE` 全局 env（爆炸半径过大，逐命令旗标即
范围化等价物）；`run_libra_vcs` allowlist 扩容（安全面变更，
--index-file 落地后的候选项）。

## 实现历史

- 2026-07-03（lore.md Phase 1 / 1.15，Phase 1 收官）：初版 + 3 e2e。
- 2026-12-04（`CS-21` / #1032）：消息拼装对齐 Git `builtin/commit-tree.c:60-90,140-145`——单源 `-F <file>` 与裸 stdin 原样读取不追加 `\n`，`-m` 经 `complete_line` 补齐行尾且多段 `-m` 保留已有尾随换行（不再 `trim_end_matches('\n')`）；`-F <file>` 改为 `O_NONBLOCK` + 打开描述符 `is_file()` 校验并增加 16 MiB 累计上限。回归：`command::commit_tree_test::commit_tree_exact_message_bytes`（AC1–AC6）与 `command::commit_tree::tests::*`。
- 2026-12-19（`I1267-01` / #1267，本地补丁，验收未完成）：初版仅豁免零字节消息；07:00:08 UTC 主 Agent review 以 Git 2.52.0.windows.1 实跑结果纠正该设计，现删除整个空/空白消息拒绝 guard。裸空 stdin、`-m ""`、空 `-F -` 与空普通 `-F <file>` 由 `commit_tree_empty_message_routes` 检查 raw object 以 `\n\n` 结束且消息体为 0 字节；`commit_tree_whitespace_messages_preserve_exact_raw_bodies` 覆盖裸换行、裸空格加换行、`-m` 换行与 `-F` 换行的成功路径及精确消息体。共享 cleanup、porcelain `commit` 与 serializer 未改；所有 Cargo 聚焦测试仍由主 Agent 后续执行。

## 维护要求

- 新增消息路径必须经 `format_commit_msg`（前导 \n 分隔符不变量）；
  任何新的 ref 写入面须复用 update-ref/branch-reset 的策略守护。
