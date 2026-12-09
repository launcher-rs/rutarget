//! rutarget-cleaner：target 空间安全清理。
//!
//! 清理只删除项目 `target` 目录内的构建产物，永不触碰源码。
//! 四个级别由轻到重：Incremental（增量缓存）→ Debug → Release → All（cargo clean）。

pub mod diagnose;

use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

pub use diagnose::{CleanFailure, FailureKind, detect_in_use};
use rutarget_core::fsutil::directory_size_with_mtime;
use rutarget_core::targetdir;
use rutarget_core::{Error, Result};

/// 清理级别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanLevel {
    /// 只删 incremental 增量编译缓存（最安全，下次编译自动重建）
    Incremental,
    /// 删 debug 系构建产物
    Debug,
    /// 删 release 系构建产物
    Release,
    /// 等价 cargo clean：删除全部构建产物
    All,
}

impl CleanLevel {
    /// 中文名称（用于界面与日志）
    pub fn label(self) -> &'static str {
        match self {
            CleanLevel::Incremental => "incremental 缓存",
            CleanLevel::Debug => "debug 产物",
            CleanLevel::Release => "release 产物",
            CleanLevel::All => "全部产物（cargo clean）",
        }
    }
}

/// 清理结果：释放的空间与遇到的失败诊断。
#[derive(Debug, Default)]
pub struct CleanResult {
    /// 已释放的字节数（失败项为 0，只统计确认删除成功的部分）
    pub freed: u64,
    /// 无法删除的条目（含原因分类与可操作建议）
    pub failures: Vec<CleanFailure>,
}

impl CleanResult {
    /// 是否存在清理失败
    pub fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }
}

/// 清理项目 target 中指定级别的产物，返回释放的字节数。
///
/// 项目未构建（无 target 目录）时返回 0。需要失败诊断时用 [`clean_detailed`]。
pub fn clean(project_path: &Path, level: CleanLevel) -> Result<u64> {
    Ok(clean_detailed(project_path, level)?.freed)
}

/// 带诊断的清理：返回释放空间与每条失败的原因分类。
///
/// 单个目录删除失败不会中断其余目录；cargo clean 失败时降级为手动删除
/// 各 profile 目录，尽量释放空间并如实报告失败项。
pub fn clean_detailed(project_path: &Path, level: CleanLevel) -> Result<CleanResult> {
    let target = targetdir::resolve(project_path);
    if !target.is_dir() {
        return Ok(CleanResult::default());
    }
    match level {
        CleanLevel::Incremental => Ok(remove_incremental(&target)),
        CleanLevel::Debug => Ok(remove_named_profiles(&target, "debug")),
        CleanLevel::Release => Ok(remove_named_profiles(&target, "release")),
        CleanLevel::All => clean_all(project_path, &target),
    }
}

/// 删除 target 下的 incremental 缓存目录。
///
/// 只认构建产物目录（父目录含 deps/build/.fingerprint 或就是 target 根）下的
/// incremental，避免误删 package 源码解包目录里的同名文件夹。
fn remove_incremental(target: &Path) -> CleanResult {
    let mut result = CleanResult::default();
    // target 根（旧布局）
    remove_if_dir(&target.join("incremental"), &mut result);
    // 一级目录（profile 或 <triple>）
    for path in read_dirs(target) {
        if is_profile_parent(&path) {
            remove_if_dir(&path.join("incremental"), &mut result);
        } else if is_triple_dir(&path) {
            // <triple> 再下一级（package 等杂项目录不深入，避免误删源码）
            for sub in read_dirs(&path) {
                if is_profile_parent(&sub) {
                    remove_if_dir(&sub.join("incremental"), &mut result);
                }
            }
        }
    }
    result
}

/// 删除 target 下所有名为 `name` 的构建产物目录（含 `<triple>/name`）
fn remove_named_profiles(target: &Path, name: &str) -> CleanResult {
    let mut result = CleanResult::default();
    remove_if_dir(&target.join(name), &mut result);
    for path in read_dirs(target) {
        if is_triple_dir(&path) {
            remove_if_dir(&path.join(name), &mut result);
        }
    }
    result
}

/// 等价 cargo clean：在项目目录运行 cargo clean。
///
/// cargo clean 失败（常见于个别文件被占用或文件系统损坏）时降级为手动删除
/// 各 profile 目录，尽量释放空间，并如实携带每条失败诊断。
fn clean_all(project_path: &Path, target: &Path) -> Result<CleanResult> {
    let mut latest = None;
    let total_before = directory_size_with_mtime(target, &mut latest);
    let output = Command::new("cargo")
        .arg("clean")
        .current_dir(project_path)
        .output()
        .map_err(|err| Error::Message(format!("无法运行 cargo clean: {err}")))?;
    if output.status.success() {
        return Ok(CleanResult {
            freed: total_before,
            failures: Vec::new(),
        });
    }

    // cargo clean 失败：诊断原因（占用 / 文件系统损坏 / 其他）
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = if stderr.trim().is_empty() {
        format!("cargo clean 失败（退出码 {}）", output.status)
    } else {
        stderr.trim().to_string()
    };
    let failure = CleanFailure {
        path: diagnose::failed_path(&message).unwrap_or_else(|| target.to_path_buf()),
        kind: diagnose::classify_failure(&message),
        message,
    };

    // 降级：手动删除各 profile 目录，绕开 cargo clean 遇错即停的行为
    let mut result = remove_named_profiles(target, "debug");
    let release = remove_named_profiles(target, "release");
    let incremental = remove_incremental(target);
    result.freed += release.freed + incremental.freed;
    result.failures.extend(release.failures);
    result.failures.extend(incremental.failures);

    // 手动删除后 target 已清空（或不存在）说明降级成功，无需再报 cargo clean 的诊断；
    // 否则保留诊断，让用户知道仍有内容删不掉及其原因。
    if target.is_dir() {
        result.failures.push(failure);
    }
    Ok(result)
}

/// 目录下名为 incremental 的子目录是否属于构建产物布局
fn is_profile_parent(path: &Path) -> bool {
    path.join("deps").is_dir()
        || path.join("build").is_dir()
        || path.join(".fingerprint").is_dir()
        || path.join("incremental").is_dir()
}

/// 是否为交叉编译目标目录（名字含 '-' 且内含 debug/release）
fn is_triple_dir(path: &Path) -> bool {
    let is_triple_name = path
        .file_name()
        .map(|n| n.to_string_lossy().contains('-'))
        .unwrap_or(false);
    is_triple_name && (path.join("debug").is_dir() || path.join("release").is_dir())
}

/// 读取目录下的子目录列表（跳过符号链接与读取失败项）
fn read_dirs(path: &Path) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return dirs;
    };
    for entry in read_dir.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            dirs.push(entry.path());
        }
    }
    dirs
}

/// 删除目录并累计结果：删除失败不中断，记录可诊断的失败项
fn remove_if_dir(path: &Path, result: &mut CleanResult) {
    if !path.is_dir() {
        return;
    }
    let mut latest: Option<SystemTime> = None;
    let freed = directory_size_with_mtime(path, &mut latest);
    if let Err(err) = std::fs::remove_dir_all(path) {
        let message = err.to_string();
        result.failures.push(CleanFailure {
            path: path.to_path_buf(),
            kind: diagnose::classify_failure(&message),
            message,
        });
    } else {
        result.freed += freed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 构造一个含增量缓存与 debug/release 产物的 target 布局
    fn make_target(root: &Path) {
        for (dir, size) in [
            ("target/debug/incremental", 100),
            ("target/debug/deps", 200),
            ("target/release/deps", 300),
            ("target/release/incremental", 40),
            ("target/x86_64-pc-windows-msvc/release/incremental", 10),
            ("target/package/crate-1.0/incremental", 999),
        ] {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("f.bin"), vec![0u8; size]).unwrap();
        }
    }

    #[test]
    fn clean_incremental_only_touches_build_cache() {
        let root = std::env::temp_dir().join(format!("rutarget-clean-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_target(&root);
        let freed = clean(&root, CleanLevel::Incremental).unwrap();
        // package 源码里的同名目录不能删
        assert_eq!(freed, 100 + 40 + 10);
        assert!(!root.join("target/debug/incremental").exists());
        assert!(root.join("target/debug/deps").exists());
        assert!(root.join("target/release/deps").exists());
        assert!(root.join("target/package/crate-1.0/incremental").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_debug_removes_debug_profiles() {
        let root = std::env::temp_dir().join(format!("rutarget-clean-dbg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_target(&root);
        let freed = clean(&root, CleanLevel::Debug).unwrap();
        assert_eq!(freed, 300);
        assert!(!root.join("target/debug").exists());
        assert!(root.join("target/release").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_release_removes_release_profiles() {
        let root = std::env::temp_dir().join(format!("rutarget-clean-rel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_target(&root);
        let freed = clean(&root, CleanLevel::Release).unwrap();
        // release(340) + <triple>/release(10)
        assert_eq!(freed, 350);
        assert!(!root.join("target/release").exists());
        assert!(!root.join("target/x86_64-pc-windows-msvc/release").exists());
        assert!(root.join("target/debug").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
