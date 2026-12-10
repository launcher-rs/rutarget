# rutarget (GUI)

`rutarget` 的桌面图形界面（基于 rgpui）。

## 功能

- 扫描并展示 Rust 项目的 `target` 空间占用
- 实时显示发现进度与统计进度
- 查看项目空间分解与历史趋势
- 选择项目并执行安全清理
- 支持停止扫描、刷新、排序与目录管理

## 运行

```bash
cargo run -p rutarget
```

> GUI 依赖 rgpui（见仓库根目录 `Cargo.toml` 的依赖配置）。