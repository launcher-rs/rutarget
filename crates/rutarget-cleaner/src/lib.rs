//! rutarget-cleaner：target 空间安全清理。
//!
//! 清理只删除项目 `target` 目录内的构建产物，永不触碰源码。
//! 四个级别由轻到重：Incremental（增量缓存）→ Debug → Release → All（全部构建产物）。

pub mod diagnose;

use std::path::{Path, PathBuf};

pub use diagnose::{CleanFailure, FailureKind, detect_in_use, detect_in_use_many};
use rutarget_core::{CancelToken, Result, targetdir};

/// 清理级别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanLevel {
    /// 只删 incremental 增量编译缓存（最安全，下次编译自动重建）
    Incremental,
    /// 删 debug 系构建产物
    Debug,
    /// 删 release 系构建产物
    Release,
    /// 用内置算法删除全部构建产物（按字节统计，可给出实时进度，不等待 cargo 锁）
    All,
    /// 调用官方 `cargo clean` 删除全部产物（会等待 target 锁，无细粒度进度）
    CargoAll,
}

impl CleanLevel {
    /// 中文名称（用于界面与日志）
    pub fn label(self) -> &'static str {
        match self {
            CleanLevel::Incremental => "incremental 缓存",
            CleanLevel::Debug => "debug 产物",
            CleanLevel::Release => "release 产物",
            CleanLevel::All => "全部产物",
            CleanLevel::CargoAll => "官方 cargo clean（等待锁）",
        }
    }
}

/// 清理结果：释放的空间与遇到的失败诊断。
#[derive(Debug, Default)]
pub struct CleanResult {
    /// 已释放的字节数（失败项为 0，只统计确认删除成功的部分）
    pub freed: u64,
    /// 已删除的文件数量（用于按文件数展示进度）
    pub files: u64,
    /// 无法删除的条目（含原因分类与可操作建议）
    pub failures: Vec<CleanFailure>,
    /// 是否因取消而提前停止（已释放的部分保留，未处理项不再继续）
    pub cancelled: bool,
}

impl CleanResult {
    /// 是否存在清理失败
    pub fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }

    /// 是否被用户取消
    pub fn was_cancelled(&self) -> bool {
        self.cancelled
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
/// 单个目录删除失败不会中断其余目录，尽量释放空间并如实报告失败项。
pub fn clean_detailed(project_path: &Path, level: CleanLevel) -> Result<CleanResult> {
    clean_detailed_with_progress(project_path, level, &mut |_, _| {})
}

/// 带进度回调的清理：`on_freed` 在删除过程中被反复调用，参数是**本次调用新增**
/// 释放的 (字节数, 文件数)，调用方累加即得已释放总量，可据此驱动进度。
///
/// 默认不调用 `cargo clean` 子进程：那会去抢 target 目录锁，一旦有别处的 `cargo build`
/// 正在跑就会一直等锁，看起来像卡死。这里直接删目录，遇到被占用的文件只记录并跳过。
/// `CleanLevel::CargoAll` 是显式例外：调用官方 cargo clean，适合确认没有其他 cargo 在跑的场景。
pub fn clean_detailed_with_progress(
    project_path: &Path,
    level: CleanLevel,
    on_freed: &mut dyn FnMut(u64, u64),
) -> Result<CleanResult> {
    clean_detailed_cancellable(project_path, level, on_freed, &CancelToken::default())
}

/// 可取消的清理：在拆块、并行删除、cargo clean 等待等热点检查 `cancel`，
/// 收到取消后尽快停止，已释放的部分如实计入结果。
///
/// GUI 的「取消清理」按钮走这个接口；CLI 无需取消，继续使用
/// [`clean_detailed_with_progress`]（内部以永不取消的令牌调用本函数）。
pub fn clean_detailed_cancellable(
    project_path: &Path,
    level: CleanLevel,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> Result<CleanResult> {
    // target 与 target-shim 等目录都要清理；all() 只把带 Cargo 产物标记的
    // target-* 目录算进来，普通的同名前缀目录不会误删。
    let targets: Vec<PathBuf> = targetdir::all(project_path)
        .into_iter()
        .filter(|dir| dir.is_dir())
        .collect();
    if targets.is_empty() {
        return Ok(CleanResult::default());
    }
    let mut result = CleanResult::default();
    match level {
        CleanLevel::Incremental => {
            for target in &targets {
                if cancel.is_cancelled() {
                    result.cancelled = true;
                    break;
                }
                merge_result(&mut result, remove_incremental(target, on_freed, cancel));
            }
        }
        CleanLevel::Debug => {
            for target in &targets {
                if cancel.is_cancelled() {
                    result.cancelled = true;
                    break;
                }
                merge_result(
                    &mut result,
                    remove_named_profiles(target, "debug", on_freed, cancel),
                );
            }
        }
        CleanLevel::Release => {
            for target in &targets {
                if cancel.is_cancelled() {
                    result.cancelled = true;
                    break;
                }
                merge_result(
                    &mut result,
                    remove_named_profiles(target, "release", on_freed, cancel),
                );
            }
        }
        CleanLevel::All => {
            // 整棵删除每个 target 目录，达到与 cargo clean 相同的结果；
            // 逐文件累加字节，便于界面显示「已释放 / 总量」的实时进度。
            for target in &targets {
                if cancel.is_cancelled() {
                    result.cancelled = true;
                    break;
                }
                merge_result(
                    &mut result,
                    remove_if_dir_progress(target, on_freed, cancel),
                );
            }
        }
        CleanLevel::CargoAll => {
            merge_result(
                &mut result,
                clean_with_cargo_all(project_path, on_freed, cancel)?,
            );
        }
    }
    if cancel.is_cancelled() {
        result.cancelled = true;
    }
    Ok(result)
}

/// 合并多个 target 目录的清理结果
fn merge_result(total: &mut CleanResult, part: CleanResult) {
    total.freed += part.freed;
    total.files += part.files;
    total.failures.extend(part.failures);
    total.cancelled |= part.cancelled;
}

/// 显式调用官方 `cargo clean`，清理每个 target 目录。
///
/// 这是给用户主动选择的“语义最权威但可能等待锁”的路径。cargo clean 没有
/// 细粒度进度回调，因此这里在前后各统计一次体积，把释放量作为一次进度上报。
fn clean_with_cargo_all(
    project_path: &Path,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> Result<CleanResult> {
    use std::process::Stdio;
    use std::time::Duration;

    let manifest = project_path.join("Cargo.toml");
    if !manifest.is_file() {
        return Err(rutarget_core::Error::Message(format!(
            "找不到 Cargo.toml：{}",
            manifest.display()
        )));
    }
    let targets: Vec<PathBuf> = targetdir::all(project_path)
        .into_iter()
        .filter(|dir| dir.is_dir())
        .collect();
    if targets.is_empty() {
        return Ok(CleanResult::default());
    }

    // 统计体积时带上令牌，取消后不再为了算分母多遍历磁盘；
    // 收尾的「清理后体积」必须不传令牌，否则取消态下会读到 0、把释放量算小。
    let stats = |dir: &Path, token: &CancelToken| {
        let mut latest = None;
        rutarget_core::fsutil::directory_stats_cancellable_with_progress(
            dir,
            &mut latest,
            token,
            None,
            None,
        )
    };
    let (mut before_bytes, mut before_files) = (0u64, 0u64);
    for target in &targets {
        if cancel.is_cancelled() {
            return Ok(CleanResult {
                cancelled: true,
                ..Default::default()
            });
        }
        let (bytes, files) = stats(target, cancel);
        before_bytes += bytes;
        before_files += files;
    }

    // GUI 从资源管理器启动时 PATH 里未必有 cargo；优先使用进程自带的 CARGO 变量。
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut failures = Vec::new();
    let mut cancelled = false;
    for target in &targets {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let mut cmd = std::process::Command::new(&cargo);
        cmd.arg("clean")
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--target-dir")
            .arg(target)
            .arg("--quiet")
            // stdout 没有用途：不接管道，避免子进程输出填满管道缓冲后假死
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // Windows GUI 程序没有控制台，启动 cargo 这类控制台子进程时系统会临时弹出
        // 一个黑框；CREATE_NO_WINDOW 抑制它，避免清理时窗口闪烁。仅 Windows 生效。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        // 不用 output()：它在 cargo 等 target 锁时会一直阻塞，无法响应取消。
        // 改为 spawn + 轮询，取消时 kill 子进程（cargo clean 可在任意时刻安全中断）。
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let message = format!("启动 cargo clean 失败: {err}");
                failures.push(CleanFailure {
                    path: target.clone(),
                    kind: diagnose::classify_failure(&message),
                    message,
                });
                continue;
            }
        };
        let mut outcome = None;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    outcome = Some(child.wait_with_output());
                    break;
                }
                Ok(None) => {
                    if cancel.is_cancelled() {
                        let _ = child.kill();
                        let _ = child.wait_with_output();
                        cancelled = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(err) => {
                    let message = format!("等待 cargo clean 失败: {err}");
                    failures.push(CleanFailure {
                        path: target.clone(),
                        kind: diagnose::classify_failure(&message),
                        message,
                    });
                    let _ = child.kill();
                    let _ = child.wait_with_output();
                    break;
                }
            }
        }
        if cancelled {
            break;
        }
        match outcome {
            Some(Ok(out)) if out.status.success() => {}
            Some(Ok(out)) => {
                let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let message = if detail.is_empty() {
                    format!("cargo clean 退出码 {:?}", out.status.code())
                } else {
                    detail
                };
                failures.push(CleanFailure {
                    path: target.clone(),
                    kind: diagnose::classify_failure(&message),
                    message,
                });
            }
            Some(Err(err)) => {
                let message = format!("读取 cargo clean 输出失败: {err}");
                failures.push(CleanFailure {
                    path: target.clone(),
                    kind: diagnose::classify_failure(&message),
                    message,
                });
            }
            None => {}
        }
    }

    let (mut after_bytes, mut after_files) = (0u64, 0u64);
    for target in &targets {
        let (bytes, files) = stats(target, &CancelToken::default());
        after_bytes += bytes;
        after_files += files;
    }
    let freed = before_bytes.saturating_sub(after_bytes);
    let files = before_files.saturating_sub(after_files);
    if freed > 0 || files > 0 {
        on_freed(freed, files);
    }
    Ok(CleanResult {
        freed,
        files,
        failures,
        cancelled,
    })
}

/// 删除 target 下的 incremental 缓存目录。
///
/// 只认构建产物目录（父目录含 deps/build/.fingerprint 或就是 target 根）下的
/// incremental，避免误删 package 源码解包目录里的同名文件夹。
fn remove_incremental(
    target: &Path,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> CleanResult {
    let mut result = CleanResult::default();
    // target 根（旧布局）
    merge_result(
        &mut result,
        remove_if_dir_progress(&target.join("incremental"), on_freed, cancel),
    );
    // 一级目录（profile 或 <triple>）
    for path in read_dirs(target) {
        if cancel.is_cancelled() {
            result.cancelled = true;
            break;
        }
        if is_profile_parent(&path) {
            merge_result(
                &mut result,
                remove_if_dir_progress(&path.join("incremental"), on_freed, cancel),
            );
        } else if is_triple_dir(&path) {
            // <triple> 再下一级（package 等杂项目录不深入，避免误删源码）
            for sub in read_dirs(&path) {
                if cancel.is_cancelled() {
                    result.cancelled = true;
                    break;
                }
                if is_profile_parent(&sub) {
                    merge_result(
                        &mut result,
                        remove_if_dir_progress(&sub.join("incremental"), on_freed, cancel),
                    );
                }
            }
        }
    }
    result
}

/// 删除 target 下所有名为 `name` 的构建产物目录（含 `<triple>/name`）
fn remove_named_profiles(
    target: &Path,
    name: &str,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> CleanResult {
    let mut result = CleanResult::default();
    merge_result(
        &mut result,
        remove_if_dir_progress(&target.join(name), on_freed, cancel),
    );
    for path in read_dirs(target) {
        if cancel.is_cancelled() {
            result.cancelled = true;
            break;
        }
        if is_triple_dir(&path) {
            merge_result(
                &mut result,
                remove_if_dir_progress(&path.join(name), on_freed, cancel),
            );
        }
    }
    result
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

/// 单个删除块的目标体积：块越小进度越细，但拆块本身就是一次遍历，取 512 MB 折中
const CLEAN_CHUNK_BYTES: u64 = 512 * 1024 * 1024;
/// 并行删除线程数：按 CPU 可用并行度自动取值，但不直接使用系统最大线程数。
///
/// 删除主要受磁盘与杀软逐文件扫描限制，不是 CPU 密集；太多线程只会增加随机
/// I/O 争抢和 Defender 排队，因此限制在 2~8 之间。4 核取 4（此前的实测值），
/// 8 核及以上取 8，低核机器至少保留 2 路以掩盖单文件等待。
const CLEAN_WORKERS_MIN: usize = 2;
const CLEAN_WORKERS_MAX: usize = 8;

fn clean_worker_count(chunks: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    cpus.clamp(CLEAN_WORKERS_MIN, CLEAN_WORKERS_MAX)
        .min(chunks.max(1))
}

/// 一个待删块：目录及其已知体积/文件数（体积由拆块时的一次遍历得到）
struct CleanChunk {
    path: PathBuf,
    bytes: u64,
    files: u64,
}

/// 删除目录并上报进度（`on_freed` 参数为本次新增的 (字节数, 文件数)）。
///
/// 做法：先把目录拆成 ~512 MB 的块（顺带得到每块的字节数与文件数），再用多个线程
/// 整块 `remove_dir_all` 并行删除，每删完一块回报一次进度。
///
/// 为什么不再逐文件删：实测这台机器上逐文件删除受杀软拦截影响只有 20~90 文件/秒，
/// 1.1 GB 的 target 要 88 秒；整块删除配合多线程能把它压到几秒到十几秒。
/// 整块删除失败（文件被占用/只读）时，退回逐条尽力删除并记录失败原因。
fn remove_if_dir_progress(
    path: &Path,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> CleanResult {
    if !path.is_dir() || cancel.is_cancelled() {
        return CleanResult {
            cancelled: cancel.is_cancelled(),
            ..Default::default()
        };
    }
    let mut result = CleanResult::default();
    let mut chunks = Vec::new();
    build_chunks(path, &mut chunks, 0, cancel);
    // 拆块途中收到取消：一块都别删，直接退出
    if cancel.is_cancelled() {
        result.cancelled = true;
        return result;
    }
    // 目录本身（空目录/只含少量文件）没有拆出块时直接整块删
    if chunks.is_empty() {
        let (freed, files, failures) = remove_tree_best_effort_progress(path, on_freed, cancel);
        result.freed += freed;
        result.files += files;
        result.failures.extend(failures);
        return result;
    }
    let (chunk_bytes, chunk_files, chunk_failures) = run_chunks_parallel(chunks, on_freed, cancel);
    result.freed += chunk_bytes;
    result.files += chunk_files;
    result.failures.extend(chunk_failures);
    // 子块清掉后，残余空目录与根下的零散文件再收一遍尾（目录已被整块删掉或已取消就跳过）
    if !cancel.is_cancelled() && path.is_dir() {
        let (rest_bytes, rest_files, failures) =
            remove_tree_best_effort_progress(path, on_freed, cancel);
        result.freed += rest_bytes;
        result.files += rest_files;
        result.failures.extend(failures);
    }
    if cancel.is_cancelled() {
        result.cancelled = true;
    }
    result
}

/// 把目录拆成若干块：超过阈值且还有子目录就继续往下拆，否则整块作为一个待删项。
fn build_chunks(dir: &Path, chunks: &mut Vec<CleanChunk>, depth: usize, cancel: &CancelToken) {
    if cancel.is_cancelled() {
        return;
    }
    let children = read_dirs(dir);
    let mut latest = None;
    let (bytes, files) = rutarget_core::fsutil::directory_stats_cancellable_with_progress(
        dir,
        &mut latest,
        cancel,
        None,
        None,
    );
    if cancel.is_cancelled() {
        return;
    }
    // 够小、没有子目录、或已经拆到 4 层：就此成块
    if bytes <= CLEAN_CHUNK_BYTES || children.is_empty() || depth >= 4 {
        chunks.push(CleanChunk {
            path: dir.to_path_buf(),
            bytes,
            files,
        });
        return;
    }
    for child in children {
        if cancel.is_cancelled() {
            break;
        }
        build_chunks(&child, chunks, depth + 1, cancel);
    }
}

/// 多线程整块删除；进度在主线程回调（每完成一块回报一次），返回累计 (字节, 文件, 失败)。
fn run_chunks_parallel(
    chunks: Vec<CleanChunk>,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> (u64, u64, Vec<CleanFailure>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, mpsc};

    let workers = clean_worker_count(chunks.len());
    let (tx, rx) = mpsc::channel::<(u64, u64)>();
    let queue = std::sync::Arc::new(chunks);
    let next = AtomicUsize::new(0);
    let failures: Mutex<Vec<CleanFailure>> = Mutex::new(Vec::new());
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = std::sync::Arc::clone(&queue);
            let next = &next;
            let tx = tx.clone();
            let failures = &failures;
            let cancel = cancel.clone();
            scope.spawn(move || {
                loop {
                    // 取消后不再领取新块；已在 remove_dir_all 中的块会等它删完，
                    // 这是单块（≤512MB）粒度上能做到的最快停止。
                    if cancel.is_cancelled() {
                        break;
                    }
                    let ix = next.fetch_add(1, Ordering::Relaxed);
                    let Some(chunk) = queue.get(ix) else {
                        break;
                    };
                    match std::fs::remove_dir_all(&chunk.path) {
                        Ok(()) => {
                            let _ = tx.send((chunk.bytes, chunk.files));
                        }
                        Err(_) => {
                            // 整块删失败：退回逐条删除，保住能删的部分并记录失败
                            let mut sink = |_: u64, _: u64| {};
                            let (freed, files, fails) =
                                remove_tree_best_effort_progress(&chunk.path, &mut sink, &cancel);
                            if freed > 0 || files > 0 {
                                let _ = tx.send((freed, files));
                            }
                            if let Ok(mut g) = failures.lock() {
                                g.extend(fails);
                            }
                        }
                    }
                }
            });
        }
        drop(tx);
        // 收进度：主线程读取，保证回调不被多线程同时调用
        while let Ok((bytes, files)) = rx.recv() {
            total_bytes += bytes;
            total_files += files;
            on_freed(bytes, files);
        }
    });

    (
        total_bytes,
        total_files,
        failures.into_inner().unwrap_or_default(),
    )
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

/// 逐条删除目录树，每删掉一个文件就通过 `on_freed` 上报新增字节数。
///
/// 不用 `remove_dir_all` 的快速路径，是因为那条路一次删完、拿不到中间进度；
/// 这里多花一点 metadata 开销，换来界面可以显示「已释放 / 总量」的实时进度。
fn remove_tree_best_effort_progress(
    path: &Path,
    on_freed: &mut dyn FnMut(u64, u64),
    cancel: &CancelToken,
) -> (u64, u64, Vec<CleanFailure>) {
    let mut freed = 0u64;
    let mut files = 0u64;
    let mut failures = Vec::new();

    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(err) => {
            failures.push(CleanFailure {
                path: path.to_path_buf(),
                kind: diagnose::classify_failure(&err.to_string()),
                message: err.to_string(),
            });
            return (0, 0, failures);
        }
    };

    for entry in entries.flatten() {
        if cancel.is_cancelled() {
            break;
        }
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
            let (child_freed, child_files, mut child_failures) =
                remove_tree_best_effort_progress(&child, on_freed, cancel);
            freed += child_freed;
            files += child_files;
            failures.append(&mut child_failures);
            if child.exists() {
                let _ = std::fs::remove_dir(&child);
            }
            continue;
        }

        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        match remove_file_best_effort(&child) {
            Ok(()) => {
                freed += size;
                files += 1;
                on_freed(size, 1);
            }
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

    (freed, files, failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn clean_worker_count_is_bounded() {
        let workers = clean_worker_count(64);
        assert!(workers >= CLEAN_WORKERS_MIN);
        assert!(workers <= CLEAN_WORKERS_MAX);
        // 没有块时至少保留 1，避免 0 线程
        assert_eq!(clean_worker_count(0), 1);
        assert_eq!(CleanLevel::CargoAll.label(), "官方 cargo clean（等待锁）");
    }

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

    /// 进度回调必须被调用，且累加值等于最终 freed（进度条靠这个值填百分比）
    #[test]
    fn clean_all_reports_progress_equal_to_freed() {
        let root = std::env::temp_dir().join(format!("rutarget-clean-prog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_target(&root);

        let mut ticks = 0usize;
        let mut reported = 0u64;
        let mut files = 0u64;
        let outcome = clean_detailed_with_progress(&root, CleanLevel::All, &mut |delta, n| {
            ticks += 1;
            reported += delta;
            files += n;
        })
        .unwrap();

        assert!(ticks > 0, "清理过程应上报进度");
        assert_eq!(reported, outcome.freed, "累计进度应与释放量一致");
        assert_eq!(files, outcome.files, "累计文件数应与统计结果一致");
        assert!(outcome.files > 0, "全部产物级别应统计删除的文件数");
        assert!(!root.join("target/debug").exists());
        assert!(!root.join("target/release").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// 删除前就已取消：不碰任何文件，结果标记 cancelled，进度回调也不触发
    #[test]
    fn clean_cancellable_stops_before_deleting() {
        let root =
            std::env::temp_dir().join(format!("rutarget-clean-cancel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_target(&root);

        let cancel = CancelToken::new();
        cancel.cancel();
        let mut ticks = 0;
        let result =
            clean_detailed_cancellable(&root, CleanLevel::All, &mut |_, _| ticks += 1, &cancel)
                .unwrap();

        assert!(result.was_cancelled());
        assert_eq!(result.freed, 0);
        assert_eq!(ticks, 0);
        assert!(root.join("target/debug/incremental").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// cargo clean 路径在启动子进程前就取消：不能去抢 target 锁
    #[test]
    fn clean_cancellable_cargo_all_stops_before_spawning() {
        let root = std::env::temp_dir().join(format!(
            "rutarget-clean-cancel-cargo-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.1.0\"\n",
        )
        .unwrap();
        let locked = root.join("target/debug/f.bin");
        fs::write(&locked, vec![0u8; 100]).unwrap();

        let cancel = CancelToken::new();
        cancel.cancel();
        let result =
            clean_detailed_cancellable(&root, CleanLevel::CargoAll, &mut |_, _| {}, &cancel)
                .unwrap();

        assert!(result.was_cancelled());
        assert_eq!(result.freed, 0);
        assert!(locked.exists());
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
