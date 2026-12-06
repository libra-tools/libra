# ui 命令开发设计

## 命令实现目标

`libra ui` 在同一个 `libra` 二进制里打开一个桌面窗口。窗口使用 Ely GPUI
Components（GPUI 快照 `gpui-pre` 0.3.10）。桌面窗口编进所有标准构建，不再由
Cargo feature 控制。

## 对比 Git 与兼容性

- 兼容级别：`intentionally-different`。Git 无对应命令。
- 已支持：不带额外参数的 `libra ui` 在进程主线程打开一个窗口。
- `libra ui --help` 只打印用法，不打开窗口。
- 不需要仓库。

## 设计方案

- GPUI 的 `Application::run` 必须在进程主线程上调用。`src/main.rs` 在 helper 提前返回和 tracing 初始化之后、启动 `libra-cli` 线程之前，用 `cli::ui_window_launch` 识别 `libra ui`：该函数用 clap 解析整条 argv，因此子命令前后都可带全局 flag（`libra ui --json` 同样开窗）；`--help`、未知 flag 与多余参数仍走 clap 路径，保持原有用法输出与退出码。
- 窗口实现在 `src/gui/mod.rs`，始终参与编译。入口是 `gui::run`。
- clap 命令始终存在：`Commands::Ui` → `command::ui::execute`。调度器路径不打开窗口。库嵌入（`libra::exec`）走到这里时返回说明，避免在错误线程上启动 GPUI。
- 预检是 `CommandPreflight::none()`，scope 是 `ReadOnly`。不参与自动升级检查。

## 实现历史

- 2026-10-24：第一扇窗口。Ely 的 `FocusScope`、`Heading`、`Paragraph` 和 `Button`。依赖钉在 Ely `6b0d154dc5c3ec3daf3bf059cc77cd8ed11ba2df` 与 `gpui-pre` `=0.3.9`。

## 当前状态

`libra ui` 打开全视口工程数据网格（Deep Cobalt Blueprint）无边框桌面窗口（位于 `crates/libra-gui/`）：顶部 42px 透明单行标签栏（`Overview`、`History`、`Sessions`、`Operations`、`Memory`、`Reviews`、`Investigate` + `Tools ⌘K` + 全局缩放器 `75%–150%` + 状态胶囊 + 刷新/主题/设置），默认在仓库内进入可展开/缩放的 **Overview 遥测主控台**，在非仓库目录启动时自动进入 `Welcome` 启动引导页。

- **工程数据网格与双模式缩放（`crates/libra-gui/src/blueprint.rs`、`theme.rs`、`widgets.rs`）**：底层全屏 GPUI `canvas` 绘制随缩放联动的工程坐标网格（次网格、主网格、十字标线、大气微光与四角校准框），默认深钴蓝工程模式并支持浅色蓝晒图纸模式；支持 `⌘+` / `⌘−` / `⌘0` 及顶栏/设置页全局布局缩放（`75%–150%`，联动 `window.set_rem_size` 与布局尺度），并在 Overview 拓扑画布支持滚轮缩放（`55%–280%`）、鼠标拖拽平移及 `⌘E` 一键切换均衡六宫格与大画布展开态。
- **后台数据接缝与事件驱动刷新（`crates/libra-gui/src/data/`）**：单一后台 worker（`with_request_scope` 绑定请求 scope；只读、无 schema 升级；进程级 handle registry）通过 `tokio::sync::watch` 通知通道即时唤醒 GPUI 主线程（消除 100ms 轮询），支持 `⌘R` 手动刷新；主线程只渲染快照，不做 I/O。
- **六大实时数据面与跨表面溯源联动**：
  - **History**（`screens/history.rs`）：使用 `ely_git::lanes` 渲染真实多泳道分支/合并拓扑图；右侧 Creation Inspector 仅呈现真实提交元数据、可点击父提交与真实关联的 captured sessions（点击直达 Sessions），移除了所有示例文件/工具事件假数据。
  - **Sessions**（`view.rs`）：去除重复顶栏，采用可拖拽 `SplitPane`、`Select` 工作树切换、下划线 `Tabs`、4 列细线状态摘要带，以及可点击跳回 History 的关联提交 SHA。
  - **Operations / Memory / Reviews / Investigate**：统一可拖拽主从分栏、无缝列表行与 `Select` 过滤；仅在真实退化状态（如 `Stale` / `Busy` / `Corrupt`）展示语义提示条（附一键复制 CLI 修复命令）。
  - **浮层命令面板（`⌘K`）与键盘流**：`desktop.rs` 提供覆盖式命令面板（搜索视图、真实提交、会话与快捷动作），支持 `⌘1`–`⌘6`、`⌘\`、`⌘R`、`⌘,` 与 `↑`/`↓` 列表导航，并为各核心页面维护独立选择/筛选状态。
- 官网 Logo 内嵌在 `crates/libra-gui/src/assets/libra-logo.svg`，通过组合 AssetSource 与 Ely 的字体、Lucide 图标离线加载。

2026-11-01 桌面设计基础来自 `libra-desktop-gui.zip`。`.dc.html` 是设计资料，
不是运行时依赖；UI 不使用浏览器或 WebView。依赖钉在 Ely `dd727f4` 与 GPUI 0.3.10。

## 还未实现的功能

- 把 diff、status 等数据面接进窗口（仓库上下文、History 提交/归属与 Sessions 已接入；其余见 `plan-20261120-ui-real-data.md`）。
- 已由单一 worker runtime 承担：窗口读取不再每次新建 Tokio runtime。
- 发布构建现在默认包含桌面窗口；Linux release runner 需安装 fontconfig 与 xkbcommon 开发头文件。
- Linux 运行时需要 fontconfig 与 xkbcommon 共享库；`install.sh` 在 `ldconfig` 可用时会检测并警告缺失项。

## 桌面界面预览（2026-11-01）

26 个设计入口由 `Page::ALL` 注册，并由枚举穷尽匹配分派到原生视图。
History 为默认页，All tools / `⌘K` 是完整页面入口。各页单独存放在
`src/gui/screens/`；Sessions 沿用 `view.rs` 的可读内容边界，数据来自 capture 只读投影。
Ely 提供按钮、输入框、复选框、选择标签、主题、焦点与弹层；GPUI 提供布局、
提交图、代码与归因行。没有 HTML/WebView，也不加载 `.dc.html` 的画布脚本。

除仓库上下文与源级错误状态外，其余状态均为演示状态；`widgets::action` 只显示预览提示，不调用命令、数据库、
网络、凭据存储或外部 Agent。表单状态仅在窗口内存中存在。启动图示不会假装
完成真实配置或安全检查，About 的版本、工具包、系统与架构来自构建信息。

官网 Logo 的来源为 `https://libra.tools/libra-logo-without-words.svg`，
获取日期为 2026-11-01。图标、字体、Logo 随二进制内嵌，不依赖在线资源。
本次验收平台为 macOS；Linux、Windows 不在此次测试范围。

## macOS 界面验证

- `cargo build` 后运行 `./target/debug/libra ui`。从 All tools
  打开全部 26 页，同时检查浅色和深色的 Sessions、字段编辑、复选框及无结果搜索。
- `⌘K` 聚焦命令面板，`Esc` 返回；History 和全局搜索使用独立输入状态。
  `⌘Q`、`⌘W` 与关闭最后一个窗口均结束 UI 进程。
- `cargo test --lib gui::` 覆盖演示目录及 History 的组合筛选。
- GPUI 调试构建会拒绝重复的无障碍节点 ID。导航栏、页面、搜索分类和重复卡片
  各有独立 element ID；回归检查需包括搜索的 Everything 标签与 Welcome、Settings。
