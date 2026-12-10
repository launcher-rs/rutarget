//! rutarget-cleaner：target 空间安全清理。
//!
//! 清理只删除项目 `target` 目录内的构建产物，永不触碰源码。
//! 四个级别由轻到重：Incremental（增量缓存）→ Debug → Release → All（cargo clean）。

pub mod diagnose;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    // target 与 target-shim 等目录都要清理；all() 只把带 Cargo 产物标记的
    // target-* 目录算进来，普通的同名前缀目录不会误删。
    let targets: Vec<PathBuf> = targetdir::all(project_path)
        .into_iter()
        .filter(|dir| dir.is_dir())
        .collect();
    if targets.is_empty() {
        return Ok(CleanResult::default());
    }
    match level {
        CleanLevel::Incremental => {
            let mut result = CleanResult::default();
            for target in &targets {
                merge_result(&mut result, remove_incremental(target));
            }
            Ok(result)
        }
        CleanLevel::Debug => {
            let mut result = CleanResult::default();
            for target in &targets {
                merge_result(&mut result, remove_named_profiles(target, "debug"));
            }
            Ok(result)
        }
        CleanLevel::Release => {
            let mut result = CleanResult::default();
            for target in &targets {
                merge_result(&mut result, remove_named_profiles(target, "release"));
            }
            Ok(result)
        }
        CleanLevel::All => clean_all(project_path, &targets),
    }
}

/// 合并多个 target 目录的清理结果
fn merge_result(total: &mut CleanResult, part: CleanResult) {
    total.freed += part.freed;
    total.failures.extend(part.failures);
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
fn clean_all(project_path: &Path, targets: &[PathBuf]) -> Result<CleanResult> {
    let mut total_before = 0u64;
    for target in targets {
        let mut latest = None;
        total_before += directory_size_with_mtime(target, &mut latest);
    }

    // 主目录直接 cargo clean；额外目录通过 CARGO_TARGET_DIR 指定，
    // 避免只清掉 target 而漏掉 target-shim 里的自定义 profile。
    let mut cargo_failures = Vec::new();
    for (ix, target) in targets.iter().enumerate() {
        let mut cmd = Command::new("cargo");
        cmd.arg("clean").current_dir(project_path);
        // GUI 程序里启动子进程默认会闪一个控制台窗口，这里强制隐藏
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// `CREATE_NO_WINDOW`：不新建控制台窗口
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if ix > 0 {
            cmd.env("CARGO_TARGET_DIR", target);
        }
        let output = cmd
            .output()
            .map_err(|err| Error::Message(format!("无法运行 cargo clean: {err}")))?;
        if output.status.success() {
            continue;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = if stderr.trim().is_empty() {
            format!("cargo clean 失败（退出码 {}）", output.status)
        } else {
            stderr.trim().to_string()
        };
        cargo_failures.push(CleanFailure {
            path: diagnose::failed_path(&message).unwrap_or_else(|| target.clone()),
            kind: diagnose::classify_failure(&message),
            message,
        });
    }
    if cargo_failures.is_empty() {
        return Ok(CleanResult {
            freed: total_before,
            failures: Vec::new(),
        });
    }

    // 降级：手动删除各 profile 目录，绕开 cargo clean 遇错即停的行为
    let mut result = CleanResult::default();
    for target in targets {
        merge_result(&mut result, remove_named_profiles(target, "debug"));
        merge_result(&mut result, remove_named_profiles(target, "release"));
        merge_result(&mut result, remove_incremental(target));
    }

    // 仍有目录残留时补上 cargo clean 的诊断；已被手动删除成功的不再报错。
    for failure in cargo_failures {
        let still_there = if failure.path.is_absolute() {
            targets.iter().any(|target| {
                target.is_dir()
                    && (failure.path.starts_with(target) || target.starts_with(&failure.path))
            })
        } else {
            // cargo stderr 里的路径可能是相对路径，无法精确对应，保留诊断即可
            targets.iter().any(|target| target.is_dir())
        };
        if still_there
            && !result
                .failures
                .iter()
                .any(|existing| existing.path == failure.path)
        {
            result.failures.push(failure);
        }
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
/// 删除目录：优先快速整目录删除；失败时降级为尽力删除（跳过单个失败项并报告）。
fn remove_if_dir(path: &Path, result: &mut CleanResult) {
    if !path.is_dir() {
        return;
    }
    // Fast path.
    let mut latest: Option<SystemTime> = None;
    let planned_freed = directory_size_with_mtime(path, &mut latest);
    if std::fs::remove_dir_all(path).is_ok() {
        result.freed += planned_freed;
        return;
    }

    // Best-effort fallback: remove what can be removed, report what cannot.
    let (freed, failures) = remove_tree_best_effort(path);
    result.freed += freed;
    result.failures.extend(failures);

    // If directory disappeared after best-effort cleanup, ensure accounting is not under-reported.
    if !path.exists() && freed < planned_freed && result.failures.is_empty() {
        result.freed = result.freed.saturating_add(planned_freed - freed);
    }
}

fn remove_file_best_effort(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            // Retry after clearing read-only attribute.
            if let Ok(meta) = std::fs::metadata(path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(path, perms);
                    return std::fs::remove_file(path);
                }
            }
            Err(err)
        }
    }
}

fn remove_tree_best_effort(path: &Path) -> (u64, Vec<CleanFailure>) {
    let mut freed = 0u64;
    let mut failures = Vec::new();

    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(err) => {
            failures.push(CleanFailure {
                path: path.to_path_buf(),
                kind: diagnose::classify_failure(&err.to_string()),
                message: err.to_string(),
            });
            return (0, failures);
        }
    };

    for entry in entries.flatten() {
        let child = entry.path();
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(err) => {
                failures.push(CleanFailure {
                    path: child,
                    kind: diagnose::classify_failure(&err.to_string()),
                    message: err.to_string(),
                });
                continue;
            }
        };

        if file_type.is_symlink() {
            continue;
        }

        if file_type.is_dir() {
            let (child_freed, mut child_failures) = remove_tree_best_effort(&child);
            freed += child_freed;
            failures.append(&mut child_failures);
            if child.exists() {
                let _ = std::fs::remove_dir(&child);
            }
            continue;
        }

        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        match remove_file_best_effort(&child) {
            Ok(()) => freed += size,
            Err(err) => failures.push(CleanFailure {
                path: child,
                kind: diagnose::classify_failure(&err.to_string()),
                message: err.to_string(),
            }),
        }
    }

    // Remove root dir if empty now.
    if path.exists() {
        let _ = std::fs::remove_dir(path);
    }

    (freed, failures)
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

    #[test]
    fn clean_debug_also_removes_target_shim() {
        let root = std::env::temp_dir().join(format!("rutarget-clean-shim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_target(&root);
        let shim = root.join("target-shim/debug/deps");
        fs::create_dir_all(&shim).unwrap();
        fs::write(shim.join("f.bin"), vec![0u8; 250]).unwrap();
        fs::write(root.join("target-shim/CACHEDIR.TAG"), "tag").unwrap();

        let freed = clean(&root, CleanLevel::Debug).unwrap();
        assert_eq!(freed, 300 + 250);
        assert!(!root.join("target/debug").exists());
        assert!(!root.join("target-shim/debug").exists());
        assert!(root.join("target-shim/CACHEDIR.TAG").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_missing_target_returns_zero() {
        let root =
            std::env::temp_dir().join(format!("rutarget-clean-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let result = clean_detailed(&root, CleanLevel::Debug).unwrap();
        assert_eq!(result.freed, 0);
        assert!(!result.has_failures());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_detailed_removes_readonly_files() {
        let root =
            std::env::temp_dir().join(format!("rutarget-clean-readonly-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("target/debug/incremental");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("locked.bin");
        fs::write(&file, vec![0u8; 128]).unwrap();
        let mut perms = fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms).unwrap();

        let result = clean_detailed(&root, CleanLevel::Incremental).unwrap();
        assert_eq!(result.freed, 128);
        assert!(!result.has_failures());
        assert!(!root.join("target/debug/incremental").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_incremental_handles_multiple_profiles_and_triples() {
        let root =
            std::env::temp_dir().join(format!("rutarget-clean-multi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (dir, size) in [
            ("target/debug/incremental", 10u64),
            ("target/release/incremental", 20),
            ("target/x86_64-pc-windows-msvc/debug/incremental", 30),
            ("target/x86_64-pc-windows-msvc/release/incremental", 40),
            ("target/debug/deps", 999),
        ] {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("f.bin"), vec![0u8; size as usize]).unwrap();
        }

        let result = clean_detailed(&root, CleanLevel::Incremental).unwrap();
        assert_eq!(result.freed, 100);
        assert!(!result.has_failures());
        assert!(!root.join("target/debug/incremental").exists());
        assert!(!root.join("target/release/incremental").exists());
        assert!(
            !root
                .join("target/x86_64-pc-windows-msvc/debug/incremental")
                .exists()
        );
        assert!(
            !root
                .join("target/x86_64-pc-windows-msvc/release/incremental")
                .exists()
        );
        assert!(root.join("target/debug/deps").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn clean_best_effort_skips_locked_file_and_reports_it() {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x00000001;
        const FILE_SHARE_WRITE: u32 = 0x00000002;

        let root =
            std::env::temp_dir().join(format!("rutarget-clean-locked-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("target/debug/deps");
        fs::create_dir_all(&dir).unwrap();

        let locked = dir.join("locked.dll");
        let deletable = dir.join("ok.bin");
        fs::write(&locked, vec![1u8; 64]).unwrap();
        fs::write(&deletable, vec![2u8; 32]).unwrap();

        // Keep file open without FILE_SHARE_DELETE to simulate a running process (e.g. cargo-built exe).
        let _handle = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&locked)
            .unwrap();

        let result = clean_detailed(&root, CleanLevel::Debug).unwrap();
        // deletable file should be removed; locked file should be reported
        assert!(result.freed >= 32);
        assert!(result.has_failures());
        assert!(
            result
                .failures
                .iter()
                .any(|f| f.path.ends_with("locked.dll"))
        );
        assert!(!deletable.exists());
        assert!(locked.exists());

        drop(_handle);
        let _ = fs::remove_dir_all(&root);
    }
}
