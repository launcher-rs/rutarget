//! 清理失败诊断：检测占用（正在运行的程序）、分类 IO 错误并给出可操作建议。

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rutarget_core::targetdir;

/// 最多检查的可执行文件数（控制同步扫描开销，避免弹对话框时卡顿）
const MAX_EXE_CHECK: usize = 256;

/// 同步检测的时间预算。
///
/// 这个检测在弹确认框之前同步执行，扫描同时进行时磁盘很忙，
/// 没有预算就可能把界面卡住好几秒；宁可少查几个文件也不能卡 UI。
const CHECK_BUDGET: Duration = Duration::from_millis(120);

/// 清理失败类别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 文件被占用（程序正在运行 / 句柄未释放 / 权限不足）
    InUse,
    /// 文件系统损坏，需 chkdsk 修复
    Corrupt,
    /// 其他未知原因
    Other,
}

impl FailureKind {
    /// 面向用户的可操作建议
    pub fn advice(self) -> &'static str {
        match self {
            Self::InUse => {
                "文件被占用或没有权限：请先关闭正在运行的程序（含 IDE 调试进程），或以管理员身份运行后重试。"
            }
            Self::Corrupt => {
                "文件系统可能有错误：请以管理员身份运行 chkdsk /f <盘符>: 修复磁盘后重试。"
            }
            Self::Other => "请查看下方原始错误信息后重试。",
        }
    }
}

/// 单条清理失败诊断
#[derive(Debug, Clone)]
pub struct CleanFailure {
    /// 无法删除的文件或目录
    pub path: PathBuf,
    /// 失败类别
    pub kind: FailureKind,
    /// 原始错误信息
    pub message: String,
}

impl CleanFailure {
    /// 可操作建议
    pub fn advice(&self) -> &'static str {
        self.kind.advice()
    }
}

/// 检测项目 target 下被占用（正在运行）的可执行文件。
///
/// Windows 上正在运行的 .exe / .dll 无法以写方式打开，据此判断占用。
/// 其他平台上运行中的文件通常仍可写，检测自然为空（无害）。
/// 为保证弹确认框时的响应速度，最多检查 `MAX_EXE_CHECK` 个文件，
/// 且整个检测有 [`CHECK_BUDGET`] 的时间预算（超时即返回已查到的结果）。
pub fn detect_in_use(project_path: &Path) -> Vec<PathBuf> {
    detect_in_use_many(std::slice::from_ref(&project_path.to_path_buf()))
}

/// 批量版本的占用检测：所有项目共享同一个时间预算与检查上限。
///
/// 逐个项目各算一份预算会让批量清理前的检测随选中数量线性变慢
/// （N 个项目最坏 N × 120ms，全部发生在 UI 线程），因此这里统一限流。
pub fn detect_in_use_many(project_paths: &[PathBuf]) -> Vec<PathBuf> {
    // 只有 Windows 会锁定运行中的可执行文件；Unix 允许删除运行中的文件，
    // 且只读文件也会导致写打开失败，误报率高，故不做检测。
    if cfg!(not(windows)) {
        return Vec::new();
    }
    let deadline = Instant::now() + CHECK_BUDGET;
    let mut candidates = Vec::new();
    for project_path in project_paths {
        if Instant::now() >= deadline || candidates.len() >= MAX_EXE_CHECK {
            break;
        }
        for target in targetdir::all(project_path) {
            if Instant::now() >= deadline || candidates.len() >= MAX_EXE_CHECK {
                break;
            }
            if target.is_dir() {
                collect_executables(&target, &mut candidates, 0, deadline);
            }
        }
    }
    candidates
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .filter(|p| is_locked(p))
        .collect()
}

/// 递归收集可执行文件（限制深度、数量与时间预算）
fn collect_executables(dir: &Path, out: &mut Vec<PathBuf>, depth: usize, deadline: Instant) {
    if out.len() >= MAX_EXE_CHECK || depth > 4 || Instant::now() >= deadline {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        if out.len() >= MAX_EXE_CHECK || Instant::now() >= deadline {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // package 是源码解包目录，不可能存在运行中的程序
            if depth == 0 && name == "package" {
                continue;
            }
            collect_executables(&entry.path(), out, depth + 1, deadline);
        } else if file_type.is_file() && is_executable_name(&entry.path()) {
            out.push(entry.path());
        }
    }
}

fn is_executable_name(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("dll"))
}

/// 无法以写方式打开视为被锁定/占用
fn is_locked(path: &Path) -> bool {
    OpenOptions::new().write(true).open(path).is_err()
}

/// 按错误文本分类失败原因
pub fn classify_failure(text: &str) -> FailureKind {
    let lower = text.to_lowercase();
    // Windows: 1392 = ERROR_FILE_CORRUPT, 1393 = ERROR_DISK_CORRUPT
    if has_os_error(text, 1392)
        || has_os_error(text, 1393)
        || lower.contains("corrupted")
        || lower.contains("损坏")
        || lower.contains("unreadable")
    {
        return FailureKind::Corrupt;
    }
    // 32 = ERROR_SHARING_VIOLATION, 5 = ERROR_ACCESS_DENIED
    if has_os_error(text, 32)
        || has_os_error(text, 5)
        || lower.contains("being used by another process")
        || lower.contains("sharing violation")
        || lower.contains("access is denied")
        || lower.contains("permission denied")
        || lower.contains("denied")
        || lower.contains("locked")
        || lower.contains("占用")
        || lower.contains("拒绝访问")
    {
        return FailureKind::InUse;
    }
    FailureKind::Other
}

fn has_os_error(text: &str, code: u32) -> bool {
    text.contains(&format!("os error {code}"))
}

/// 从命令行清理输出中提取失败文件路径（兼容历史日志格式）
pub fn failed_path(stderr: &str) -> Option<PathBuf> {
    for line in stderr.lines() {
        if !line.contains("failed to remove") && !line.contains("error:") {
            continue;
        }
        if let Some(start) = line.find('`')
            && let Some(end) = line[start + 1..].find('`')
        {
            let path = &line[start + 1..start + 1 + end];
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_in_use_and_corrupt() {
        assert_eq!(
            classify_failure("Access is denied. (os error 5)"),
            FailureKind::InUse
        );
        assert_eq!(
            classify_failure(
                "The process cannot access the file because it is being used by another process. (os error 32)"
            ),
            FailureKind::InUse
        );
        assert_eq!(
            classify_failure("The file or directory is corrupted and unreadable. (os error 1392)"),
            FailureKind::Corrupt
        );
        assert_eq!(
            classify_failure("The disk structure is corrupted and unreadable. (os error 1393)"),
            FailureKind::Corrupt
        );
        assert_eq!(classify_failure("something else"), FailureKind::Other);
    }

    #[test]
    fn parse_failed_path_from_stderr() {
        let stderr = "error: failed to remove file `C:\\work\\p\\target\\debug\\app.exe`\n\nCaused by:\n  Access is denied. (os error 5)";
        assert_eq!(
            failed_path(stderr),
            Some(PathBuf::from("C:\\work\\p\\target\\debug\\app.exe"))
        );
    }
}
