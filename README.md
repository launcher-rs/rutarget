# rutarget

Rust target 目录清理工具：扫描指定目录下的 Rust 项目，统计 target 目录空间占用并提供分解视图，支持安全清理与历史趋势查看。

提供图形界面（GUI）和命令行（CLI）两种使用方式。

## 功能

- **项目扫描**：递归发现包含 Cargo.toml 的项目，自动过滤 workspace 成员；扫描过程中实时显示已发现项目与统计进度。
- **空间分解**：按 profile / incremental / deps / build 等维度展示 target 占用；支持多个 target 目录（如 target、target-fresh）分开展示。
- **安全清理**：只清理构建产物，不触碰源码。支持按 incremental / debug / release / 全部（cargo clean）清理；遇到被占用文件会尽量跳过并给出失败项。
- **历史记录**：记录扫描后的大小快照，可查看项目 target 体积变化。
- **图形界面**：项目列表、排序、目录管理、批量选择、清理状态提示等。

## 项目结构

| crate | 说明 |
| --- | --- |
| rutarget-core | 核心模型、目录识别、大小统计、历史存储、取消与进度等基础能力 |
| rutarget-scanner | 项目发现（含 workspace 过滤）与扫描调度 |
| rutarget-analyzer | target 目录空间分解 |
| rutarget-cleaner | 分级清理逻辑 |
| rutarget-cli | 命令行入口（list / scan / clean / history） |
| rutarget | GUI 应用 |

## 构建

依赖：Rust（edition 2024）。

GUI 依赖 rgpui（通过 Git 依赖获取）：

`toml
rgpui = { git = "https://github.com/launcher-rs/rgpui.git", branch = "feat/1.9.0" }
rgpui-platform = { git = "https://github.com/launcher-rs/rgpui.git", branch = "feat/1.9.0" }
`

构建与运行：

`bash
# GUI
cargo build -p rutarget
cargo run -p rutarget

# CLI
cargo build -p rutarget-cli
cargo run -p rutarget-cli -- --help
`

## CLI 用法

`bash
# 列出已扫描记录的项目
rutarget-cli list

# 扫描目录（可传多个目录，默认当前目录）
rutarget-cli scan ~/work ~/repos

# 查看某个项目的历史记录（可按名称或项目路径）
rutarget-cli history my-project --limit 20

# 清理（默认清理 incremental，较安全）
rutarget-cli clean my-project

# 指定清理级别
rutarget-cli clean my-project --debug
rutarget-cli clean my-project --release
rutarget-cli clean my-project --all        # 等价于 cargo clean
`

list / history / clean 中的项目参数支持项目名（唯一时可模糊匹配）或项目目录路径。

## 数据存储

扫描历史与设置存储在平台数据目录下的 rutarget/rutarget.db（Windows 通常为 %APPDATA%\rutarget\rutarget.db）。GUI 与 CLI 共用同一份数据。

## 开发与测试

`bash
cargo check --workspace
cargo test --workspace
`

## 许可证

[MIT](./LICENSE)
