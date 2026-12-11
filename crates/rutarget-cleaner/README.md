# rutarget-cleaner

安全清理 `target` 构建产物的执行器。

## 支持的清理级别

- `incremental`：仅清理增量编译缓存（最安全）
- `debug`：清理 debug 产物
- `release`：清理 release 产物
- `all`：用内置算法清理全部构建产物（可给出实时进度，不等待 cargo 锁）
- `cargo_all`：显式调用官方 `cargo clean`（语义权威，但会等待 target 锁，无细粒度进度）

内置算法按 512MB 分块、2~8 路并行整块删除（按 CPU 可用并行度自动取值，上限 8），避免线程过多在机械盘/杀软场景互相拖慢。

## 设计原则

- 只清理构建产物，不触碰源码。
- 按项目 target 目录实际情况执行清理。
- 作为 CLI/GUI 的复用组件使用。