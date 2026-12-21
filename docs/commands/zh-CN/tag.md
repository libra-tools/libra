# `libra tag`

创建、列出或删除标签。

## 概要

```
libra tag [<name> [<object>]] [-a] [-m <message> | -F <file>] [-e] [--trailer <token>[(=|:)<value>]]... [-f] [--create-reflog | --no-create-reflog] [-s | -u <key-id>]
libra tag [-l]... [-i] [-n[<num>]] [--points-at [<object>]] [--contains <commit>] [--merged <commit>] [--sort <key>]... [--no-sort] [--format=<format>] [--omit-empty] [--column[=<mode>]] [<pattern>...]
libra tag -v [--format=<format>] [--omit-empty] [<name>...]
libra tag -d [<name>...]
```

## 说明

`libra tag` 管理轻量标签和附注标签。轻量标签只是指向对象（通常是提交）的具名指针，而附注标签会存储带有消息、打标签者身份和时间戳的完整标签对象。

不带参数（或带 `-l`）时，命令列出所有标签。给出名称时，它会在 HEAD 处创建新标签；同时给出 `<object>` 时则在该对象上创建（`libra tag v1.0 HEAD~1`、`libra tag tree-tag HEAD^{tree}`、`libra tag blob-tag HEAD:README.md`）。`<object>` 接受任意 commit、tree、blob 或另一个标签（含指向 tree/blob 的标签），并与 Git 一样**不 peel** 地记录：给出附注标签名时，新标签指向该标签对象（附注或签名标签由此成为嵌套标签，轻量标签则只是该标签对象的另一个名字）；对非提交对象创建的附注/签名标签会记录 `type blob` 或 `type tree` 头（启用标签 reflog 时记录 Git 风格 `tagging <7-hex> (blob/tree object)`）。若要标记附注标签所指的目标对象，用 `<tag>^{}`（`libra tag v1.0-commit 'v1.0^{}'`）。给出 `<object>` 时不读取 HEAD，因此在未诞生的分支上也能打标签。目标在读取 `-F` 文件、打开编辑器以及写入任何标签引用或标签对象之前解析并校验标签链完整无环，无效或损坏目标不会留下新的标签引用或标签对象。添加 `-a`/`--annotate`、`-m <message>` 或 `-F <file>`（从文件或 `-` 表示 stdin 读取消息）会创建附注标签，而不是轻量标签；单独使用 `-a` 会打开编辑器，`-e`/`--edit` 在编辑器中撰写消息（有 `-m`/`-F` 时预填）。与 `-d`/`-l`/`-v` 组合时，`-a` 为用法错误。`-f` 标志允许覆盖同名已有标签。

标签引用与分支引用一起存储在 SQLite 数据库中，提供相同的事务保证。当启用标签 reflog（`--create-reflog`、`core.logAllRefUpdates=always`，或更新已有 reflog 的标签）时，`refs/tags/<name>` 的 reflog 行与标签引用在同一数据库事务内原子写入（不存在平面文件 `.git/logs/refs/tags/<name>`；可用 `libra reflog show refs/tags/<name>` 查看）。与 Git 的有意差异：使用 `libra reflog expire --expire=all refs/tags/<name>` 清空标签 reflog 后，SQLite 中不保留空的日志文件标记行，因此后续不带 `--create-reflog` 且未配置 `core.logAllRefUpdates=always` 的 `libra tag -f` 不会自动再写入 reflog。若需降级到不支持在 `reflog show` 中读取附注标签 OID 的旧版 Libra，请先执行 `libra reflog expire --expire=all refs/tags/<name>`（注意：这会删除标签 reflog 历史）。

列表形态（`-l`、`-n`、`--contains`、`--no-contains`、`--points-at`、`--merged`、`--no-merged`，或无位置参数）以及 `--verify` / `-v` 不会写入 Operation v2 记录。`--sort`、`--column` 与 `--no-column` 不再隐含列表模式——`libra tag --sort=<k> <name>` 与 `libra tag --column <name>` 现在会创建 tag（与 Git 一致），按模式列表请加 `-l`（`libra tag -l --sort=<k> <pattern>`）。创建或删除标签仍各记录一笔（`libra op log --command tag`）。

## 选项

| 标志 | 长选项 | 值 | 说明 |
|------|------|-------|-------------|
| | `<name>` / `<pattern>...` | 位置参数（可选） | 创建、删除或验证时的标签名；列表模式下为一个或多个 glob 模式（给出多个模式时取并集，命中任一模式即列出）。创建时按 Git `check-ref-format` 规则校验标签名（非空、不得以 `-` 开头、不得为 `HEAD`，且 `refs/tags/<name>` 合法），该校验先于目标解析、读文件、启动编辑器或写入任何对象 |
| | `<object>` | 位置参数（可选） | 新标签指向的对象（默认 HEAD）：任意 commit、tree、blob 或 tag（含指向 tree/blob 的标签），不 peel 地记录——给出附注标签名时新标签指向该标签对象（要其解引目标用 `<tag>^{}`）。只在创建标签时有效；创建模式超过两个位置参数时报错 `too many arguments` |
| `-l` | `--list` | | 列出匹配可选 `<pattern>...` 的标签（可重复给出；多个模式取并集） |
| `-d` | `--delete` | | 删除零个或多个具名标签（在单次原子批处理中删除全部已找到的标签；零个名字时成功且无输出；缺失名字逐个报 `error: tag '<name>' not found.` 并退出 1，不阻止其余已找到标签的删除；重复的已有标签名会以退出 1 拒绝整批且一个都不删） |
| `-a` | `--annotate` | | 创建附注标签。单独使用时打开编辑器（清理后为空则中止且不写 ref）。与 `-m`/`-F`/`-e` 组合时创建附注标签；与 `-d`/`-l`/`-v` 组合为用法错误。 |
| `-m` | `--message` | `<msg>` | 使用给定消息创建附注标签 |
| `-F` | `--file` | `<file>` | 创建附注标签，从文件读取消息（`-` 表示 stdin）。与 `-m` 互斥。 |
| `-e` | `--edit` | | 打开编辑器撰写或编辑附注标签消息。有 `-m`/`-F` 时编辑器以该消息预填，否则撰写新消息。单独使用 `-a` 走同一编辑器路径。注释行被剥离；结果为空则中止。 |
| | `--trailer` | `<token>[(=|:)<value>]` | 向附注标签消息追加 trailer 行（可重复给出；隐含附注标签）。按 Git `trailer.c` token 文法规范化（首字符起由 ASCII 字母数字与 `-` 构成 token，其后允许空白再接 `=` 或 `:` 切分为 `<token>: <value>`，值为空时写作 `<token>:`；首字符为空白或分隔符前含其它字符时，整串去首尾空白作为 token 且值为空）。全部 `--trailer` 参数在任何写入与编辑器启动前校验（空串报 `empty --trailer argument`，分隔符在首位报 `invalid trailer '<arg>': missing key before separator`）。按 `append_trailers` 规则并入既有 trailer 块或另起一段；未提供 `-m`/`-F` 或同时给出 `-e` 时进入编辑器模板。不支持 `trailer.<token>.*` 配置。 |
| `-f` | `--force` | | 覆盖已有标签。未指定 `-f` 时，已存在检查先于读取 `-F` 消息文件与启动编辑器执行（已有标签立即报错而不启动编辑器）。使用 `-f` 走编辑器且未给 `-m`/`-F` 时，若被覆盖的是附注标签，会先用其经 `tag_message_without_signature` 剥离签名块后的正文预填编辑器模板，不改动即沿用原正文；被覆盖的是轻量标签时模板为空。覆盖导致 ref 值改变时，人类可读输出改为 `Updated tag '<name>' (was <旧值 7 位缩写>)`（ref 值不变时保留既有 `Created … tag …` 行；`--json` 结构不变）。 |
| `-n` | `--n-lines` | `[<num>]` | 列出时显示的附注行数（`-n[<num>]` / `--n-lines[=<num>]`：值须紧贴，单独 `-n` 默认 1，`-n0` 只显示名称）。迁移提示：`-n 2` 现在把 `2` 当作 pattern，请写 `-n2` |
| `-i` | `--ignore-case` | | 列表模式下对通配符模式匹配与排序按 ASCII 大小写不敏感处理（仅在列表模式生效，创建模式下忽略） |
| | `--create-reflog` | | 创建或覆盖标签时在 `refs/tags/<name>` 写入 reflog 记录（配置 `core.logAllRefUpdates=always` 或该标签已有 reflog 时也会自动记录）。`-f` 覆盖为相同目标 OID 时既不写 ref 也不写 reflog；删除标签会原子清理对应 reflog 行。 |
| | `--no-create-reflog` | | 撤销命令行上先前的 `--create-reflog`（最后出现者生效）；不覆盖 `core.logAllRefUpdates=always` 或标签既有 reflog。 |
| | `--column` | `[options]` | 以多列布局列出标签。逗号/空格分隔的选项：启用 `always`/`auto`/`never`（缺省 = `always`）、填充顺序 `column`（自上而下，默认）/ `row`（自左而右）/ `plain`（单列）、列宽 `dense`（每列自适应）/ `nodense`（等宽，默认）。列表模式下会依次读取 `column.ui` 与 `column.tag` 配置默认（在 `-n` 与 `--json` 下同样校验合法性），再与命令行 `--column`/`--no-column` 合并（`row`/`column`/`plain` 等布局词隐含 `always`，单独的 `dense`/`nodense` 保留既有启用状态）。与 `git tag --column` 字节一致。命令行 `--column` 不能与 `-n` 同用；在 `-n` 下配置的 `column.ui`/`column.tag` 经校验后被忽略，保持 `-n` 列表格式。 |
| | `--no-column` | | 不以多列布局列出标签（等价于 `--column=never`），撤销先前的 `--column`（最后出现者生效）。标签默认每行一个，故单独使用时为 no-op。 |
| | `--points-at` | `[<object>]` | 只列出指向给定对象的标签（省略值时默认为 `HEAD`）；隐含列表模式。可重复给出（取并集）。参数本身不 peel——给出附注标签名时只匹配该标签对象及指向它的嵌套标签（要匹配其提交请写 `<tag>^{}`），并接受树或 blob 对象。只要标签的 ref 值或沿其标签链上的任一对象命中集合，即列出该标签。 |
| | `--contains` | `<commit>` | 只列出 tip 以 `<commit>` 为祖先的标签。每个标签沿整条标签链完全 peel（标签的标签 peel 到最终提交）；链终点为 tree 或 blob 的标签不参与该过滤。 |
| | `--no-contains` | `<commit>` | 只列出 tip 不以 `<commit>` 为祖先的标签。每个标签沿整条标签链完全 peel（标签的标签 peel 到最终提交）；链终点为 tree 或 blob 的标签不参与该过滤。 |
| | `--merged` | `<commit>` | 只列出可从 `<commit>` 到达的标签。每个标签沿整条标签链完全 peel（标签的标签 peel 到最终提交）；链终点为 tree 或 blob 的标签不参与该过滤。 |
| | `--no-merged` | `<commit>` | 只列出不可从 `<commit>` 到达的标签。每个标签沿整条标签链完全 peel（标签的标签 peel 到最终提交）；链终点为 tree 或 blob 的标签不参与该过滤。 |
| | `--sort` | `<key>` | 按键排序列表（`refname`、`-refname`、`creatordate`、`-creatordate`、`objecttype`、`-objecttype`、`version:refname`、`-version:refname`、`v:refname`、`-v:refname`、`version:tag`、`-version:tag`、`v:tag`、`-v:tag`——`creatordate` 以对象哈希序近似；附注标签的 `objecttype` 为 `tag`，轻量标签为其目标对象类型如 `commit`；`version:refname`/`v:refname` 与 `version:tag`/`v:tag` 使用 Git `versioncmp` 状态机比较标签名或附注标签的 `tag` 头——轻量标签为空串，不支持 `versionsort.suffix`/`versionsort.prereleaseSuffix` 配置）。可重复给出：最后一个键为主键，前面的键按序破平，全部相等时按 `refname` 升序兜底（不受 `-` 影响；`-i` 作用于字符串键与兜底，不作用于版本键）。配置的 `tag.sort`（严格 local → global → system 级联；重复配置值取胜出 scope 最后一个）排在命令行 `--sort` 键之前，除非被 `--no-sort` 清空；无效配置值以 `LBR-CLI-002`（`error: bad config value '<v>' for 'tag.sort'`）、不可读配置库以 `LBR-IO-001` 在任何列表输出前 fail-closed（schema 更新的全局库跳过并发一次警告，见 `LBR-CONFIG-001`）。有意差异：配置 `tag.sort` 只在列表模式读取与校验，不影响创建或删除 |
| | `--no-sort` | | 清空此前命令行给出的全部 `--sort` 键与已配置的 `tag.sort`（其后再给 `--sort` 会重新追加） |
| | `--format` | `<format>` | 复用 [`for-each-ref`](for-each-ref.md) 格式引擎渲染列表或 `-v` 验证输出（支持 `%(refname)`、`%(refname:short)`、`%(objecttype)`、`%(*objecttype)`、`%(if)`…`%(end)`、`%(color:...)` 等 atom；尚未支持 `%(trailers)`、`%(ahead-behind:…)`、`%(tag)` 等 atom，会以 `error: unsupported for-each-ref format atom`、`LBR-CLI-002`、退出码 129 拒绝）。在枚举或验证标签前校验格式（无匹配或 `-v` 无名字时同样报错）；优先于 `-n`，可与 `--column` 组合，颜色由全局 `--color` 控制；验证模式中替代 `Good signature for tag '<name>'`；不改变模式（创建与删除时忽略），`--json` 忽略 `--format`。 |
| | `--omit-empty` | | 跳过经 `--format` 渲染为空字符串的标签行（不输出空行）。 |
| `-s` | `--sign` | | 优先使用已配置的外部 GPG（`gpg.program`、`GNUPGHOME`、`user.signingkey`）或 SSH（`gpg.format=ssh`）签名附注标签，未配置外部签名时回退至仓库 vault PGP 密钥。隐含附注标签（支持 `-m`、`-F` 或编辑器）。 |
| `-u` | `--local-user` | `<key-id>` | 隐含 `-s`/`--sign`，使用指定 `<key-id>` 通过外部 GPG/SSH 签名（未配置外部签名时回退至 vault PGP），即使同时出现 `--no-sign` 仍执行签名。 |
| | `--no-sign` | | 不签名标签，撤销先前的 `-s`/`--sign`（命令行最后出现者生效；不覆盖 `-u`/`--local-user`）。标签默认不签名，故单独使用时为 no-op。 |
| `-v` | `--verify` | `[<name>...]` | 验证零个或多个具名附注标签的签名：配置外部 GPG/SSH 时走外部验签（缺失 `GNUPGHOME` keyring 或无效密钥时 fail-closed），否则走仓库 vault PGP 验签（零个名字时成功且无输出；良好签名输出 `Good signature for tag '<name>'`，失败按 `error:` 行报告并在任一失败时退出 1）。 |

### 标志示例

```bash
# 在 HEAD 创建轻量标签
libra tag v1.0

# 在指定提交（而非 HEAD）上打标签
libra tag v1.0 HEAD~1

# 在另一分支的顶端创建附注标签
libra tag -m "Release v1.1" v1.1 side

# 创建带消息的附注标签
libra tag -a -m "Release v1.1" v1.1
libra tag -m "Release v1.1" v1.1

# 从文件（或 stdin，用 -）读取消息创建附注标签
libra tag -F release-notes.txt v1.1
libra log -1 --format=%B | libra tag -F - v1.1

# 强制覆盖已有标签
libra tag -f v1.0

# 把已有标签移到另一个提交
libra tag -f v1.0 HEAD~1

# 标记附注标签所指的提交，而不是标签对象
libra tag v1.0-commit 'v1.0^{}'

# 列出所有标签
libra tag -l

# 列出标签并预览附注（2 行）
libra tag -l -n2

# 删除标签
libra tag -d v1.0

# 面向代理的 JSON 输出
libra tag --json v1.0
```

## 常用命令

```bash
libra tag v1.0                        # 在 HEAD 创建轻量标签
libra tag v1.0 HEAD~1                 # 在指定提交（而非 HEAD）上打标签
libra tag -m "Release v1.1" v1.1 side  # 在分支 side 的顶端创建附注标签
libra tag -f v1.0 HEAD~1              # 把已有标签移到另一个提交
libra tag -a -m "Release v1.1" v1.1   # 创建附注标签
libra tag -m "Release v1.1" v1.1      # 创建附注标签
libra tag -l -n2                      # 列出标签，最多显示 2 行附注
libra tag -d v1.0                     # 删除标签
libra tag --json v1.0                 # 面向代理的结构化 JSON 输出
```

## 人类可读输出

- `libra tag -l`：打印标签列表，每行一个；使用 `-n[<num>]`（`<num> > 0`）时名称按显示宽度左填至 15 列加 1 个空格，续行缩进 4 格并保留空行，且去除尾部签名块与提交 `gpgsig` 头（对齐 Git `%(align:15)%(refname:lstrip=2)%(end) %(contents:lines=N)`）
- `libra tag v1.0`：`Created lightweight tag 'v1.0' at abc1234`
- `libra tag v1.0 HEAD~1`：`Created lightweight tag 'v1.0' at <HEAD~1 的短 id>`
- `libra tag -m "msg" v1.0`：`Created annotated tag 'v1.0' at abc1234`
- `libra tag -f v1.0 HEAD~1`（ref 值变化时）：`Updated tag 'v1.0' (was abc1234)`（ref 值不变时保留既有 `Created lightweight/annotated tag 'v1.0' at abc1234`）
- `libra tag -d v1.0`：`Deleted tag 'v1.0' (was abc1234)`
- 默认创建路径保留当前人类可读输出

成功创建**附注标签**，且其直接目标是另一个标签时，Libra 会向 stderr 写入嵌套标签提示。未设置 `advice.nestedTag`（默认）时，提示为：

```text
hint: You have created a nested tag. The object referred to by your new tag is
hint: already a tag. If you meant to tag the object that it points to, use:
hint:
hint: 	git tag -f nested annotated^{}
hint: Disable this message with "git config set advice.nestedTag false"
```

命令行中 `hint: ` 后包含一个制表符。无论持久设置还是通过 `-c` 显式设置 `advice.nestedTag=true`，都会输出同样的前四行，但省略最后的 Disable 行。可用 `libra config set advice.nestedTag false` 持久关闭，或用 `libra -c advice.nestedTag=false tag ...` 只关闭当前命令；`-c` 优先于持久配置。轻量嵌套标签、非标签目标、`annotated^{}` 等显式 peel 的目标、创建失败、`--json` 和 `--quiet` 均不输出此提示。既有 stdout 成功确认和 JSON 创建 schema 保持不变。

## 结构化输出（JSON 示例）

`--json` / `--machine` 使用 `action` 区分操作：

创建标签：

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "create",
    "name": "v1.0",
    "hash": "abc123...",
    "tag_type": "lightweight",
    "message": null
  }
}
```

显式给出目标时（`libra tag --json v1.0 HEAD~1`）信封相同：轻量标签的 `hash` 为目标对象，附注标签的 `hash` 为新标签对象。

创建附注标签：

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "create",
    "name": "v1.1",
    "hash": "abc123...",
    "tag_type": "annotated",
    "message": "Release v1.1"
  }
}
```

列出标签：

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "list",
    "tags": [
      { "name": "v1.0", "hash": "abc123...", "tag_type": "lightweight", "message": null },
      { "name": "v1.1", "hash": "def456...", "tag_type": "annotated", "message": "Release v1.1" }
    ]
  }
}
```

删除标签：

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "delete",
    "name": "v1.0",
    "hash": "abc123...",
    "tags": [
      { "name": "v1.0", "hash": "abc123..." }
    ]
  }
}
```

`action=list` 返回 `tags` 数组；`action=delete` 始终返回 `tags` 数组（零个名字时为 `[]`），并在恰好删除一个标签时作为兼容窗口继续保留顶层 `name` 和 `hash` 字段。`action=verify` 同样始终返回 `tags` 数组（`{ "name", "good": true }`，零个名字时为 `[]`），并在恰好验证一个标签时作为兼容窗口保留顶层 `name` 与 `good` 字段。对于格式异常标签引用的恢复性删除，当存储目标缺失时，`hash` 可以为 `null`。

## 设计理由

### 为什么用 vault PGP 而不是 Git GPG 签名？

Git 的 `--sign` 用 GPG 生成嵌入标签对象的内联 PGP 签名。Libra **支持** `-s`/`--sign`，但通过 **vault PGP 密钥**而非每个开发者本地的 GPG keyring：

- **GPG 密钥管理脆弱**：开发者经常丢失密钥、让密钥过期，或误配置 gpg-agent，导致签名工作流损坏。在 CI/CD 环境中，安全管理 GPG keyring 是运维负担。
- **基于 Vault 的签名是预期路径**：Libra 架构围绕基于 vault 的签名模型设计（见 `libra init` 上的 `--vault`），加密操作委托给安全密钥存储，而不是要求每个开发者维护本地 GPG 密钥。这种方式集中信任并简化密钥轮换。
- **通过 SQLite 保证标签完整性**：因为标签引用位于事务数据库而不是 loose 文件中，GPG 签名原本要缓解的篡改表面已经降低。未经授权的引用修改需要数据库访问，而不只是文件系统写入。

`-s`/`--sign` 隐含附注标签，支持 `-m`、`-F` 以及无消息时走编辑器；`-u`/`--local-user <key-id>` 隐含 `-s`（即使同时给出 `--no-sign` 仍签名），`<key-id>` 仅为兼容而接受并忽略。`--no-sign` 撤销先前的 `-s`/`--sign`（最后出现者生效）；标签默认不签名，故单独使用时为 no-op。Libra 有意**不读取** `GNUPGHOME`、`user.signingkey` 与 `gpg.program`，签名与验签全部仅通过仓库 vault 完成，签名失败只来自 vault 状态（如缺少 unseal key），不与 `git tag -v` 互操作。

### --verify

`-v`/`--verify` 接受零个或多个标签名，按命令行顺序逐个验证其 vault PGP 签名且不写入任何仓库状态。零个名字时以 0 退出且无输出；每个验证通过的标签在 stdout 打印 `Good signature for tag '<name>'`；若任一标签验证失败（缺失 `error: tag '<name>' not found.`、非附注 `error: tag '<name>' is not an annotated tag`、未签名 `error: tag '<name>' is not signed` 或坏签名 `error: tag '<name>' has a bad signature`），仍会继续验证后续名字，按顺序把每条 `error:` 行输出到 stderr，在结构化错误中附带 `details.verified` 与 `details.failed`，并以退出码 1 结束。验证使用本仓库曾配置过的公钥允许列表（活动、生成、历史），避免了 Git 中 `git tag -v` 因签名者公钥不在本地 keyring 而令人困惑地失败的情况。

吊销与过期按**签名自身的创建时刻**判定：密钥仍有效时签出的标签继续可验证；而在密钥被吊销或过期之后签出的签名会被拒绝。

### 为什么区分轻量标签和附注标签？

Libra 保留 Git 的两层标签模型，以保持磁盘格式兼容。轻量标签是简单 ref 指针（适合临时标记），而附注标签存储对发布有用的元数据。消息来源是开关：提供 `-a`、`-m`、`-F` 或 `-e`（在编辑器中撰写消息）时创建附注标签，都不提供时创建轻量标签。单独使用 `-a` 会打开编辑器，与 `git tag -a` 一致。

## 参数对比：Libra vs Git vs jj

| 功能 | Git | Libra | jj |
|---------|-----|-------|----|
| 创建轻量标签 | `git tag <name>` | `libra tag <name>` | `jj tag create <name>` |
| 在指定对象上打标签 | `git tag <name> <object>` | `libra tag <name> <object>`（不 peel；支持 commit、tree、blob 与嵌套标签） | `jj tag set <name> -r <rev>` |
| 创建附注标签 | `git tag -a -m "msg" <name>` | `libra tag -a -m "msg" <name>`（或 `-m` / `-F` / `-e`） | 不支持（仅轻量） |
| 从文件读取附注消息 | `git tag -F <file> <name>` | `libra tag -F <file> <name>`（`-` 表示 stdin） | N/A |
| 编辑器编辑消息 | `git tag -e <name>`（配合 `-a`/`-m`/`-F`） | `libra tag -a <name>` 或 `libra tag -e <name>`（撰写附注消息；`-m`/`-F` 预填） | N/A |
| 列出标签 | `git tag -l` | `libra tag -l` | `jj tag list` |
| 带消息列出 | `git tag -l -n3` | `libra tag -l -n 3` | N/A |
| 多列布局 | `git tag --column[=<options>]` | `libra tag --column[=<options>]`（always/auto/never + column/row/plain + dense/nodense；`--no-column` 撤销） | N/A |
| 删除 | `git tag -d <name>` | `libra tag -d <name>` | `jj tag delete <name>` |
| 强制覆盖 | `git tag -f <name>` | `libra tag -f <name>` | `jj tag create <name>`（总是覆盖） |
| 签名标签 | `git tag -s <name>` / `-u <key-id>` | `libra tag -s <name>` / `-u <key-id>`（支持外部 GPG/SSH 签名，未配置时回退 vault PGP） | N/A |
| 验证标签 | `git tag -v [<name>...]` | `libra tag -v [<name>...]`（支持外部 GPG/SSH 与 vault PGP 验签） | N/A |
| 结构化输出 | 无 | `--json` / `--machine` | `--template` |

## 错误处理

| 场景 | 错误码 | 提示 |
|----------|-----------|------|
| 标签已存在 | `LBR-CONFLICT-002` | "delete it first with 'libra tag -d <name>'." |
| HEAD 没有可打标签的提交 | `LBR-REPO-003` | "create a commit first before tagging HEAD." |
| `<object>` 无法解析（名字不存在、短 id 有歧义，或完整 id 对应的对象不存在）："Failed to resolve '<object>' as a valid ref." | `LBR-CLI-003` | "use 'libra log --oneline' to see available commits."（退出码 129；Git 退出 128——名字不存在时文案相同，短 id 歧义时先列出候选再给同一行，完整 id 对应的对象不存在时则在之后以 `cannot update ref … nonexistent object` 或 `bad object type.` 失败） |
| 验证失败（`error: tag '<name>' not found.`、`error: tag '<name>' is not an annotated tag`、`error: tag '<name>' is not signed` 或 `error: tag '<name>' has a bad signature`） | `LBR-CLI-003`（缺失/非附注/未签名）或 `LBR-CONFLICT-002`（坏签名） | --（退出码 1；按顺序继续验证其余名字并在 `details.verified` / `details.failed` 中汇总） |
| 创建模式超过两个位置参数（`libra tag a b c`）："too many arguments" | `LBR-CLI-002` | --（`fatal: too many arguments`，退出码 129；Git 退出码 128） |
| `<commit>` 经由未诞生的 HEAD（`HEAD`、`@`、`HEAD~1`）："Cannot create tag: HEAD does not point to a commit" | `LBR-REPO-003` | "create a commit first before tagging HEAD."（退出码 128，与 Git 相同） |
| `<commit>` 无法读取："failed to resolve '<commit>': the object store could not be read" | `LBR-IO-001` | "check that the repository is readable and retry."（退出码 128） |
| `<commit>` 的对象图损坏（如标签的目标缺失）："failed to resolve '<commit>': its object graph is corrupt or incomplete" | `LBR-REPO-002` | "run 'libra fsck' to inspect missing objects."（退出码 128） |
| 删除时标签未找到（`error: tag '<name>' not found.`） | `LBR-CLI-003` | --（退出码 1，与 Git 相同；缺失名字不阻止其余已有标签删除，`details.deleted` 列出已删除项，`details.not_found` 列出缺失项） |
| 删除时重复的已有标签名（`error: could not delete references: multiple updates for ref 'refs/tags/<name>' not allowed`） | `LBR-CLI-002` | --（退出码 1；整批拒绝且一个都不删，`details.duplicates` 列出重复项） |
| 无法解析的 `--points-at` 对象（`error: malformed object name '<x>'`） | `LBR-CLI-003` | --（退出码 129，与 Git 一致） |
| 无法解析的 `--contains`/`--no-contains`/`--merged`/`--no-merged` 对象（`fatal: not a valid object name: '<x>'`） | `LBR-CLI-003` | "use 'libra log --oneline' to see available commits." |
| --message/--file/--edit/--annotate/--trailer/--sign/--local-user/--force 缺少标签名 | `LBR-CLI-002` | "use 'libra tag <name>' to create or update a tag"（各选项分别提示需要标签名） |
| `-m`/`-F`/`-e`/`-a`/`--trailer`/`-s`/`-u` 与非创建模式（list/delete/verify/过滤）组合 | `LBR-CLI-002` | "-m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag" |
| 空 `--trailer` 参数（`fatal: empty --trailer argument`） | `LBR-CLI-002` | --（退出码 129，Git 为 128；在任何写入与编辑器启动前校验） |
| `--trailer` 分隔符前缺少 key（`fatal: invalid trailer '<arg>': missing key before separator`） | `LBR-CLI-002` | --（退出码 129，Git 为 128；在任何写入与编辑器启动前校验） |
| `-n`/`--contains`/`--no-contains`/`--points-at`/`--merged`/`--no-merged` 与 `-d`/`-v` 同用："the '<opt>' option is only allowed in list mode" | `LBR-CLI-002` | --（退出码 129，Git 为 128；在打开仓库前的预检中按 Git 选项顺序检查，因此 `-d --points-at nosuch <tag>` 先报 `only allowed in list mode` 而非 `malformed object name`） |
| 创建时标签名非法（`fatal: '<name>' is not a valid tag name.`） | `LBR-CLI-002` | --（退出码 129；Git 为 128；在解析 `<commit>`、读取 `-F`、打开编辑器或写入任何对象前拒绝） |
| 非法 `--sort` 键（任意模式：创建、删除、验证或列表） | `LBR-CLI-002` | "supported sort keys: refname, -refname, creatordate, -creatordate, objecttype, -objecttype, version:refname, -version:refname, v:refname, -v:refname, version:tag, -version:tag, v:tag, -v:tag"（在任何写入前校验） |
| 列表模式下无效的 `tag.sort` 配置值（`error: bad config value '<v>' for 'tag.sort'`） | `LBR-CLI-002` | "fix the offending value with 'libra config tag.sort <key>' (refname, -refname, creatordate, -creatordate, objecttype, -objecttype, version:refname, -version:refname, v:refname, -v:refname, version:tag, -version:tag, v:tag, -v:tag)"（可被 `--no-sort` 清除） |
| 创建模式下无效的 `core.logAllRefUpdates` 配置值（`fatal: bad boolean config value '<v>' for 'core.logallrefupdates'`） | `LBR-CLI-002` | --（退出码 129；接受 Git 布尔值与 `always`，在目标解析、编辑器启动与任何写入前校验） |
| 列表模式下无效的 `column.ui` 或 `column.tag` 配置值（`fatal: invalid column.<key> mode '<v>'`） | `LBR-CLI-002` | --（退出码 129；在 `-n` 与 `--json` 列表模式下同样校验；创建/删除/验证模式下忽略） |
| 编辑消息为空（`-e` 缓冲全为注释/空白） | `LBR-REPO-003` | "write a non-comment message in the editor, or pass -m/--message." |
| `-e` 无可用编辑器（无 GIT_EDITOR/core.editor/VISUAL/EDITOR 且无 TTY） | `LBR-REPO-003` | "set GIT_EDITOR, core.editor, VISUAL, or EDITOR" |
| 无法解析 HEAD | `LBR-IO-001` 或 `LBR-REPO-002` | -- |
| 无法序列化附注标签 | `LBR-REPO-005` | -- |
| 无法存储对象 | `LBR-IO-002` | -- |
| 无法持久化引用 | `LBR-IO-002` | -- |
| 无法删除标签 | `LBR-IO-002` | -- |
| 无法列出标签（DB 错误） | `LBR-IO-001` | -- |
| 无法列出标签（对象损坏） | `LBR-REPO-002` | -- |
| 过滤列表（`--points-at`/`--contains`/`--no-contains`/`--merged`/`--no-merged`）遇到无法 peel 的标签链（对象缺失或标签环）："tag '<name>' cannot be peeled to a commit: its tag chain is broken" | `LBR-REPO-002` | "run 'libra fsck' to inspect missing objects." |
| 过滤列表无法读取某标签的标签链："failed to read the tag chain of '<name>'" | `LBR-IO-001` | "check that the repository is readable and retry." |

## Wave AH 补充说明（`RBT-01`、`CSN-04`）

- **原子 D/F 冲突检查与 `TAG_EDITMSG` 保留（`RBT-01` / `#533`）**：在 SQLite 与 Redb 上原子检查 `refs/tags/*` 层级冲突（`foo` 与 `foo/bar`），并在编辑器创建标签失败时保留 `.libra/TAG_EDITMSG` 不删除（`TC-2919`）。
- **祖先环检测（`RBT-01` / `#533`）**：`--contains`/`--no-contains`/`--merged`/`--no-merged` 通过迭代式活动路径 DFS 检测 replace/graft 环并以退出码 `128` 失败（`TC-2863`）。
- **外部 GPG/SSH 签名与验签（`RBT-01` / `#533`）**：支持 `gpg.program`、`gpg.format=ssh`、`GNUPGHOME`、`user.signingkey` 与 `-u <key-id>`，仅在未配置外部签名时回退仓库 vault PGP（`TC-2945`/`2955`/`2964`）。
- **格式原子与编码（`RBT-01`、`CSN-04`）**：`--format` 新增 `%(tag)` 与 `%(trailers[:opts])`（`TC-2853`/`2932`），并支持 `i18n.commitEncoding`/`i18n.logOutputEncoding`。
