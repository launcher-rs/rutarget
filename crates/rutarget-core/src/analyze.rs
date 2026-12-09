//! Analyzer trait：项目目录分析的统一入口。

use std::path::Path;

use crate::Result;
use crate::model::ProjectInfo;

/// 分析器 trait：把一个 Rust 项目目录解析为 [`ProjectInfo`]。
///
/// 未来可扩展 `TargetAnalyzer` / `CargoRegistryAnalyzer` / `SccacheAnalyzer`
/// 等实现（如分析 cargo registry 缓存、sccache 缓存占用）。
pub trait Analyzer {
    /// 扫描单个项目目录，返回项目信息
    fn scan(&self, path: &Path) -> Result<ProjectInfo>;
}
