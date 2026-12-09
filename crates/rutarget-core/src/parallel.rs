//! 轻量并行映射：std 线程 + 原子任务索引，结果顺序与输入一致。
//!
//! 扫描的核心开销是遍历目录读取文件大小（IO 密集）。实际目录遍历由
//! `fsutil` 的全局磁盘预算限流，这里只保留少量协调线程，避免嵌套调用
//! 产生大量线程把老机器的 CPU/磁盘调度拖垮。

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::CancelToken;

/// 协调线程上限（I/O 密集场景，多于 4 个收益很小）
const MAX_THREADS: usize = 4;

/// 并行对 `items` 应用 `f`，返回与输入同序的结果（不支持取消）
pub fn map<T, R, F>(items: &[T], f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    map_cancellable(items, f, &CancelToken::default())
}

/// 可取消的并行映射：每个条目处理前检查令牌，已取消则跳过剩余条目。
///
/// 返回的向量只含取消前已完成的条目（顺序与输入一致）；已被取消时项数可能少于输入。
pub fn map_cancellable<T, R, F>(items: &[T], f: F, cancel: &CancelToken) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let threads = MAX_THREADS;
    if items.len() <= 1 || threads <= 1 {
        if cancel.is_cancelled() {
            return Vec::new();
        }
        return items.iter().map(&f).collect();
    }
    let threads = threads.min(items.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    let f_ref = &f;
    let next_ref = &next;
    let results_ref = &results;

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let cancel = cancel.clone();
            scope.spawn(move || {
                loop {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let i = next_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else {
                        break;
                    };
                    let value = f_ref(item);
                    if let Ok(mut results) = results_ref.lock() {
                        results.push((i, value));
                    }
                }
            });
        }
    });

    // 锁中毒只可能是某个任务 panic；此时仍取回已完成结果，剩余条目缺省丢弃
    let mut results = match results.into_inner() {
        Ok(results) => results,
        Err(poisoned) => poisoned.into_inner(),
    };
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, value)| value).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_input_order() {
        let items: Vec<u64> = (0..100).collect();
        let doubled = map(&items, |x| x * 2);
        assert_eq!(doubled, items.iter().map(|x| x * 2).collect::<Vec<_>>());
    }

    #[test]
    fn handles_empty_and_single() {
        let empty: Vec<u32> = Vec::new();
        assert!(map(&empty, |x| *x).is_empty());
        assert_eq!(map(&[7u32], |x| *x + 1), vec![8]);
    }
}
