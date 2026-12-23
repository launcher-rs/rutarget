//! 解析项目实际使用的 target 目录。
//!
//! Cargo 允许通过 `[build] target-dir`（项目内 `.cargo/config.toml`/`.cargo/config`）
//! 改写 target 位置与名称；分析、清理都必须跟随该配置，否则会漏掉或清错目录。
//! 注意：环境变量 `CARGO_TARGET_DIR` 无法从磁盘静态发现，不在此处理。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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

/// 计算 target 目录树的"浅层构建指纹"：只读取少量关键条目的修改时间，
/// 不递归整个目录（那正是我们要避免的耗时操作）。
///
/// Cargo 每次构建几乎必然更新 `target/.rustc_info.json` 或 profile 目录里的
/// deps/incremental 等；把这些位置的 mtime 与目录项数量摘要成一个整数。
/// 若指纹与上次扫描一致，即可安全复用上次的体积统计结果。
///
/// 返回 `None` 表示没有可统计的 target 目录。
pub fn shallow_fingerprint(target_dirs: &[PathBuf]) -> Option<i64> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for dir in target_dirs {
        if !dir.is_dir() {
            continue;
        }
        any = true;
        // 目录清单本身纳入指纹：新增/删除 target-* 目录会改变它
        project_key(dir).hash(&mut hasher);
        // 只取层数很浅的若干条目，避免遍历 deps 里的海量文件
        let mut probe: Vec<PathBuf> = vec![dir.clone()];
        for name in [
            ".rustc_info.json",
            "CACHEDIR.TAG",
            ".cargo-lock",
            "debug",
            "release",
        ] {
            probe.push(dir.join(name));
        }
        // profile 目录的 mtime：构建会更新它们（含自定义 profile / 交叉编译目录）。
        // 再下探一层到 deps/incremental/.fingerprint —— Cargo 多数构建只改动这些
        // 子目录里的文件，父目录 mtime 未必变化，必须纳入才能发现"构建过"。
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let profile = entry.path();
                probe.push(profile.clone());
                for sub in ["deps", "incremental", "build", ".fingerprint"] {
                    probe.push(profile.join(sub));
                }
                // 交叉编译目录（如 x86_64-pc-windows-msvc）下还有一层 profile
                if let Ok(sub_entries) = std::fs::read_dir(&profile) {
                    for sub_entry in sub_entries.flatten() {
                        if sub_entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            let nested = sub_entry.path();
                            probe.push(nested.clone());
                            for inner in ["deps", "incremental", ".fingerprint"] {
                                probe.push(nested.join(inner));
                            }
                        }
                    }
                }
            }
        }
        // 先按路径排序再摘要：`read_dir` 的返回顺序不保证稳定，
        // 顺序一变就会被误判成「target 变化了」，缓存于是永远不命中。
        let mut stamps: Vec<(String, u128)> = probe
            .into_iter()
            .filter_map(|path| {
                let meta = std::fs::metadata(&path).ok()?;
                let mtime = meta.modified().ok()?;
                // 用纳秒级时间戳参与摘要，能捕捉到秒内的连续构建
                let nanos = mtime.duration_since(UNIX_EPOCH).ok()?.as_nanos();
                Some((project_key(&path), nanos))
            })
            .collect();
        stamps.sort();
        stamps.dedup();
        for (key, nanos) in stamps {
            key.hash(&mut hasher);
            nanos.hash(&mut hasher);
        }
    }
    any.then(|| hasher.finish() as i64)
}

/// 目录是否像 Cargo target 目录。
///
/// 不能只凭 `CACHEDIR.TAG` 或一个 `debug`/`release` 子目录名认定：很多非 Cargo
/// 的构建缓存也这样命名，而清理会把识别出的目录当 target 删除。这里要求
/// Cargo 专属证据：标记文件，或 profile 目录里真实存在的 Cargo 产物子目录。
fn looks_like_target_dir(path: &Path) -> bool {
    if path.join(".rustc_info.json").is_file() || path.join(".cargo-lock").is_file() {
        return true;
    }
    // 旧布局：产物目录直接挂在 target 根下
    if path.join("deps").is_dir()
        || path.join("build").is_dir()
        || path.join("incremental").is_dir()
    {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let child = entry.path();
        if is_cargo_profile_dir(&child) {
            return true;
        }
        // 交叉编译目录：<triple>/<profile>/...
        if let Ok(sub_entries) = std::fs::read_dir(&child) {
            for sub in sub_entries.flatten() {
                if sub.file_type().map(|t| t.is_dir()).unwrap_or(false)
                    && is_cargo_profile_dir(&sub.path())
                {
                    return true;
                }
            }
        }
    }
    false
}

/// profile 目录里是否有 Cargo 的产物标记。
fn is_cargo_profile_dir(path: &Path) -> bool {
    path.join("deps").is_dir()
        || path.join("build").is_dir()
        || path.join("incremental").is_dir()
        || path.join(".fingerprint").is_dir()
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

        // 绝对路径样例必须平台无关：Windows 盘符（D:/...）在 Linux 上会被
        // Path::is_absolute() 判为相对路径，导致同一测试在 CI(Linux) 失败。
        // 用 temp_dir() 拼一个本机绝对路径（单引号内原样写，无需转义反斜杠）。
        let abs_target = std::env::temp_dir().join("rutarget-shared-cargo-target");
        let abs_literal = abs_target.to_string_lossy();
        fs::write(
            root.join(".cargo/config.toml"),
            format!("[build]\ntarget-dir = '{abs_literal}'\n"),
        )
        .unwrap();
        assert_eq!(resolve(&root), abs_target);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_sibling_target_dirs() {
        let root = std::env::temp_dir().join(format!("rutarget-td-all-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("target/debug")).unwrap();
        // target-shim 必须是真正的 Cargo 产物布局（profile 下有 deps）
        fs::create_dir_all(root.join("target-shim/debug/deps")).unwrap();
        fs::write(root.join("target-shim/CACHEDIR.TAG"), "tag").unwrap();
        // 普通目录即使名字以 target- 开头也不应误判
        fs::create_dir_all(root.join("target-notes")).unwrap();
        // 只有 CACHEDIR.TAG / debug 目录名、没有 Cargo 产物的缓存目录不能当作 target
        fs::create_dir_all(root.join("target-assets/debug")).unwrap();
        fs::write(root.join("target-assets/CACHEDIR.TAG"), "tag").unwrap();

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
