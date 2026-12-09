//! rutarget-cleaner：target 空间安全清理。
//!
//! 清理只删除项目 `target` 目录内的构建产物，永不触碰源码。
//! 四个级别由轻到重：Incremental（增量缓存）→ Debug → Release → All（cargo clean）。

use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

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

/// 清理项目 target 中指定级别的产物，返回释放的字节数。
///
/// 项目未构建（无 target 目录）时返回 0。
pub fn clean(project_path: &Path, level: CleanLevel) -> Result<u64> {
    let target = targetdir::resolve(project_path);
    if !target.is_dir() {
        return Ok(0);
    }
    match level {
        CleanLevel::Incremental => remove_incremental(&target),
        CleanLevel::Debug => remove_named_profiles(&target, "debug"),
        CleanLevel::Release => remove_named_profiles(&target, "release"),
        CleanLevel::All => clean_all(project_path, &target),
    }
}

/// 删除 target 下的 incremental 缓存目录。
///
/// 只认构建产物目录（父目录含 deps/build/.fingerprint 或就是 target 根）下的
/// incremental，避免误删 package 源码解包目录里的同名文件夹。
fn remove_incremental(target: &Path) -> Result<u64> {
    let mut freed = 0u64;
    // target 根（旧布局）
    freed += remove_if_dir(&target.join("incremental"))?;
    // 一级目录（profile 或 <triple>）
    for entry in read_dirs(target)? {
        let path = entry;
        if is_profile_parent(&path) {
            freed += remove_if_dir(&path.join("incremental"))?;
        } else if is_triple_dir(&path) {
            // <triple> 再下一级（package 等杂项目录不深入，避免误删源码）
            for sub in read_dirs(&path)? {
                if is_profile_parent(&sub) {
                    freed += remove_if_dir(&sub.join("incremental"))?;
                }
            }
        }
    }
    Ok(freed)
}

/// 删除 target 下所有名为 `name` 的构建产物目录（含 `<triple>/name`）
fn remove_named_profiles(target: &Path, name: &str) -> Result<u64> {
    let mut freed = 0u64;
    freed += remove_if_dir(&target.join(name))?;
    for entry in read_dirs(target)? {
        let path = entry;
        if is_triple_dir(&path) {
            freed += remove_if_dir(&path.join(name))?;
        }
    }
    Ok(freed)
}

/// 等价 cargo clean：在项目目录运行 cargo clean。
///
/// cargo 不可用或执行失败时返回错误（不做静默降级删除）。
fn clean_all(project_path: &Path, target: &Path) -> Result<u64> {
    let mut latest = None;
    let freed = directory_size_with_mtime(target, &mut latest);
    let status = Command::new("cargo")
        .arg("clean")
        .current_dir(project_path)
        .status()
        .map_err(|err| Error::Message(format!("无法运行 cargo clean: {err}")))?;
    if !status.success() {
        return Err(Error::Message("cargo clean 执行失败".to_string()));
    }
    Ok(freed)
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
fn read_dirs(path: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut dirs = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return Ok(dirs);
    };
    for entry in read_dir.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// 删除目录：返回释放的字节数（不存在返回 0）
fn remove_if_dir(path: &Path) -> Result<u64> {
    if !path.is_dir() {
        return Ok(0);
    }
    let mut latest: Option<SystemTime> = None;
    let freed = directory_size_with_mtime(path, &mut latest);
    std::fs::remove_dir_all(path)?;
    Ok(freed)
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
