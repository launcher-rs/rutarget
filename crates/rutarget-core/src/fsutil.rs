//! 文件系统工具：目录大小统计（工作线程池并行遍历）。
//!
//! 机械硬盘上并发元数据请求过多会让整个系统卡住，因此全局限制同时进行的
//! 目录遍历数量，并周期性让出 CPU / 磁盘时间片。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

use crate::CancelToken;

/// 全局允许的并发目录遍历数（机械硬盘建议 2~3）
const MAX_CONCURRENT_WALKS: usize = 3;
/// 单次遍历内部的工作线程数
const WORKERS_PER_WALK: usize = 2;
/// 每处理这么多个目录让出一次时间片
const YIELD_EVERY: usize = 24;

/// 统一路径分隔符：Windows 下把 `/` 变成 `\`，其他平台保持原样。
///
/// WalkDir 保留根目录的写法，历史库因此可能同时存下 `E:/x` 与 `E:\x`，
/// 界面就会把同一个项目显示两次。
pub fn normalize_separators(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// 项目去重 key：Windows 下同时忽略分隔符差异与大小写。
///
/// Rust 的 `PathBuf` 相等性在 Windows 上忽略 `/` 与 `\`，但仍然区分大小写；
/// 去重 key 再忽略大小写，避免历史库和扫描结果出现重复项目。
pub fn project_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.to_string_lossy().replace('\\', "/").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

/// 递归统计目录大小（字节），跳过符号链接。
pub fn directory_size(path: &Path) -> u64 {
    let mut latest = None;
    directory_size_with_mtime(path, &mut latest)
}

/// 递归统计目录大小（字节），并把遇到的最新修改时间写入 `latest`。
///
/// 读取失败的条目直接跳过（扫描任意目录时权限不足属于正常边界情况）。
/// 大 target 目录文件数可达百万级，遍历由一组工作线程并行完成。
pub fn directory_size_with_mtime(path: &Path, latest: &mut Option<SystemTime>) -> u64 {
    directory_size_with_mtime_cancellable(path, latest, &CancelToken::default())
}

/// 可取消版本：目录遍历的每个条目检查令牌，取消后立即停止（返回已累计的部分大小）。
pub fn directory_size_with_mtime_cancellable(
    path: &Path,
    latest: &mut Option<SystemTime>,
    cancel: &CancelToken,
) -> u64 {
    let (size, found) = walk_parallel(path, cancel);
    if let Some(t) = found
        && latest.is_none_or(|l| t > l)
    {
        *latest = Some(t);
    }
    size
}

/// 待扫描目录队列及未完成计数（未完成 = 队列中 + 处理中）
struct Queue {
    dirs: VecDeque<PathBuf>,
    pending: usize,
}

/// 并行遍历共享状态
struct Shared {
    queue: Mutex<Queue>,
    /// 有新目录入队或全部完成时唤醒等待的工作者
    ready: Condvar,
}

/// 磁盘访问预算：限制同时进行的目录遍历数量，避免打满磁盘队列
struct IoBudget {
    used: Mutex<usize>,
    ready: Condvar,
}

static IO_BUDGET: OnceLock<IoBudget> = OnceLock::new();

fn io_budget() -> &'static IoBudget {
    IO_BUDGET.get_or_init(|| IoBudget {
        used: Mutex::new(0),
        ready: Condvar::new(),
    })
}

/// 磁盘访问许可（离开作用域自动归还）
struct IoPermit(&'static IoBudget);

impl Drop for IoPermit {
    fn drop(&mut self) {
        let mut used = lock(&self.0.used);
        *used = used.saturating_sub(1);
        drop(used);
        self.0.ready.notify_all();
    }
}

/// 等待并取得磁盘访问许可
fn acquire_io_permit() -> IoPermit {
    let budget = io_budget();
    let mut used = lock(&budget.used);
    while *used >= MAX_CONCURRENT_WALKS {
        used = budget
            .ready
            .wait(used)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *used += 1;
    drop(used);
    IoPermit(budget)
}

/// 并行遍历目录树，返回（总大小, 遇到的最新修改时间）
fn walk_parallel(root: &Path, cancel: &CancelToken) -> (u64, Option<SystemTime>) {
    if cancel.is_cancelled() {
        return (0, None);
    }
    // 先拿预算再开线程：扫描大量项目时全局最多 3 个遍历任务在跑
    let _permit = acquire_io_permit();
    let shared = Shared {
        queue: Mutex::new(Queue {
            dirs: VecDeque::from([root.to_path_buf()]),
            pending: 1,
        }),
        ready: Condvar::new(),
    };

    let shared_ref = &shared;
    let results: Vec<(u64, Option<SystemTime>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..WORKERS_PER_WALK)
            .map(|_| {
                let cancel = cancel.clone();
                scope.spawn(move || worker(shared_ref, &cancel))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let mut total = 0u64;
    let mut latest = None;
    for (size, mtime) in results {
        total += size;
        if let Some(t) = mtime
            && latest.is_none_or(|l| t > l)
        {
            latest = Some(t);
        }
    }
    (total, latest)
}

/// 工作者：循环取目录、统计其直接文件、把子目录回填队列
fn worker(shared: &Shared, cancel: &CancelToken) -> (u64, Option<SystemTime>) {
    let mut total = 0u64;
    let mut latest: Option<SystemTime> = None;
    let mut processed = 0usize;
    loop {
        // 收到取消：清空队列并把 pending 归零，唤醒其它 worker 一起退出，避免等待死锁
        if cancel.is_cancelled() {
            let mut q = lock(&shared.queue);
            q.dirs.clear();
            q.pending = 0;
            drop(q);
            shared.ready.notify_all();
            break;
        }
        // 取一个待扫描目录；队列空但仍有未完成目录时等待唤醒
        let dir = {
            let mut q = lock(&shared.queue);
            loop {
                if let Some(d) = q.dirs.pop_front() {
                    break Some(d);
                }
                if q.pending == 0 {
                    break None;
                }
                q = shared
                    .ready
                    .wait(q)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(dir) = dir else {
            break;
        };

        // 只统计本层文件，子目录整棵交给队列（保持无递归、无重复遍历）
        let mut subdirs = Vec::new();
        if let Ok(read_dir) = std::fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if let Ok(modified) = meta.modified()
                    && latest.is_none_or(|t| modified > t)
                {
                    latest = Some(modified);
                }
                if file_type.is_dir() {
                    subdirs.push(entry.path());
                } else if file_type.is_file() {
                    total += meta.len();
                }
            }
        }

        // 周期性让出时间片：机械硬盘上避免元数据请求长时间占满磁盘队列
        processed += 1;
        if processed.is_multiple_of(YIELD_EVERY) {
            std::thread::sleep(Duration::from_millis(1));
        }

        // 本目录完成（-1），子目录入队（+len）
        // 注意：另一个 worker 可能在取消时把 pending 清零，这里必须用
        // saturating_sub 防止 usize 下溢（debug 版 panic / release 版回绕成天文数字）。
        let mut q = lock(&shared.queue);
        q.pending = q.pending.saturating_sub(1) + subdirs.len();
        q.dirs.extend(subdirs);
        drop(q);
        shared.ready.notify_all();
    }
    (total, latest)
}

/// 加锁（中毒时直接取回数据继续用，避免 unwrap）
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sizes_and_mtime_across_many_dirs() {
        let tmp = std::env::temp_dir().join(format!("rutarget-fsutil-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // 多层多分支树，压过工作者队列
        for i in 0..20 {
            let dir = tmp.join(format!("a{i}")).join("b").join("c");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("f.bin"), vec![0u8; i + 1]).unwrap();
        }
        fs::write(tmp.join("root.bin"), vec![0u8; 7]).unwrap();

        let mut latest = None;
        let size = directory_size_with_mtime(&tmp, &mut latest);
        let expect: u64 = (1..=20).sum::<u64>() + 7;
        assert_eq!(size, expect);
        assert!(latest.is_some());

        let mut none = None;
        assert_eq!(
            directory_size_with_mtime(&tmp.join("missing"), &mut none),
            0
        );
        assert!(none.is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn project_key_normalizes_windows_paths() {
        let slash = Path::new("E:/code/App");
        let backslash = Path::new("E:\\code\\App");
        let lower = Path::new("e:/code/app");
        if cfg!(windows) {
            assert_eq!(project_key(slash), project_key(backslash));
            assert_eq!(project_key(slash), project_key(lower));
            assert_eq!(normalize_separators(slash), PathBuf::from("E:\\code\\App"));
        } else {
            assert_eq!(project_key(slash), slash.to_string_lossy());
            assert_eq!(project_key(backslash), backslash.to_string_lossy());
            assert_eq!(normalize_separators(slash), slash);
        }
    }
}
