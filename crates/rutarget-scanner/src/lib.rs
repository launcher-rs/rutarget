//! rutarget-scanner：在目录树中发现 Rust 项目并批量分析。
//!
//! 「项目」= 含 Cargo.toml 的目录。workspace 成员（自身无 target 目录、
//! 祖先已有项目目录）不单独列出，其磁盘占用归属 workspace 根的 target。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use rutarget_analyzer::{TargetAnalyzer, cache_entry_from, project_info_from_cache};
use rutarget_core::fsutil::project_key;
use rutarget_core::parallel;
use rutarget_core::scan_state::{ProgressHandle, TargetCache, TargetCacheEntry};
use rutarget_core::targetdir;
use rutarget_core::{CancelToken, ProjectInfo};

/// 扫描时跳过的目录名（不进入这些子树）
const SKIP_DIRS: &[&str] = &[
    "target",
    ".git",
    "node_modules",
    "venv",
    ".venv",
    "__pycache__",
    ".rgpui",
    ".idea",
    ".vscode",
    ".gradle",
    ".next",
    ".nuxt",
    ".cache",
    ".tox",
    ".mypy_cache",
    "DerivedData",
    "Pods",
    "dist",
];

/// 阶段 1 prepare 的结果：命中缓存则 `cached=Some`，否则阶段 2 需深度统计。
pub struct PreparedProject {
    pub dir: PathBuf,
    pub cached: Option<ProjectInfo>,
    /// 指纹不匹配但有旧缓存：旧值可作为占位显示（标记为"上次"），
    /// 避免阶段 2 重新统计期间把已有的大小/构建时间清空。
    pub stale: Option<ProjectInfo>,
    /// 根本没有 target 目录（未构建）：内容是空的，但不是"缓存复用"，
    /// UI 需区分展示，避免误导用户以为缓存给了空结果。
    pub no_target: bool,
}

/// 项目扫描器
pub struct Scanner {
    /// 目录递归深度上限（根目录为 0）
    pub max_depth: usize,
    /// 深度统计时累加已遍历字节数（UI 实时大小）
    live_bytes: Option<Arc<AtomicU64>>,
    analyzer: TargetAnalyzer,
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    /// 创建扫描器（默认深度 3 层：项目一般在扫描目录的前 1~3 层，
    /// 更深的遍历在冷缓存下会非常慢且几乎没有收益）
    pub fn new() -> Self {
        Self {
            max_depth: 3,
            live_bytes: None,
            analyzer: TargetAnalyzer,
        }
    }

    /// 深度统计时把已遍历字节数累加到 `live`，供 UI 实时显示当前项目大小。
    pub fn with_live(mut self, live: Arc<AtomicU64>) -> Self {
        self.live_bytes = Some(live);
        self
    }

    /// 扫描一个根目录下所有 Rust 项目（按 target 大小降序）
    ///
    /// 项目发现是顺序的，但各自 target 内递归统计体积耗时最长，按项目并行。
    pub fn scan_root(&self, root: &Path) -> Vec<ProjectInfo> {
        self.scan_roots(&[root.to_path_buf()])
    }

    /// 扫描多个根目录并去重（按 target 大小降序），支持中途取消
    pub fn scan_roots(&self, roots: &[PathBuf]) -> Vec<ProjectInfo> {
        self.scan_roots_with_cancel(roots, &CancelToken::default())
    }

    /// 可取消版本：发现与分析阶段都检查令牌，取消后返回已完成的部分结果
    pub fn scan_roots_with_cancel(
        &self,
        roots: &[PathBuf],
        cancel: &CancelToken,
    ) -> Vec<ProjectInfo> {
        let mut seen = HashSet::new();
        let mut dirs = Vec::new();
        for root in roots {
            if cancel.is_cancelled() {
                break;
            }
            for dir in self.find_projects_with_cancel(root, cancel) {
                // 规范化 key 去重：Windows 下 `/` 与 `\`、大小写差异都视为同一项目
                if seen.insert(project_key(&dir)) {
                    dirs.push(dir);
                }
            }
        }
        if cancel.is_cancelled() {
            return Vec::new();
        }
        self.scan_projects_with_cancel(&dirs, cancel)
    }

    /// 并行分析已发现的项目目录（供清理后定向重算，按 target 大小降序）
    pub fn scan_projects(&self, dirs: &[PathBuf]) -> Vec<ProjectInfo> {
        self.scan_projects_with_cancel(dirs, &CancelToken::default())
    }

    /// 阶段 1：只发现项目目录，不做任何 target 体积统计（快）。
    ///
    /// 发现结果按去重 key 排序稳定，供 UI 先填充列表。
    pub fn discover_roots(&self, roots: &[PathBuf], cancel: &CancelToken) -> Vec<PathBuf> {
        self.discover_impl(roots, cancel, None, None)
    }

    /// 带实时进度的发现：边遍历边把“已遍历目录 / 当前目录 / 已发现项目数”写入进度。
    pub fn discover_roots_with_progress(
        &self,
        roots: &[PathBuf],
        cancel: &CancelToken,
        progress: &ProgressHandle,
    ) -> Vec<PathBuf> {
        self.discover_impl(roots, cancel, Some(progress), None)
    }

    /// 带实时进度 + 实时回传发现结果的发现：每发现一个项目目录就写入 sink，供 UI 立即展示。
    pub fn discover_roots_streaming(
        &self,
        roots: &[PathBuf],
        cancel: &CancelToken,
        progress: &ProgressHandle,
        sink: &std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
    ) -> Vec<PathBuf> {
        self.discover_impl(roots, cancel, Some(progress), Some(sink))
    }

    fn discover_impl(
        &self,
        roots: &[PathBuf],
        cancel: &CancelToken,
        progress: Option<&ProgressHandle>,
        sink: Option<&std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>>,
    ) -> Vec<PathBuf> {
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let out = std::sync::Mutex::new(Vec::<PathBuf>::new());

        for root in roots {
            if cancel.is_cancelled() {
                break;
            }
            if let Some(p) = progress
                && let Ok(mut g) = p.lock()
            {
                g.current_dir = root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .or_else(|| Some(root.to_string_lossy().into_owned()));
            }
            self.find_projects_impl(root, cancel, progress, &seen, &out, sink);
        }

        if let Some(p) = progress
            && let Ok(mut g) = p.lock()
        {
            g.current_dir = None;
            g.discovered = out.lock().map(|o| o.len()).unwrap_or(g.discovered);
        }

        let dirs = out.into_inner().unwrap_or_else(|e| e.into_inner());
        filter_workspace_members(dirs)
    }

    pub fn prepare_project(&self, dir: &Path, cache: &TargetCache) -> PreparedProject {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.to_string_lossy().into_owned());
        let target_dirs: Vec<PathBuf> = targetdir::all(dir)
            .into_iter()
            .filter(|d| d.is_dir())
            .collect();

        // 无 target：直接产出空信息，不需要阶段 2
        if target_dirs.is_empty() {
            return PreparedProject {
                dir: dir.to_path_buf(),
                cached: Some(ProjectInfo {
                    name,
                    path: dir.to_path_buf(),
                    target_dirs: Vec::new(),
                    target_size: 0,
                    file_count: 0,
                    breakdown: None,
                    target_breakdowns: Vec::new(),
                    last_build: None,
                }),
                stale: None,
                no_target: true,
            };
        }

        let fingerprint = targetdir::shallow_fingerprint(&target_dirs).unwrap_or(0);
        let key = project_key(dir);
        let entry = cache.get(&key);
        // 指纹一致：直接复用；不一致但有旧条目：先用旧值占位（标记"上次"），阶段 2 再刷新。
        // 多 target 项目（如 target + target-shim）同样可以命中：缓存里保存了
        // 各目录的分项分解，不必为了拿明细而每次全量重扫。
        let cached = entry
            .filter(|e| e.fingerprint == fingerprint)
            .map(|e| project_info_from_cache(dir, name.clone(), target_dirs.clone(), e));
        let stale = entry
            .filter(|e| e.fingerprint != fingerprint)
            .map(|e| project_info_from_cache(dir, name, target_dirs, e));
        PreparedProject {
            dir: dir.to_path_buf(),
            cached,
            stale,
            no_target: false,
        }
    }

    /// 阶段 2：深度统计一个缓存未命中的项目，返回（结果, 需写入缓存的条目, key）。
    ///
    /// 统计失败或中途取消时返回 `None`：此时 analyzer 的结果并不完整，
    /// 若照常写缓存，下次浅层指纹一致就会一直复用偏小（甚至为 0）的体积。
    pub fn analyze_miss(
        &self,
        dir: &Path,
        cancel: &CancelToken,
    ) -> Option<(ProjectInfo, TargetCacheEntry, String)> {
        let target_dirs: Vec<PathBuf> = targetdir::all(dir)
            .into_iter()
            .filter(|d| d.is_dir())
            .collect();
        let fingerprint = targetdir::shallow_fingerprint(&target_dirs).unwrap_or(0);
        let key = project_key(dir);
        let info = self
            .analyzer
            .scan_with_cancel_and_progress(dir, cancel, self.live_bytes.as_deref())
            .ok()?;
        // 取消时 analyzer 只返回已遍历部分，不能当作完整结果写缓存
        if cancel.is_cancelled() {
            return None;
        }
        let entry = cache_entry_from(&info, fingerprint);
        Some((info, entry, key))
    }

    /// 为已统计的项目生成缓存条目（清理后的定向重算回写缓存用）。
    ///
    /// 没有 target 目录时返回 `None`：项目已被删空，不需要缓存。
    pub fn cache_entry(&self, info: &ProjectInfo) -> Option<TargetCacheEntry> {
        let fingerprint = targetdir::shallow_fingerprint(&info.target_dirs)?;
        Some(cache_entry_from(info, fingerprint))
    }

    /// 阶段 2：批量深度统计缓存未命中的项目（批次内并行，便于逐批上报进度）。
    ///
    /// 返回长度与 `dirs` 一致；取消时未完成的项为 `None`，统计失败的项目
    /// 同样为 `None`（不写缓存，界面保留旧值）。
    /// Stage 2: analyze projects that missed cache. Returns None for cancelled/skipped items.
    pub fn analyze_batch(
        &self,
        dirs: &[PathBuf],
        cancel: &CancelToken,
    ) -> Vec<Option<(ProjectInfo, TargetCacheEntry, String)>> {
        self.analyze_batch_with_skip(dirs, cancel, &|_| false)
    }

    /// Stage 2 with skip predicate (used to avoid contention with cleanup).
    pub fn analyze_batch_with_skip<F>(
        &self,
        dirs: &[PathBuf],
        cancel: &CancelToken,
        should_skip: &F,
    ) -> Vec<Option<(ProjectInfo, TargetCacheEntry, String)>>
    where
        F: Fn(&Path) -> bool + Sync,
    {
        let cancel_for = cancel.clone();
        let out = parallel::map_cancellable(
            dirs,
            move |dir| {
                if should_skip(dir) || cancel_for.is_cancelled() {
                    return None;
                }
                self.analyze_miss(dir, &cancel_for)
            },
            cancel,
        );
        out.into_iter().map(|x| x.flatten()).collect()
    }

    /// 可取消的项目分析
    pub fn scan_projects_with_cancel(
        &self,
        dirs: &[PathBuf],
        cancel: &CancelToken,
    ) -> Vec<ProjectInfo> {
        let analyzer = &self.analyzer;
        let cancel_for_projects = cancel.clone();
        let mut infos: Vec<ProjectInfo> = parallel::map_cancellable(
            dirs,
            |dir| analyzer.scan_with_cancel(dir, &cancel_for_projects).ok(),
            cancel,
        )
        .into_iter()
        // 外层 flatten 去掉 map_cancellable 的 None（未完成项），
        // 内层 flatten 去掉 scan().ok() 的 None（扫描失败项）
        .flatten()
        .flatten()
        .collect();
        infos.sort_by_key(|info| std::cmp::Reverse(info.target_size));
        infos
    }

    /// 发现含 Cargo.toml 的目录，过滤 workspace 成员
    pub fn find_projects(&self, root: &Path) -> Vec<PathBuf> {
        self.find_projects_with_cancel(root, &CancelToken::default())
    }

    /// 可取消的项目发现
    /// Find projects with cancellation support.
    pub fn find_projects_with_cancel(&self, root: &Path, cancel: &CancelToken) -> Vec<PathBuf> {
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let out = std::sync::Mutex::new(Vec::<PathBuf>::new());
        self.find_projects_impl(root, cancel, None, &seen, &out, None);
        let dirs = out.into_inner().unwrap_or_else(|e| e.into_inner());
        filter_workspace_members(dirs)
    }

    fn find_projects_impl(
        &self,
        root: &Path,
        cancel: &CancelToken,
        progress: Option<&ProgressHandle>,
        seen: &std::sync::Mutex<std::collections::HashSet<String>>,
        out: &std::sync::Mutex<Vec<PathBuf>>,
        sink: Option<&std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>>,
    ) {
        let visited = std::sync::atomic::AtomicUsize::new(0);
        let visited_ref = &visited;
        let progress_ref = progress;
        let cancel_ref = cancel;

        let walker = ignore::WalkBuilder::new(root)
            .max_depth(Some(self.max_depth))
            .hidden(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false)
            .follow_links(false)
            .filter_entry(|e| !is_skipped_path(e.depth(), e.file_name()))
            .build();

        for entry in walker.flatten() {
            if cancel_ref.is_cancelled() {
                break;
            }
            let n = visited_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n.is_multiple_of(1000)
                && let Some(p) = progress_ref
                && let Ok(mut g) = p.lock()
            {
                g.visited += 1000;
                g.current_dir = entry.file_name().to_str().map(|s| s.to_owned());
            }

            let Some(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let path = entry.path();
            if path.join("Cargo.toml").is_file() {
                let dir = path.to_path_buf();
                // 流式阶段即过滤 workspace 成员：让“已发现 N 个”显示真实项目数，
                // 而不是把 workspace 下的每个 crate 也算进去（那样会虚高到上百个）。
                if is_workspace_member_like(&dir) {
                    continue;
                }
                let key = project_key(&dir);
                let mut seen_g = seen.lock().unwrap_or_else(|e| e.into_inner());
                if !seen_g.insert(key) {
                    continue;
                }
                drop(seen_g);

                if let Some(sink) = sink
                    && let Ok(mut q) = sink.lock()
                {
                    q.push(dir.clone());
                }
                if let Ok(mut o) = out.lock() {
                    o.push(dir.clone());
                    if let Some(p) = progress_ref
                        && let Ok(mut g) = p.lock()
                    {
                        g.discovered = o.len();
                        g.current_dir = dir.file_name().map(|n| n.to_string_lossy().into_owned());
                    }
                } else if let Some(p) = progress_ref
                    && let Ok(mut g) = p.lock()
                {
                    g.current_dir = dir.file_name().map(|n| n.to_string_lossy().into_owned());
                }
            }
        }

        if let Some(p) = progress
            && let Ok(mut g) = p.lock()
        {
            let n = visited.load(std::sync::atomic::Ordering::Relaxed);
            g.visited += n % 1000;
        }
    }
}

/// 是否跳过该目录（根目录本身不跳）
fn is_skipped_path(depth: usize, name: &std::ffi::OsStr) -> bool {
    if depth == 0 {
        return false;
    }
    let name = name.to_string_lossy();
    SKIP_DIRS.contains(&name.as_ref())
}

/// 是否为疑似 workspace 成员（不单独列出）。
///
/// 判定与 UI 流式填充保持一致：自身无自有 target 产物目录，且某个祖先目录
/// 也是 Rust 项目（含 Cargo.toml）。这样在发现阶段就能过滤，使进度里的
/// “已发现 N 个”反映真实项目数，而不是 workspace 内每个 crate 都算一个。
///
/// 注意：这里用文件系统检查祖先（而非已发现集合），因此可流式判定、无需等
/// 所有根目录遍历完成；最终结果仍由 `filter_workspace_members` 再收敛一次。
pub fn is_workspace_member_like(dir: &Path) -> bool {
    if targetdir::resolve(dir).is_dir() {
        return false;
    }
    let mut ancestor = dir.parent();
    while let Some(parent) = ancestor {
        if parent.join("Cargo.toml").is_file() {
            return true;
        }
        ancestor = parent.parent();
    }
    false
}

/// 过滤 workspace 成员：无自有 target 目录且祖先也是项目目录的不单独列出
fn filter_workspace_members(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let set: HashSet<String> = dirs.iter().map(|d| project_key(d)).collect();
    dirs.into_iter()
        .filter(|d| {
            // 自定义 target-dir（.cargo 配置）也算自有产物目录
            if targetdir::resolve(d).is_dir() {
                return true;
            }
            let mut ancestor = d.parent();
            while let Some(dir) = ancestor {
                if set.contains(&project_key(dir)) {
                    return false;
                }
                ancestor = dir.parent();
            }
            true
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_projects_and_skips_workspace_members() {
        let root = std::env::temp_dir().join(format!("rutarget-scan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // 独立项目 a（有 target）
        fs::create_dir_all(root.join("a/target")).unwrap();
        fs::write(root.join("a/Cargo.toml"), "[package]").unwrap();
        // workspace 根 ws（有 target）与成员 m（无 target）
        fs::create_dir_all(root.join("ws/target")).unwrap();
        fs::write(root.join("ws/Cargo.toml"), "[workspace]").unwrap();
        fs::create_dir_all(root.join("ws/m")).unwrap();
        fs::write(root.join("ws/m/Cargo.toml"), "[package]").unwrap();
        // 独立未构建项目 b（无 target、无祖先项目）
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("b/Cargo.toml"), "[package]").unwrap();

        let projects = Scanner::new().find_projects(&root);
        let names: Vec<String> = projects
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(names.contains(&"a".to_string()));
        assert!(names.contains(&"ws".to_string()));
        assert!(names.contains(&"b".to_string()));
        assert!(!names.contains(&"m".to_string()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_member_like_detects_nested_projects() {
        let root =
            std::env::temp_dir().join(format!("rutarget-scan-member-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // workspace 根（自有 target）与无 target 的成员
        fs::create_dir_all(root.join("ws/target")).unwrap();
        fs::write(root.join("ws/Cargo.toml"), "[workspace]").unwrap();
        fs::create_dir_all(root.join("ws/member")).unwrap();
        fs::write(root.join("ws/member/Cargo.toml"), "[package]").unwrap();
        // 独立项目（无 target、无祖先项目）
        fs::create_dir_all(root.join("standalone")).unwrap();
        fs::write(root.join("standalone/Cargo.toml"), "[package]").unwrap();

        assert!(!is_workspace_member_like(&root.join("ws")));
        assert!(is_workspace_member_like(&root.join("ws/member")));
        assert!(!is_workspace_member_like(&root.join("standalone")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_root_returns_sorted_infos() {
        let root = std::env::temp_dir().join(format!("rutarget-scan-sort-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (name, size) in [("small", 10), ("big", 100)] {
            let dir = root.join(name).join("target").join("debug").join("deps");
            fs::create_dir_all(&dir).unwrap();
            fs::write(root.join(name).join("Cargo.toml"), "[package]").unwrap();
            fs::write(dir.join("f.bin"), vec![0u8; size]).unwrap();
        }
        let infos = Scanner::new().scan_root(&root);
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "big");
        assert_eq!(infos[0].target_size, 100);
        assert_eq!(infos[1].name, "small");

        let _ = fs::remove_dir_all(&root);
    }

    /// 两阶段扫描：缓存命中时阶段 2 无需重扫，指纹变化后重新统计
    #[test]
    fn staged_scan_reuses_cache_then_refreshes() {
        let root = std::env::temp_dir().join(format!("rutarget-staged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = root.join("demo");
        let deps = project.join("target/debug/deps");
        fs::create_dir_all(&deps).unwrap();
        fs::write(project.join("Cargo.toml"), "[package]").unwrap();
        fs::write(deps.join("f.bin"), vec![0u8; 100]).unwrap();

        let scanner = Scanner::new();
        let cancel = CancelToken::default();
        let dirs = scanner.discover_roots(std::slice::from_ref(&root), &cancel);
        assert_eq!(dirs.len(), 1);

        // 首次：无缓存，prepare 未命中；深度统计得到 100 字节
        let cache = TargetCache::new();
        let prepared = scanner.prepare_project(&dirs[0], &cache);
        assert!(prepared.cached.is_none());
        let (info, entry, key) = scanner
            .analyze_miss(&dirs[0], &cancel)
            .expect("首次统计应成功");
        assert_eq!(info.target_size, 100);
        let mut cache = cache;
        cache.insert(key, entry);

        // 指纹未变：prepare 命中，直接复用缓存结果
        let prepared = scanner.prepare_project(&dirs[0], &cache);
        let hit = prepared.cached.expect("指纹未变应命中缓存");
        assert_eq!(hit.target_size, 100);
        assert_eq!(hit.name, "demo");

        // 指纹变化（新增构建产物）：prepare 不再命中
        fs::write(deps.join("g.bin"), vec![0u8; 50]).unwrap();
        #[cfg(windows)]
        std::thread::sleep(std::time::Duration::from_millis(20));
        let prepared = scanner.prepare_project(&dirs[0], &cache);
        assert!(prepared.cached.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    /// 未构建的项目不应被算作"缓存复用"（否则会显示 0 B 却说复用了缓存）
    #[test]
    fn prepare_marks_projects_without_target() {
        let root = std::env::temp_dir().join(format!("rutarget-notarget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]").unwrap();

        let prepared = Scanner::new().prepare_project(&root, &TargetCache::new());
        assert!(prepared.no_target, "无 target 目录应标记 no_target");
        let info = prepared.cached.unwrap();
        assert_eq!(info.target_size, 0);
        assert!(
            Scanner::new().cache_entry(&info).is_none(),
            "无 target 目录时不应生成缓存条目"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// 取消中的深度统计不能产出缓存条目：部分体积一旦入库，会被长期复用
    #[test]
    fn cancelled_analyze_miss_is_not_cacheable() {
        let root =
            std::env::temp_dir().join(format!("rutarget-cancel-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = root.join("demo");
        let deps = project.join("target/debug/deps");
        fs::create_dir_all(&deps).unwrap();
        fs::write(project.join("Cargo.toml"), "[package]").unwrap();
        fs::write(deps.join("f.bin"), vec![0u8; 64]).unwrap();

        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(
            Scanner::new().analyze_miss(&project, &cancel).is_none(),
            "已取消时不应返回可写入缓存的结果"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// 多 target 项目（target + target-shim）也应命中缓存，并保留分目录明细
    #[test]
    fn multi_target_project_reuses_cached_breakdowns() {
        let root =
            std::env::temp_dir().join(format!("rutarget-multitarget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = root.join("demo");
        for (dir, size) in [
            ("target/debug/deps", 100usize),
            ("target-shim/debug/deps", 50),
        ] {
            let deps = project.join(dir);
            fs::create_dir_all(&deps).unwrap();
            fs::write(deps.join("f.bin"), vec![0u8; size]).unwrap();
        }
        fs::write(project.join("Cargo.toml"), "[package]").unwrap();

        let scanner = Scanner::new();
        let cancel = CancelToken::default();
        let prepared = scanner.prepare_project(&project, &TargetCache::new());
        assert!(prepared.cached.is_none());

        let (info, entry, key) = scanner
            .analyze_miss(&project, &cancel)
            .expect("多 target 项目应统计成功");
        assert_eq!(info.target_size, 150);
        assert_eq!(info.target_breakdowns.len(), 2);
        // 定向重算的缓存条目应与深度统计的一致（清理后回写缓存依赖它）
        assert_eq!(scanner.cache_entry(&info).map(|e| e.size), Some(150));

        let mut cache = TargetCache::new();
        cache.insert(key, entry);
        let prepared = scanner.prepare_project(&project, &cache);
        let hit = prepared.cached.expect("多 target 项目指纹未变时应命中缓存");
        assert_eq!(hit.target_size, 150);
        assert_eq!(hit.target_breakdowns.len(), 2);

        let _ = fs::remove_dir_all(&root);
    }

    /// 发现阶段应实时上报进度（遍历数、发现数），让用户看到阶段 1 在动
    #[test]
    fn discover_reports_live_progress() {
        let root = std::env::temp_dir().join(format!("rutarget-progress-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for name in ["a", "b"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("Cargo.toml"), "[package]").unwrap();
        }
        let progress = ProgressHandle::default();
        let dirs = Scanner::new().discover_roots_with_progress(
            std::slice::from_ref(&root),
            &CancelToken::default(),
            &progress,
        );
        let snap = progress.lock().unwrap();
        assert_eq!(dirs.len(), 2);
        assert_eq!(snap.discovered, 2);
        assert!(snap.visited >= 2);
        drop(snap);
        let _ = fs::remove_dir_all(&root);
    }

    /// 同一根目录以 `/` 与 `\` 两种写法传入时不应扫描出两份项目
    #[cfg(windows)]
    #[test]
    fn scan_roots_dedups_equivalent_paths() {
        let root = std::env::temp_dir().join(format!("rutarget-scan-dedup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = root.join("demo");
        fs::create_dir_all(project.join("target/debug/deps")).unwrap();
        fs::write(project.join("Cargo.toml"), "[package]").unwrap();
        fs::write(project.join("target/debug/deps/f.bin"), vec![0u8; 32]).unwrap();

        let slash = PathBuf::from(root.to_string_lossy().replace('\\', "/"));
        let infos = Scanner::new().scan_roots(&[root.clone(), slash]);
        assert_eq!(infos.len(), 1, "等价路径写法应只保留一个项目");
        assert_eq!(infos[0].name, "demo");

        let _ = fs::remove_dir_all(&root);
    }
}
