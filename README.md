# rutarget

Rust `target` 目录管理器。扫描磁盘上的 Rust 项目，统计 `target` 目录占用空间并按构建产物分解，支持安全清理与大小历史追踪。提供图形界面（GPUI）和命令行两种使用方式。

## 功能

- **项目扫描**：遍历指定根目录，发现含 `Cargo.toml` 的项目，自动去重 workspace 成员；扫描支持随时停止，且做了磁盘 I/O 降载，避免拖慢系统。
- **空间分解**：把 `target` 拆解为 debug / release / `incremental` / `deps` / `build` 等部分，定位空间大头。
- **安全清理**：按级别只删除构建产物，永不触碰源码。四级由轻到重：`incremental` 缓存 → debug → release → 全部（`cargo clean`）。
- **历史追踪**：每次扫描记录大小快照，可查看各项目 target 大小的变化趋势。
- **图形界面**：自绘标题栏、项目列表表头点击排序、按根目录分页签、勾选批量清理、扫描进度与停止按钮、应用图标。

## 工作区结构

| crate | 说明 |
| --- | --- |
| `rutarget-core` | 数据模型、目录遍历与大小统计、历史存储（toasty/turso）、取消令牌、格式化工具 |
| `rutarget-scanner` | 项目发现（含 workspace 去重）、并行扫描调度 |
| `rutarget-analyzer` | `target` 目录按 profile 的空间分解 |
| `rutarget-cleaner` | 分级安全清理 |
| `rutarget-cli` | 命令行入口（`list` / `scan` / `clean` / `history`） |
| `rutarget` | GPUI 桌面界面（可执行文件名 `rutarget`） |

## 依赖

- Rust edition 2024，依赖见 `Cargo.toml`（clap、tokio、walkdir、toasty、chrono 等，均来自 crates.io）。
- **GUI 依赖 rgpui 1.9.0（eat/1.9.0 分支）**：

  `	oml
  rgpui = { git = "https://github.com/launcher-rs/rgpui.git", branch = "feat/1.9.0" }
  rgpui-platform = { git = "https://github.com/launcher-rs/rgpui.git", branch = "feat/1.9.0" }
  `

  命令行部分（
utarget-cli）不依赖 rgpui，可独立构建。

## 构建与运行

```bash
# 图形界面
cargo build -p rutarget
cargo run -p rutarget

# 命令行
cargo build -p rutarget-cli
cargo run -p rutarget-cli -- --help
```

配置文件中的 `[profile.rgpui-hot]` 用于配合 rgpui 的热更新开发流程。

## 命令行用法

```bash
# 列出最近一次扫描入库的项目
rutarget list

# 扫描目录（可多个，默认当前目录）并入库
rutarget scan ~/work ~/repos

# 查看某项目 target 大小历史（按项目名或路径，--limit 控制条数）
rutarget history my-project --limit 20

# 清理（默认只清 incremental 缓存，最安全）
rutarget clean my-project

# 指定清理级别
rutarget clean my-project --debug
rutarget clean my-project --release
rutarget clean my-project --all        # 等价 cargo clean
```

`list` / `history` / `clean` 中的项目既可按名字（需唯一，大小写不敏感）指定，也可直接传项目根目录路径。

## 数据存储

扫描历史存放在平台数据目录下的 `rutarget/rutarget.db`（如 Windows 为 `%APPDATA%\rutarget\rutarget.db`）。GUI 与 CLI 共用同一份数据。

## 测试

```bash
cargo test --workspace
```
