# 目录大小扫描方法对比（target 目录场景）

本文记录针对 Rust 项目 `target` 目录大小统计的几种实现方式的对比，用于为扫描器选择默认策略提供依据。

> 说明：文档中的数据来自手工基准测试；不包含任何本机路径信息。实际结果会受操作系统缓存、磁盘类型、目录结构和文件数量影响。

## 测试目标

- 快速计算一个 Rust 项目 `target` 目录的总大小（字节）。
- 对比“自行遍历元数据”与“调用系统命令”的耗时与可维护性。
- 评估并行遍历是否值得作为默认方案。

## 对比方法

| 方法 | 说明 | 依赖/平台 |
|---|---|---|
| `fs_recursive (std)` | `std::fs::read_dir` + 递归，遇到目录深入 | 标准库，跨平台 |
| `fs_iterative (std)` | `std::fs::read_dir` + 显式栈迭代 | 标准库，跨平台 |
| `walkdir` | `walkdir` 顺序遍历 | `walkdir`，跨平台 |
| `ignore (serial)` | `ignore::WalkBuilder` 串行（关闭 gitignore 过滤） | `ignore`，跨平台 |
| `ignore (parallel)` | `ignore::WalkBuilder::build_parallel` 并行 | `ignore`，跨平台 |
| `dua-core` | `dua-core::walk`（可配置线程数/遍历顺序） | `dua-core`，跨平台 |
| `rutarget fsutil (prod)` | 当前项目的 `fsutil::directory_size`（2 worker + 队列 + 让出时间片） | 标准库，跨平台 |
| `pwsh Get-ChildItem` | PowerShell `Get-ChildItem -Recurse -File | Measure-Object Length -Sum` | Windows/PowerShell |

## 手工基准（参考）

测试环境：Windows，16 线程 CPU，`--release`，每种方法 3 轮，测试顺序随机打乱。

### 场景 A：大型 target 目录（约 60~85 GB）

| 方法 | 平均耗时（ms） | 备注 |
|---|---:|---|
| ignore (parallel) | 86 ~ 122 | 最快 |
| dua-core (16 threads) | 125 ~ 156 | 很快 |
| fs_iterative (std) | 415 ~ 596 | 简单稳定 |
| walkdir | 432 ~ 931 | 简单稳定 |
| ignore (serial) | 487 ~ 637 | |
| rutarget fsutil (prod, 2 workers) | 791 ~ 1000 | 偏保守（有让出时间片） |
| pwsh Get-ChildItem | 2782 ~ 3767 | 进程/管道开销大 |

### 场景 B：小型 target 目录（约 60 MB，SSD）

| 方法 | 平均耗时（ms） | 备注 |
|---|---:|---|
| dua-core (multi-thread) | 3.0 ~ 3.3 | 最快 |
| walkdir / std / ignore | 6.7 ~ 8.0 | 差异很小 |
| rutarget fsutil (prod, 2 workers) | ~8.0 | 差异很小 |
| pwsh Get-ChildItem | ~411 | 主要是进程启动开销 |

## 结论

- **速度优先**：并行遍历（`ignore` 并行或 `dua-core` 多线程）在大型 `target` 目录上优势明显。
- **实现简单**：`std::fs` 迭代版或 `walkdir` 单线程即可满足基本需求，跨平台且代码直观。
- **系统命令不作为核心实现**：`du/dir/PowerShell` 需要启动子进程、解析输出、处理平台差异，耗时也更高。
- **当前 `fsutil` 策略**：项目已切换为 `ignore` 并行遍历（实测最快方案），并保留取消与最新修改时间统计；同时对遍历线程数做了上限控制（避免与项目级并行叠加导致过度抢占），mtime 统计使用原子时间戳减少锁竞争。如需面向机械盘/HDD 的更保守策略，可再引入可配置扫描模式（单线程/限并发）。

## 复现方式（手工）

仓库内提供了一个手工忽略测试（不会在默认 `cargo test` 中运行）：

```bash
# Linux/macOS
RUTARGET_BENCH_DIR=/path/to/target RUTARGET_BENCH_RUNS=3 \
  cargo test -p rutarget-core --test size_scan_bench -- --ignored --nocapture

# Windows PowerShell
$env:RUTARGET_BENCH_DIR='X:\path\to\target'
$env:RUTARGET_BENCH_RUNS='3'
cargo test -p rutarget-core --test size_scan_bench -- --ignored --nocapture
```

建议：
- 固定同一目录、同一电源模式下对比。
- 至少跑 3 轮，观察冷/热缓存差异。
- 大目录与小目录分别测（HDD/SSD 也应分别测）。
- 测试时避免目录内容同时发生变化（否则可能出现尺寸不一致）。