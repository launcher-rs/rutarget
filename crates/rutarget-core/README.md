# rutarget-core

`rutarget` 工作区的核心库，提供扫描/分析/清理流程共享的基础能力。

## 主要内容

- **数据模型**：`ProjectInfo`、`TargetBreakdown`、`ProfileBreakdown`、`HistoryEntry` 等。
- **目录大小统计**：`fsutil::directory_size*`，使用 `ignore` 并行遍历，并支持取消与最新修改时间统计。
- **扫描状态**：`ScanProgress` / `TargetCache` / `ProgressHandle`，用于分阶段扫描与 UI 实时进度。
- **取消支持**：`CancelToken`。
- **项目/target 路径工具**：`targetdir`（解析与指纹）。
- **历史存储**：`Store`（基于 toasty/turso 的本地数据库读写）。
- **并行辅助**：`parallel::map_cancellable`。

## 说明

该 crate 不包含 UI 和命令行入口，供 `scanner/analyzer/cleaner/cli/gui` 复用。