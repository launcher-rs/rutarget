# rutarget-analyzer

`target` 目录空间分析器。

## 主要能力

- 扫描项目的 `target` 目录（含额外发现的 `target-*` 目录）。
- 识别常见 profile 目录（如 `debug` / `release` / 自定义 profile / target-triple 下的 profile）。
- 统计并拆分空间占用：`incremental` / `deps` / `build` / `other`。
- 记录最近构建时间（基于文件修改时间）。

## 输出

返回 `ProjectInfo` 与 `TargetBreakdown`，供 CLI/GUI 展示和清理决策使用。