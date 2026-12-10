# rutarget-scanner

Rust 项目扫描器：在给定根目录中发现 Cargo 项目并产出扫描结果。

## 主要能力

- 递归发现包含 `Cargo.toml` 的项目目录（支持深度限制与跳过常见目录）。
- 过滤 workspace 成员目录（避免重复统计）。
- 分阶段扫描支持：
  - 发现项目（可实时回传）
  - 缓存命中判定（基于 target 指纹）
  - 未命中项目的实际统计
- 支持取消与扫描进度上报。

## 依赖关系

- 使用 `rutarget-core` 的模型、缓存、并行与取消能力。
- 使用 `rutarget-analyzer` 计算 target 目录空间分解。