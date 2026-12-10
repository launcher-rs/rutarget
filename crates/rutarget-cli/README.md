# rutarget-cli

`rutarget` 的命令行工具。

## 命令

- `list`：列出已扫描/缓存的项目概览
- `scan [paths...]`：扫描一个或多个目录中的 Rust 项目
- `history <project>`：查看项目 target 大小历史
- `clean <project> [--incremental|--debug|--release|--all]`：清理构建产物

## 说明

- `project` 参数支持项目名（模糊匹配）或项目目录路径。
- CLI 与 GUI 共用同一份本地数据存储。