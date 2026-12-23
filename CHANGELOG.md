# 更新日志

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 约定，版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [0.3.1] - 2026-12-23

### 修复

- **更新失败提示不够友好**：检查更新遇到 GitHub 限流（403）时说明原因与稍后重试的建议；下载失败时区分网络错误并给出排查建议，同时提供「重试」和「打开发布页」按钮。

## [0.3.0] - 2026-12-23

### 变更

- **rgpui 升级为正式版**：GUI 依赖（`rgpui`、`rgpui-platform`、`rgpui-markdown`）从 Git 分支 `feat/1.9.0` 切换为 crates.io 正式发布的 `1.9.0`；移除原 `[patch.crates-io]` 重定向，主程序与 `rgpui-extra` 统一使用 crates.io 版本，避免两套不兼容的类型。
- **CLI 清理**：五个清理级别参数改为互斥（同时传会直接报错）；清理失败会逐条给出原因与可操作建议；清理后自动重新统计并写入历史；表格按显示宽度对齐，中文项目名不再错位。
- **CI**：新增 Windows 测试任务，覆盖只在 Windows 生效的用例（文件占用检测、只读文件删除等）。
- `dirs` 依赖升级到 7，与 rgpui 使用同一大版本，减少重复编译。

### 修复

- **取消扫描污染体积缓存**：取消时进行中的项目只统计了一部分，旧实现会把部分体积当作完整结果写入缓存，导致下次启动一直复用偏小的数值。现在取消的批次整批丢弃，且每轮扫描使用独立取消令牌。
- **统计失败被缓存为 0 B**：扫描出错（权限、磁盘忙等）不再把 0 字节写入缓存，失败项目保留旧值并在下次扫描重试。
- **批量清理前界面卡顿**：占用检测改为整批共享 120ms 时间预算与检查上限，选中项目越多不再线性变慢。
- **清理进度分母错误**：清理 incremental / debug / release 时按对应产物大小计算百分比，进度条与剩余时间不再永远到不了 100%。
- **`target-*` 目录误判**：识别额外 target 目录时要求 Cargo 专属产物标记（`.rustc_info.json`、`deps` / `.fingerprint` 等），不再仅凭 `CACHEDIR.TAG` 或 `debug` 目录名，降低误删非 Cargo 缓存的风险。
- **设置写入丢失**：不同设置项的持久化任务不再互相取消。
- **详情选中项丢失**：扫描刷新列表、排序后按项目路径保持选中项，不再跳回第一行。
- **历史查询变慢**：为 `target_stats(project_id, id)` 补索引，最新快照与历史只查相关行，不再全表载入。

## [0.2.2] - 2026-12-14

### 新增

- **取消清理**：清理进行中工具栏出现「取消清理」按钮。点击后后台在拆块、并行删除与 `cargo clean` 等待处检查取消令牌并尽快停止；已释放空间保留并计入状态栏，尚未开始的排队项目恢复原状态，清理期间禁止再次发起新清理以免状态互相覆盖。取消后收尾文案会提示“已中断项统计已刷新”。

## [0.2.1] - 2026-12-11

补丁版本：修复 Windows GUI 调用 `cargo clean` 弹出控制台窗口，并将命令行工具作为独立安装包发布。

### 新增

- **CLI 独立发布包**：release 同时产出两个 Windows 包——`rutarget-windows-x86_64.zip`（图形界面）与 `rutarget-cli-windows-x86_64.zip`（命令行）。两者分开，应用内「检查更新」只下载 GUI 包，不会连 CLI 一起下载。

### 修复

- **cargo clean 弹出控制台窗口**：Windows GUI 调用官方 `cargo clean` 时不再临时弹出黑色命令框，通过 `CREATE_NO_WINDOW` 标志抑制。

[0.2.2]: https://github.com/launcher-rs/rutarget/releases/tag/v0.2.2
[0.2.1]: https://github.com/launcher-rs/rutarget/releases/tag/v0.2.1

## [0.2.0] - 2026-12-11

自 0.1.0 以来的首个小版本，带来应用内升级、内置文档、清理模式与安全性的多项改进。

### 新增

- **应用内自动升级**：「帮助 → 检查更新」从 GitHub Releases 拉取新版本，展示更新说明与下载进度，确认后自动替换并重启；下载过的版本会暂存，点「稍后」后可免重复下载直接安装。
- **内置文档窗口**：「帮助 → 文档」内置运行原理、杀毒排除项指南、扫描性能基准三篇文档，Markdown 渲染、离线可读、与程序版本一致；支持选中复制、Ctrl+A、长内容自动换行。
- **官方 cargo clean 入口**：清理菜单新增「官方 cargo clean（等待锁）」，与其他不等待锁的内置清理模式区分开。
- **多 target 目录识别**：区分 `target`、`target-fresh` 等多个 target 目录并分别统计（0.1.0 后补）。
- **CI 与发布**：GitHub Actions 跑 CI（格式、clippy、单元测试）；打 `v*` 标签自动构建 Windows 安装包，发布说明从本 CHANGELOG 对应版本段落读取；README 补齐 CI、版本、许可证、平台等徽章。
- **运行原理文档**：`docs/how-it-works.md` 说明两阶段扫描、浅层指纹缓存、清理链路与设计取舍，README 与帮助文档同步接入。
- **杀毒排除项研究文档**：`docs/antivirus-exclusions.md` 给出 Defender / 火绒 / Windows Search / Everything 的定位方法与手动排除步骤，并附本机实测结论。

### 变更

- **清理算法并行化**：内置清理按 512MB 分块、2~8 线程按 CPU 核数自适应并行删除，失败降级；被占用文件跳过并汇总失败原因，不等待 cargo 锁。
- **扫描降载与缓存**：阶段 2 改为逐个统计，避免大 target 冷扫描拖住整批进度；修复多 target 缓存复用；启动改为预览模式后扫描（后续改回自动扫描）。
- **状态栏语义重构**：扫描与清理状态由单一模型派生、清理优先，百分比下沉到项目行状态字段；批量清理改为顺序执行、完成后取消勾选；清理状态 `detach()` 避免残留。
- **帮助 menu 集中化**：「检查更新」「关于」「文档」统一归入帮助菜单，移除标题栏的解释性文字。
- **项目发现修正**：过滤 workspace 成员，修正「已发现 N 个项目」虚高的显示。
- **菜单遮挡修复**：标题栏「扫描目录 / 视图 / 帮助」子菜单、扫描中的「查看详情」Popover、多选后的「清理选中」菜单，去掉固定锚点与宽度限制，改由框架自动避让，避免弹出层盖住父级。
- **版本管理**：workspace 统一版本 0.1.0 → 0.2.0，rgpui 依赖保持 `feat/1.9.0` 分支不动。
- **代码质量**：全工作区 `cargo clippy --all-targets -- -D warnings` 零告警通过。
- **CI 测试修复**：`target-dir` 单元测试原用 Windows 盘符路径作绝对路径样例，在 Linux CI 上被判为相对路径而失败；改用平台无关的 `temp_dir()` 绝对路径，Linux/Windows 一致通过。

### 修复

- **数据库锁**：`database is locked / transaction serialization failure` 通过写操作串行化 + 退避重试解决，错误只写日志不再污染状态栏。
- **清理状态残留**：`clean_task` drop 导致状态卡住的问题通过 `detach()` 修复。
- **README 乱码**：修复反斜杠被当作转义序列导致的中文乱码，重写 README。
- **文档体验**：Markdown 长裸 URL 不换行改为链接语法并加宽度约束；接入选择状态以支持复制。
- **启动项目数虚高**：扫描发现阶段过滤 workspace 成员候选，避免误计。

[0.2.0]: https://github.com/launcher-rs/rutarget/releases/tag/v0.2.0
[0.3.0]: https://github.com/launcher-rs/rutarget/releases/tag/v0.3.0
[0.3.1]: https://github.com/launcher-rs/rutarget/releases/tag/v0.3.1
