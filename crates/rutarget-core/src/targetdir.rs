//! 解析项目实际使用的 target 目录。
//!
//! Cargo 允许通过 `[build] target-dir`（项目内 `.cargo/config.toml`/`.cargo/config`）
//! 改写 target 位置与名称；分析、清理都必须跟随该配置，否则会漏掉或清错目录。
//! 注意：环境变量 `CARGO_TARGET_DIR` 无法从磁盘静态发现，不在此处理。

use std::path::{Path, PathBuf};

/// 项目实际 target 目录（未配置时返回默认的 `<project>/target`，可能不存在）。
pub fn resolve(project: &Path) -> PathBuf {
    configured(project).unwrap_or_else(|| project.join("target"))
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
    fn ignores_target_dir_outside_build_section() {
        assert_eq!(parse_target_dir("[profile.dev]\ntarget-dir = \"x\""), None);
        assert_eq!(
            parse_target_dir("[build]\ntarget-dir = \"t1\"  # 行尾注释"),
            Some("t1".to_string())
        );
    }
}
