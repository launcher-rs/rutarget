//! 数据模型：项目信息与 target 空间分解。

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// target 目录里一个构建产物目录（如 `debug`、`release`、`<triple>/release`）的空间分解
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileBreakdown {
    /// 相对 target 的目录名，如 "debug" 或 "x86_64-pc-windows-msvc/release"
    pub name: String,
    /// 该目录总大小（字节）
    pub total: u64,
    /// incremental 增量编译缓存
    pub incremental: u64,
    /// deps 依赖编译产物
    pub deps: u64,
    /// build 构建脚本产物
    pub build: u64,
    /// 其余部分（.fingerprint、examples 等）
    pub other: u64,
}

/// target 目录整体空间分解
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetBreakdown {
    /// target 总大小（字节）
    pub total: u64,
    /// 各构建产物目录的分解
    pub profiles: Vec<ProfileBreakdown>,
    /// 不属于任何构建产物目录的部分（package、tmp、根目录杂项等）
    pub other: u64,
}

impl TargetBreakdown {
    /// debug 系产物大小合计（含 `<triple>/debug`）
    pub fn debug_size(&self) -> u64 {
        self.profiles
            .iter()
            .filter(|p| p.name.rsplit('/').next() == Some("debug"))
            .map(|p| p.total)
            .sum()
    }

    /// release 系产物大小合计（含 `<triple>/release`）
    pub fn release_size(&self) -> u64 {
        self.profiles
            .iter()
            .filter(|p| p.name.rsplit('/').next() == Some("release"))
            .map(|p| p.total)
            .sum()
    }

    /// incremental 缓存大小合计（全部构建产物目录）
    pub fn incremental_size(&self) -> u64 {
        self.profiles.iter().map(|p| p.incremental).sum()
    }
}

/// Rust 项目扫描结果
/// Single target directory breakdown (for projects with multiple target dirs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetDirBreakdown {
    pub path: PathBuf,
    pub breakdown: TargetBreakdown,
}

#[derive(Debug, Clone)]
pub struct ProjectInfo {
    /// 项目名（取项目目录名）
    pub name: String,
    /// 项目根目录（含 Cargo.toml）
    pub path: PathBuf,
    /// 主 target 目录（未构建时为 None）
    pub target_dir: Option<PathBuf>,
    /// 项目下发现的全部 target 目录（含 `target-shim` 等环境变量指定的目录）
    pub target_dirs: Vec<PathBuf>,
    /// 所有 target 目录的大小合计（字节），未构建为 0
    /// 所有 target 目录大小合计（字节）
    pub target_size: u64,
    /// 所有 target 目录里的文件数量（统计大小时顺带累计，未构建为 0）
    pub file_count: u64,
    /// 总空间分解（合并所有 target 目录）
    pub breakdown: Option<TargetBreakdown>,
    /// 各 target 目录的分解（多个 target 时用于分开展示）
    pub target_breakdowns: Vec<TargetDirBreakdown>,
    /// 最近构建时间（target 内最新修改时间）
    pub last_build: Option<SystemTime>,
}

/// 一条历史快照记录
#[derive(Debug, Clone, Copy)]
pub struct HistoryEntry {
    /// 记录时间
    pub time: SystemTime,
    /// target 总大小（字节）
    pub size: u64,
    /// debug 系产物大小合计
    pub debug_size: u64,
    /// release 系产物大小合计
    pub release_size: u64,
    /// incremental 缓存合计
    pub incremental_size: u64,
}
