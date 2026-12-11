//! rutarget-analyzer：target 目录空间分析。
//!
//! 识别 target 下的构建产物目录（debug / release / 自定义 profile / 交叉编译
//! `<triple>/debug` 等），并把每个目录分解为 incremental / deps / build / 其余。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rutarget_core::CancelToken;
use rutarget_core::fsutil::directory_stats_cancellable_with_progress;
use rutarget_core::scan_state::TargetCacheEntry;
use rutarget_core::targetdir;
use rutarget_core::{
    Analyzer, ProfileBreakdown, ProjectInfo, Result, TargetBreakdown, TargetDirBreakdown,
};

/// Rust target 目录分析器（实现 [`Analyzer`] trait）
pub struct TargetAnalyzer;

/// target 目录分析结果：空间分解 + 最后构建时间
pub struct TargetScan {
    /// 空间分解
    pub breakdown: TargetBreakdown,
    /// target 内最新修改时间（视为最后构建时间）
    pub last_build: Option<SystemTime>,
    /// target 内的文件数量
    pub file_count: u64,
}

/// 把一次完整扫描结果转成可持久化的缓存条目。
pub fn cache_entry_from(info: &ProjectInfo, fingerprint: i64) -> TargetCacheEntry {
    TargetCacheEntry {
        fingerprint,
        size: info.target_size,
        files: info.file_count,
        last_build: info.last_build.map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        }),
        breakdown: info.breakdown.clone(),
        target_breakdowns: info.target_breakdowns.clone(),
    }
}

/// 缓存命中：用缓存条目重建 `ProjectInfo`（跳过耗时的体积统计）。
pub fn project_info_from_cache(
    path: &std::path::Path,
    name: String,
    target_dirs: Vec<std::path::PathBuf>,
    entry: &TargetCacheEntry,
) -> ProjectInfo {
    ProjectInfo {
        name,
        path: path.to_path_buf(),
        target_dir: target_dirs.first().cloned(),
        target_dirs,
        target_size: entry.size,
        file_count: entry.files,
        breakdown: entry.breakdown.clone(),
        // 旧缓存没有分目录明细时为空，详情面板会退化为只显示合并分解；
        // 下次深度统计后会自动补全。
        target_breakdowns: entry.target_breakdowns.clone(),
        last_build: entry
            .last_build
            .map(|secs| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs.max(0) as u64)),
    }
}

impl Analyzer for TargetAnalyzer {
    /// 扫描单个项目目录：存在 target 就做空间分解，否则返回空结果
    fn scan(&self, path: &Path) -> Result<ProjectInfo> {
        self.scan_with_cancel(path, &CancelToken::default())
    }
}

impl TargetAnalyzer {
    /// 可取消的项目扫描：分析每个子目录时检查令牌，取消则尽早返回
    pub fn scan_with_cancel(&self, path: &Path, cancel: &CancelToken) -> Result<ProjectInfo> {
        self.scan_with_cancel_and_progress(path, cancel, None)
    }

    /// 可取消的项目扫描，并把已遍历字节数累加到 `live` 供 UI 实时显示。
    pub fn scan_with_cancel_and_progress(
        &self,
        path: &Path,
        cancel: &CancelToken,
        live: Option<&AtomicU64>,
    ) -> Result<ProjectInfo> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        // 一个项目可能同时有 target 与 target-shim（CARGO_TARGET_DIR 指定），
        // 两者都要计入空间占用；主目录始终是配置/默认的 target。
        let target_dirs: Vec<PathBuf> = targetdir::all(path)
            .into_iter()
            .filter(|dir| dir.is_dir())
            .collect();
        if target_dirs.is_empty() {
            return Ok(ProjectInfo {
                name,
                path: path.to_path_buf(),
                target_dir: None,
                target_dirs: Vec::new(),
                target_size: 0,
                file_count: 0,
                breakdown: None,
                target_breakdowns: Vec::new(),
                last_build: None,
            });
        }
        let multi = target_dirs.len() > 1;
        let mut breakdown = TargetBreakdown::default();
        let mut target_breakdowns: Vec<TargetDirBreakdown> = Vec::new();
        let mut last_build: Option<SystemTime> = None;
        let mut file_count = 0u64;
        for dir in &target_dirs {
            let scan = analyze_target_cancellable_with_progress(dir, cancel, live)?;
            last_build = last_build.max(scan.last_build);
            file_count += scan.file_count;
            target_breakdowns.push(TargetDirBreakdown {
                path: dir.clone(),
                breakdown: scan.breakdown.clone(),
            });
            if multi {
                // 多目录时，profile 名加目录前缀，避免 debug/release 重名。
                let prefix = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                for mut profile in scan.breakdown.profiles {
                    profile.name = format!("{prefix}/{}", profile.name);
                    breakdown.profiles.push(profile);
                }
                breakdown.total += scan.breakdown.total;
                breakdown.other += scan.breakdown.other;
            } else {
                breakdown = scan.breakdown;
            }
        }
        breakdown
            .profiles
            .sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
        Ok(ProjectInfo {
            name,
            path: path.to_path_buf(),
            target_dir: target_dirs.first().cloned(),
            target_dirs,
            target_size: breakdown.total,
            file_count,
            breakdown: Some(breakdown),
            target_breakdowns,
            last_build,
        })
    }
}

/// target 根下单个条目的元信息（用于并行扫描）
struct EntryMeta {
    path: PathBuf,
    name: String,
    is_dir: bool,
    len: u64,
    modified: Option<SystemTime>,
}

/// 单个条目的扫描结果
enum EntryScan {
    /// target 根下的文件，或整体计入 other 的目录
    Other {
        size: u64,
        latest: Option<SystemTime>,
    },
    /// 构建产物目录（debug / release / 自定义 profile）
    Profile {
        profile: ProfileBreakdown,
        latest: Option<SystemTime>,
    },
    /// 交叉编译目标目录：`<triple>/debug`、`<triple>/release` 等
    Triple {
        profiles: Vec<ProfileBreakdown>,
        other: u64,
        latest: Option<SystemTime>,
    },
}

/// 分析 target 目录：返回空间分解与最后构建时间
///
/// target 根下的条目（profiles / 交叉编译目录 / 其余目录）并行扫描；
/// 体积最大的场景是多个 profile 目录各自深递归，线程间互不干扰。
pub fn analyze_target(target_dir: &Path) -> Result<TargetScan> {
    analyze_target_cancellable(target_dir, &CancelToken::default())
}

/// 可取消版本：分析 target 根下的条目时检查令牌
pub fn analyze_target_cancellable(target_dir: &Path, cancel: &CancelToken) -> Result<TargetScan> {
    analyze_target_cancellable_with_progress(target_dir, cancel, None)
}

/// 可取消版本，并把已遍历字节数累加到 `live`（UI 实时进度用）。
pub fn analyze_target_cancellable_with_progress(
    target_dir: &Path,
    cancel: &CancelToken,
    live: Option<&AtomicU64>,
) -> Result<TargetScan> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(target_dir)?.flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        entries.push(EntryMeta {
            path: entry.path(),
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: file_type.is_dir(),
            len: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    let mut latest: Option<SystemTime> = None;
    let mut breakdown = TargetBreakdown::default();
    // 文件数在遍历时顺带累计，不需要额外扫一遍
    let files = AtomicU64::new(0);
    for entry in &entries {
        if cancel.is_cancelled() {
            break;
        }
        latest = latest.max(entry.modified);
        let scan = scan_target_entry(entry, cancel, live, Some(&files));
        match scan {
            EntryScan::Other {
                size,
                latest: entry_latest,
            } => {
                breakdown.total += size;
                breakdown.other += size;
                latest = latest.max(entry_latest);
            }
            EntryScan::Profile {
                profile,
                latest: entry_latest,
            } => {
                breakdown.total += profile.total;
                breakdown.profiles.push(profile);
                latest = latest.max(entry_latest);
            }
            EntryScan::Triple {
                profiles,
                other,
                latest: entry_latest,
            } => {
                for profile in profiles {
                    breakdown.total += profile.total;
                    breakdown.profiles.push(profile);
                }
                breakdown.total += other;
                breakdown.other += other;
                latest = latest.max(entry_latest);
            }
        }
    }

    breakdown
        .profiles
        .sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
    Ok(TargetScan {
        breakdown,
        last_build: latest,
        file_count: files.load(Ordering::Relaxed),
    })
}

/// 扫描 target 根下的单个条目（并行执行的单元）
fn scan_target_entry(
    entry: &EntryMeta,
    cancel: &CancelToken,
    live: Option<&AtomicU64>,
    files: Option<&AtomicU64>,
) -> EntryScan {
    if cancel.is_cancelled() {
        return EntryScan::Other {
            size: 0,
            latest: None,
        };
    }
    if !entry.is_dir {
        // target 根下的杂项文件（.rustc_info.json、CACHEDIR.TAG 等）
        if let Some(live) = live {
            live.fetch_add(entry.len, Ordering::Relaxed);
        }
        if let Some(files) = files {
            files.fetch_add(1, Ordering::Relaxed);
        }
        return EntryScan::Other {
            size: entry.len,
            latest: entry.modified,
        };
    }
    if is_profile_dir(&entry.name, &entry.path) {
        let (profile, latest) = analyze_profile(&entry.name, &entry.path, cancel, live, files);
        return EntryScan::Profile { profile, latest };
    }
    if is_triple_dir(&entry.name, &entry.path) {
        let (profiles, other, latest) =
            analyze_triple_dir(&entry.name, &entry.path, cancel, live, files);
        return EntryScan::Triple {
            profiles,
            other,
            latest,
        };
    }
    // package、tmp 等整体计入 other
    let mut latest = None;
    let (size, _) =
        directory_stats_cancellable_with_progress(&entry.path, &mut latest, cancel, live, files);
    EntryScan::Other { size, latest }
}

/// 是否为构建产物目录：直接含 deps/build/incremental 之一，或名为 debug/release
fn is_profile_dir(name: &str, path: &Path) -> bool {
    matches!(name, "debug" | "release")
        || path.join("deps").is_dir()
        || path.join("build").is_dir()
        || path.join("incremental").is_dir()
}

/// 是否为交叉编译目标目录：名字形如 `x86_64-pc-windows-msvc` 且内含 debug/release
fn is_triple_dir(name: &str, path: &Path) -> bool {
    name.contains('-') && (path.join("debug").is_dir() || path.join("release").is_dir())
}

/// 分析 `<triple>` 下一级的构建产物目录，其余计入 other
fn analyze_triple_dir(
    name: &str,
    path: &Path,
    cancel: &CancelToken,
    live: Option<&AtomicU64>,
    files: Option<&AtomicU64>,
) -> (Vec<ProfileBreakdown>, u64, Option<SystemTime>) {
    let mut profiles = Vec::new();
    let mut other = 0;
    let mut latest = None;
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return (profiles, other, latest);
    };
    for entry in read_dir.flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let sub_path = entry.path();
        let sub_name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() && is_profile_dir(&sub_name, &sub_path) {
            let (profile, sub_latest) = analyze_profile(
                &format!("{name}/{sub_name}"),
                &sub_path,
                cancel,
                live,
                files,
            );
            profiles.push(profile);
            latest = latest.max(sub_latest);
        } else {
            let mut sub_latest = None;
            let (size, _) = directory_stats_cancellable_with_progress(
                &sub_path,
                &mut sub_latest,
                cancel,
                live,
                files,
            );
            other += size;
            latest = latest.max(sub_latest);
        }
    }
    (profiles, other, latest)
}

/// 分析单个构建产物目录：incremental / deps / build / 其余
fn analyze_profile(
    name: &str,
    path: &Path,
    cancel: &CancelToken,
    live: Option<&AtomicU64>,
    files: Option<&AtomicU64>,
) -> (ProfileBreakdown, Option<SystemTime>) {
    let mut profile = ProfileBreakdown {
        name: name.to_string(),
        ..Default::default()
    };
    let mut latest = None;
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return (profile, latest);
    };
    for entry in read_dir.flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let sub_path = entry.path();
        let sub_name = entry.file_name().to_string_lossy().into_owned();
        let size = if file_type.is_dir() {
            let (size, _) = directory_stats_cancellable_with_progress(
                &sub_path,
                &mut latest,
                cancel,
                live,
                files,
            );
            size
        } else {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if let Some(live) = live {
                live.fetch_add(meta.len(), Ordering::Relaxed);
            }
            if let Some(files) = files {
                files.fetch_add(1, Ordering::Relaxed);
            }
            if let Ok(modified) = meta.modified()
                && latest.is_none_or(|t| modified > t)
            {
                latest = Some(modified);
            }
            meta.len()
        };
        match sub_name.as_str() {
            "incremental" => profile.incremental += size,
            "deps" => profile.deps += size,
            "build" => profile.build += size,
            _ => profile.other += size,
        }
        profile.total += size;
    }
    (profile, latest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_tree(root: &Path) {
        // target/debug/{incremental:100B, deps:200B, build:50B, .fingerprint:10B}
        for (dir, size) in [
            ("target/debug/incremental", 100),
            ("target/debug/deps", 200),
            ("target/debug/build", 50),
            ("target/debug/.fingerprint", 10),
            // target/release/{deps:500B}
            ("target/release/deps", 500),
            // target/package（other）
            ("target/package/crate-1.0", 300),
            // 交叉编译：<triple>/release/{incremental:40B, deps:60B}
            ("target/x86_64-pc-windows-msvc/release/incremental", 40),
            ("target/x86_64-pc-windows-msvc/release/deps", 60),
        ] {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file.bin"), vec![0u8; size]).unwrap();
        }
    }

    #[test]
    fn analyze_target_breakdown() {
        let tmp =
            std::env::temp_dir().join(format!("rutarget-analyzer-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        make_tree(&tmp);

        let scan = analyze_target(&tmp.join("target")).unwrap();
        let b = &scan.breakdown;
        assert_eq!(b.total, 100 + 200 + 50 + 10 + 500 + 300 + 40 + 60);
        assert_eq!(b.other, 300);
        assert_eq!(b.debug_size(), 360);
        assert_eq!(b.release_size(), 500 + 100);
        assert_eq!(b.incremental_size(), 140);

        let debug = b.profiles.iter().find(|p| p.name == "debug").unwrap();
        assert_eq!(debug.incremental, 100);
        assert_eq!(debug.deps, 200);
        assert_eq!(debug.build, 50);
        assert_eq!(debug.other, 10);
        assert!(
            b.profiles
                .iter()
                .any(|p| p.name == "x86_64-pc-windows-msvc/release")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scan_without_target_is_empty() {
        let tmp =
            std::env::temp_dir().join(format!("rutarget-analyzer-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let info = TargetAnalyzer.scan(&tmp).unwrap();
        assert_eq!(info.target_size, 0);
        assert!(info.breakdown.is_none());
        assert!(info.last_build.is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scan_includes_target_shim() {
        let tmp =
            std::env::temp_dir().join(format!("rutarget-analyzer-shim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("Cargo.toml"), "[package]").unwrap();
        for (dir, size) in [("target/debug/deps", 100), ("target-shim/debug/deps", 250)] {
            let path = tmp.join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("file.bin"), vec![0u8; size]).unwrap();
        }
        fs::write(tmp.join("target-shim/CACHEDIR.TAG"), "tag").unwrap();

        let info = TargetAnalyzer.scan(&tmp).unwrap();
        assert_eq!(info.target_dirs.len(), 2);
        // 250 + 100 字节产物，外加 target-shim 的 CACHEDIR.TAG 3 字节
        assert_eq!(info.target_size, 353);
        assert!(
            info.breakdown
                .as_ref()
                .unwrap()
                .profiles
                .iter()
                .any(|p| p.name == "target-shim/debug")
        );
        assert_eq!(info.breakdown.as_ref().unwrap().debug_size(), 350);
        // 三个文件：target/debug/deps/file.bin、target-shim/debug/deps/file.bin、
        // target-shim/CACHEDIR.TAG
        assert_eq!(info.file_count, 3);

        let _ = fs::remove_dir_all(&tmp);
    }
}
