# rutarget-cleaner

安全清理 `target` 构建产物的执行器。

## 支持的清理级别

- `incremental`：仅清理增量编译缓存（最安全）
- `debug`：清理 debug 产物
- `release`：清理 release 产物
- `all`：执行 `cargo clean`

## 设计原则

- 只清理构建产物，不触碰源码。
- 按项目 target 目录实际情况执行清理。
- 作为 CLI/GUI 的复用组件使用。