//! 文件系统工具：目录大小统计。
//!
//! 默认使用 `ignore` 并行遍历获取目录总大小（实测较快）。
//! 线程数做了上限控制，避免在外层并行扫描时过度抢占 CPU。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::CancelToken;

fn scan_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4)
}

/// 统一路径分隔符（Windows 下把 `/` 换成 `\`，其他平台保持原样）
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

/// 去重 key：Windows 下同时统一分隔符和大小写。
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

/// 递归统计目录大小（字节），无法读取的条目会跳过。
pub fn directory_size(path: &Path) -> u64 {
    let mut latest = None;
    directory_size_with_mtime(path, &mut latest)
}

/// 递归统计目录大小（字节），并记录最新修改时间到 `latest`。
pub fn directory_size_with_mtime(path: &Path, latest: &mut Option<SystemTime>) -> u64 {
    directory_size_with_mtime_cancellable(path, latest, &CancelToken::default())
}

/// 可取消版本：统计目录大小并记录最新修改时间。
///
/// 使用并行遍历提高速度；取消时会尽快停止后续遍历。
pub fn directory_size_with_mtime_cancellable(
    path: &Path,
    latest: &mut Option<SystemTime>,
    cancel: &CancelToken,
) -> u64 {
    directory_size_with_mtime_cancellable_with_progress(path, latest, cancel, None)
}

/// 可取消版本，并可选把已遍历文件的字节数累加到 `live`（UI 实时进度用）。
pub fn directory_size_with_mtime_cancellable_with_progress(
    path: &Path,
    latest: &mut Option<SystemTime>,
    cancel: &CancelToken,
    live: Option<&AtomicU64>,
) -> u64 {
    directory_stats_cancellable_with_progress(path, latest, cancel, live, None).0
}

/// 目录统计结果：(总字节数, 文件数)。
///
/// `live` 累加已遍历字节、`files` 累加已遍历文件数，两者都只用于 UI 实时显示；
/// 传入 `None` 时不影响统计结果。
pub fn directory_stats_cancellable_with_progress(
    path: &Path,
    latest: &mut Option<SystemTime>,
    cancel: &CancelToken,
    live: Option<&AtomicU64>,
    files: Option<&AtomicU64>,
) -> (u64, u64) {
    if cancel.is_cancelled() {
        return (0, 0);
    }

    let total = Arc::new(AtomicU64::new(0));
    let file_count = Arc::new(AtomicU64::new(0));
    let latest_secs = Arc::new(AtomicU64::new(0));
    let cancelled = Arc::new(AtomicBool::new(false));

    let walker = ignore::WalkBuilder::new(path)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .follow_links(false)
        .threads(scan_threads())
        .build_parallel();

    let total_ref = Arc::clone(&total);
    let file_count_ref = Arc::clone(&file_count);
    let latest_ref = Arc::clone(&latest_secs);
    let cancelled_ref = Arc::clone(&cancelled);
    let cancel_ref = cancel.clone();
    let live_ref = live;
    let files_ref = files;

    walker.run(|| {
        let total = Arc::clone(&total_ref);
        let file_count = Arc::clone(&file_count_ref);
        let latest_secs = Arc::clone(&latest_ref);
        let cancelled = Arc::clone(&cancelled_ref);
        let cancel = cancel_ref.clone();
        Box::new(move |entry| {
            if cancelled.load(Ordering::Relaxed) || cancel.is_cancelled() {
                cancelled.store(true, Ordering::Relaxed);
                return ignore::WalkState::Quit;
            }

            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };

            let Some(file_type) = entry.file_type() else {
                return ignore::WalkState::Continue;
            };
            if file_type.is_symlink() {
                return ignore::WalkState::Continue;
            }

            let Ok(meta) = entry.metadata() else {
                return ignore::WalkState::Continue;
            };

            if file_type.is_file() {
                let len = meta.len();
                total.fetch_add(len, Ordering::Relaxed);
                file_count.fetch_add(1, Ordering::Relaxed);
                // 实时进度：只累加，不影响最终统计结果
                if let Some(live) = live_ref {
                    live.fetch_add(len, Ordering::Relaxed);
                }
                if let Some(files) = files_ref {
                    files.fetch_add(1, Ordering::Relaxed);
                }
            }

            if let Ok(modified) = meta.modified()
                && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
            {
                let secs = dur.as_secs();
                // Relaxed is enough: we only need a max-ish timestamp for display/cache hint.
                let mut cur = latest_secs.load(Ordering::Relaxed);
                while secs > cur {
                    match latest_secs.compare_exchange_weak(
                        cur,
                        secs,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(next) => cur = next,
                    }
                }
            }

            ignore::WalkState::Continue
        })
    });

    let secs = latest_secs.load(Ordering::Relaxed);
    if secs > 0 {
        let t = UNIX_EPOCH + std::time::Duration::from_secs(secs);
        if latest.is_none_or(|l| t > l) {
            *latest = Some(t);
        }
    }

    (
        total.load(Ordering::Relaxed),
        file_count.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sizes_and_mtime_across_many_dirs() {
        let tmp = std::env::temp_dir().join(format!(
            "rutarget-fsutil-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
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
