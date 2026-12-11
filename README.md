# rutarget

[![CI](https://github.com/launcher-rs/rutarget/actions/workflows/ci.yml/badge.svg)](https://github.com/launcher-rs/rutarget/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/launcher-rs/rutarget)](https://github.com/launcher-rs/rutarget/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
![Platforms](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-lightgrey)
![Rust edition](https://img.shields.io/badge/rust%20edition-2024-orange)
[![Stars](https://img.shields.io/github/stars/launcher-rs/rutarget?style=social)](https://github.com/launcher-rs/rutarget/stargazers)

Rust `target` 目录管理器。扫描磁盘上的 Rust 项目，统计 `target` 目录占用空间并按构建产物分解，支持安全清理与大小历史追踪。

提供图形界面（GPUI）和命令行（CLI）两种使用方式，两者共用同一份本地数据。

## 功能

- **项目扫描**：遍历指定根目录，发现含 `Cargo.toml` 的项目，自动去重 workspace 成员；支持限制扫描深度、随时停止、实时进度，并做了磁盘 I/O 降载，避免拖慢系统。
- **两阶段扫描**：先快速发现项目并用浅层指纹命中体积缓存，只对发生变化的项目做深度统计。首次全量扫描较慢，之后 `target` 未变化时几乎瞬时完成。
- **空间分解**：把 `target` 拆解为 debug / release / 自定义 profile / 交叉编译目录，并进一步分为 `incremental` / `deps` / `build` / 其余，定位空间大头；同时识别 `target`、`target-fresh` 等多个 target 目录并分开统计。
- **安全清理**：按级别只删除构建产物，永不触碰源码。四级由轻到重：`incremental` 缓存 → debug → release → 全部。内置清理算法不等待 cargo 锁、按 512MB 分块并行删除，遇到被占用文件会尽量跳过并汇总失败原因；另设「官方 cargo clean（等待锁）」入口供确认没有其他 cargo 在跑时使用。清理前检测正在运行的程序并给出提醒。
- **历史追踪**：每次扫描记录大小快照，可查看各项目 target 大小的变化趋势；相同数据不会重复入库。
- **图形界面**：自绘标题栏、项目列表表头点击排序、按根目录分页签（可拖拽排序）、勾选批量清理、数据状态标记与悬停解释、扫描详情面板、停止按钮、应用图标。
- **应用内升级**：视图菜单「检查更新」从 GitHub Releases 拉取新版本，展示更新说明、下载进度，确认后自动替换并重启；下载过的版本会暂存，点「稍后」后可免重复下载直接安装。

## 运行原理

rutarget 采用**两阶段扫描 + 浅层指纹缓存**：阶段 1 快速发现项目（跳过 `target`、`.git`、`node_modules` 等目录，去重并剔除 workspace 成员），阶段 2 只对 `target` 发生变化的项目做深度统计。指纹只读取少量关键位置的修改时间，命中缓存即可直接复用上次的体积与分解结果，因此首次全量扫描较慢，之后 `target` 未变化时几乎瞬时完成。

统计时把 `target` 分解为 debug / release / 自定义 profile / 交叉编译目录，并细分到 `incremental` / `deps` / `build` / 其余。清理默认走内置算法：按 512 MB 分块、2~8 线程并行删除，不等待 cargo 锁，被占用文件跳过并记录；另设「官方 cargo clean（等待锁）」入口。GUI 与 CLI 共用核心逻辑和同一份本地数据库。

完整的处理链路、设计取舍与边界说明见 [`docs/how-it-works.md`](./docs/how-it-works.md)，也可在应用内「帮助 → 文档 → 运行原理」直接阅读。

## 工作区结构

| crate | 说明 |
| --- | --- |
| `rutarget-core` | 数据模型、目录遍历与大小统计、体积缓存与扫描状态、历史存储（toasty/turso）、取消令牌、格式化工具 |
| `rutarget-scanner` | 项目发现（含 workspace 去重）、分阶段扫描与并行调度 |
| `rutarget-analyzer` | `target` 目录按 profile 的空间分解与缓存条目转换 |
| `rutarget-cleaner` | 分级安全清理与失败诊断 |
| `rutarget-cli` | 命令行入口（`list` / `scan` / `clean` / `history`） |
| `rutarget` | GPUI 桌面界面（可执行文件名 `rutarget`） |

## 依赖

- Rust edition 2024，大部分依赖来自 crates.io（clap、tokio、walkdir、ignore、toasty、chrono、serde 等）。
- GUI 依赖 [rgpui](https://github.com/launcher-rs/rgpui) 的 `feat/1.9.0` 分支，以 Git 依赖方式引入：

  ```toml
  rgpui = { git = "https://github.com/launcher-rs/rgpui.git", branch = "feat/1.9.0" }
  rgpui-platform = { git = "https://github.com/launcher-rs/rgpui.git", branch = "feat/1.9.0" }
  ```

  命令行部分（`rutarget-cli`）不依赖 rgpui，可独立构建，无需拉取该仓库。
- 应用内升级使用 [rgpui-extra](https://github.com/launcher-rs/rgpui-extra) 的 `0.2` 版本（`updater` 组件）。由于它自身依赖 crates.io 上的 rgpui，仓库通过 `[patch.crates-io]` 把 rgpui 统一到上面的 Git 源，避免混入两套不兼容的类型。

## 构建与运行

```bash
# 图形界面
cargo build -p rutarget
cargo run -p rutarget

# 命令行
cargo build -p rutarget-cli
cargo run -p rutarget-cli -- --help
```

配置文件中的 `[profile.rgpui-hot]` 用于配合 rgpui 的热更新开发流程；GUI crate 的 `hot-reload` feature 用于透传 `rgpui/hot-reload`。

## 命令行用法

```bash
# 列出最近一次扫描入库的项目
rutarget-cli list

# 扫描目录（可多个，默认当前目录）并入库
rutarget-cli scan ~/work ~/repos

# 查看某项目 target 大小历史（--limit 控制条数，默认 10）
rutarget-cli history my-project --limit 20

# 清理（默认只清 incremental 缓存，最安全）
rutarget-cli clean my-project

# 指定清理级别
rutarget-cli clean my-project --debug
rutarget-cli clean my-project --release
rutarget-cli clean my-project --all        # 清理全部 target 构建产物（内置算法）
rutarget-cli clean my-project --cargo-clean # 调用官方 cargo clean（等待锁）
```

`list` / `history` / `clean` 中的项目既可按名字（需唯一，大小写不敏感）指定，也可直接传项目根目录路径。

## 数据存储

扫描历史与设置存放在平台数据目录下的 `rutarget/rutarget.db`（Windows 为 `%APPDATA%\rutarget\rutarget.db`）。GUI 与 CLI 共用同一份数据。体积缓存以 JSON 形式保存在 `settings` 表的 `target_cache_v1` 键下。

## 测试

```bash
cargo test --workspace
```

目录大小扫描方法的对比与手工基准测试见 [`docs/size-scan-benchmark.md`](./docs/size-scan-benchmark.md)；运行原理详见 [`docs/how-it-works.md`](./docs/how-it-works.md)。

## 持续集成与发布

`.github/workflows/` 下有两条工作流：

- **ci.yml**：push 到 `main`、PR 或手动触发时，在 Linux 上跑格式检查、`cargo clippy --workspace --all-targets -- -D warnings` 和全量单元测试。
- **release.yml**：推 `v*` 标签发布正式版本，或手动触发滚动 `latest` 构建。产出两个 Windows 解压即用压缩包——`rutarget-windows-x86_64.zip`（图形界面）与 `rutarget-cli-windows-x86_64.zip`（命令行），两者分开；发布说明从 `CHANGELOG.md` 对应版本段落读取。应用内「检查更新」只拉取 GUI 包，不会下载命令行包。

发布正式版本时，先同步更新工作区版本号（含 `Cargo.lock`）再打 `v<版本号>` 标签；工作流会校验标签与 `Cargo.toml` 版本一致，避免发出版本号对不上的包。各版本的变更记录见 [`CHANGELOG.md`](./CHANGELOG.md)。

## 许可证

[MIT](./LICENSE)
