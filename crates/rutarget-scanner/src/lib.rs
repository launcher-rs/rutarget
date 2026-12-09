//! rutarget-scanner：在目录树中发现 Rust 项目并批量分析。
//!
//! 「项目」= 含 Cargo.toml 的目录。workspace 成员（自身无 target 目录、
//! 祖先已有项目目录）不单独列出，其磁盘占用归属 workspace 根的 target。

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use walkdir::WalkDir;

use rutarget_analyzer::TargetAnalyzer;
use rutarget_core::fsutil::project_key;
use rutarget_core::parallel;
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

/// 项目扫描器
pub struct Scanner {
    /// 目录递归深度上限（根目录为 0）
    pub max_depth: usize,
    analyzer: TargetAnalyzer,
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    /// 创建扫描器（默认深度 6 层）
    pub fn new() -> Self {
        Self {
            max_depth: 6,
            analyzer: TargetAnalyzer,
        }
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
    pub fn find_projects_with_cancel(&self, root: &Path, cancel: &CancelToken) -> Vec<PathBuf> {
        let mut found = Vec::new();
        // 大目录树顺序遍历时周期性让出时间片，避免系统其他程序被拖慢
        let visited = Cell::new(0usize);
        for entry in WalkDir::new(root)
            .max_depth(self.max_depth)
            .into_iter()
            .filter_entry(|e| {
                let n = visited.get() + 1;
                visited.set(n);
                if n.is_multiple_of(200) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                !is_skipped(e)
            })
            .flatten()
        {
            if cancel.is_cancelled() {
                break;
            }
            if entry.file_type().is_dir() && entry.path().join("Cargo.toml").is_file() {
                found.push(entry.path().to_path_buf());
            }
        }
        filter_workspace_members(found)
    }
}

/// 是否跳过该目录（根目录本身不跳）
fn is_skipped(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    SKIP_DIRS.contains(&name.as_ref())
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

    /// 同一根目录以 `/` 与 `\` 两种写法传入时不应扫描出两份项目
    #[cfg(windows)]
    #[test]
    fn scan_roots_dedups_equivalent_paths() {
        let root =
            std::env::temp_dir().join(format!("rutarget-scan-dedup-{}", std::process::id()));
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
