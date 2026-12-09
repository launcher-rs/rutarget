//! 解析项目实际使用的 target 目录。
//!
//! Cargo 允许通过 `[build] target-dir`（项目内 `.cargo/config.toml`/`.cargo/config`）
//! 改写 target 位置与名称；分析、清理都必须跟随该配置，否则会漏掉或清错目录。
//! 注意：环境变量 `CARGO_TARGET_DIR` 无法从磁盘静态发现，不在此处理。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::fsutil::project_key;

/// 项目实际 target 目录（未配置时返回默认的 `<project>/target`，可能不存在）。
pub fn resolve(project: &Path) -> PathBuf {
    configured(project).unwrap_or_else(|| project.join("target"))
}

/// 项目下所有 target 目录：配置/默认 target 在前，同级 `target-*` 构建缓存目录在后。
///
/// 典型场景是 `target/` 与 `target-shim/` 并存：后者由 `CARGO_TARGET_DIR` 环境变量
/// 指定（例如热更新 shim 构建），`.cargo/config.toml` 里没有记录，静态扫描时
/// 只能通过目录内的 Cargo 产物标记识别。返回的目录都可能不存在，调用方自行过滤。
pub fn all(project: &Path) -> Vec<PathBuf> {
    let mut extras = Vec::new();
    if let Ok(entries) = std::fs::read_dir(project) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() || file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("target-") && looks_like_target_dir(&entry.path()) {
                extras.push(entry.path());
            }
        }
    }
    extras.sort();

    let mut dirs = vec![resolve(project)];
    dirs.extend(extras);
    let mut seen = HashSet::new();
    dirs.into_iter()
        .filter(|dir| seen.insert(project_key(dir)))
        .collect()
}

/// 目录是否像 Cargo target 目录（有 profile 子目录或 Cargo 的标记文件）
fn looks_like_target_dir(path: &Path) -> bool {
    path.join("debug").is_dir()
        || path.join("release").is_dir()
        || path.join("deps").is_dir()
        || path.join("build").is_dir()
        || path.join("incremental").is_dir()
        || path.join(".rustc_info.json").is_file()
        || path.join("CACHEDIR.TAG").is_file()
}

/// 从项目 `.cargo/config.toml`（优先）或 `.cargo/config` 读取 `build.target-dir`。
fn configured(project: &Path) -> Option<PathBuf> {
    let cargo_dir = project.join(".cargo");
    for file in ["config.toml", "config"] {
        let Ok(text) = std::fs::read_to_string(cargo_dir.join(file)) else {
            continue;
        };
        if let Some(raw) = parse_target_dir(&text) {
            let path = Path::new(raw.trim());
            // Cargo 语义：配置中的相对路径相对 `.cargo` 的父目录（即项目根）解析
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                project.join(path)
            });
        }
    }
    None
}

/// 从 TOML 文本中提取 `[build]` 段的 `target-dir` 值（简单行解析，支持常见引号写法）。
fn parse_target_dir(text: &str) -> Option<String> {
    let mut in_build = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_build = line == "[build]";
            continue;
        }
        if !in_build || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("target-dir") else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim();
        // 去注释（值内的 # 极少见，简单处理行尾注释）
        let value = match value.find(" #") {
            Some(pos) => value[..pos].trim(),
            None => value,
        };
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolves_default_target_without_config() {
        let root = std::env::temp_dir().join(format!("rutarget-td-def-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(resolve(&root), root.join("target"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_configured_relative_and_absolute() {
        let root = std::env::temp_dir().join(format!("rutarget-td-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "# 注释\n[build]\ntarget-dir = \".build-cache\"\n",
        )
        .unwrap();
        assert_eq!(resolve(&root), root.join(".build-cache"));

        fs::write(
            root.join(".cargo/config.toml"),
            "[build]\ntarget-dir = 'D:/shared-cargo-target'\n",
        )
        .unwrap();
        assert_eq!(resolve(&root), PathBuf::from("D:/shared-cargo-target"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_sibling_target_dirs() {
        let root = std::env::temp_dir().join(format!("rutarget-td-all-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("target-shim/debug")).unwrap();
        fs::write(root.join("target-shim/CACHEDIR.TAG"), "tag").unwrap();
        // 普通目录即使名字以 target- 开头也不应误判
        fs::create_dir_all(root.join("target-notes")).unwrap();

        let dirs = all(&root);
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0], root.join("target"));
        assert_eq!(dirs[1], root.join("target-shim"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ignores_target_dir_outside_build_section() {
        assert_eq!(parse_target_dir("[profile.dev]\ntarget-dir = \"x\""), None);
        assert_eq!(
            parse_target_dir("[build]\ntarget-dir = \"t1\"  # 行尾注释"),
            Some("t1".to_string())
        );
    }
}
