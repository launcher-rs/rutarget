//! 扫描进度与体积缓存模型（GUI 与后台线程共享）。
//!
//! 扫描分两阶段：阶段 1 发现项目并用浅层构建指纹命中缓存（快），
//! 阶段 2 只对指纹变化的项目做深度体积统计（慢，逐项上报进度）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::{TargetBreakdown, TargetDirBreakdown};

/// 扫描所处的阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanPhase {
    /// 空闲（未在扫描）
    #[default]
    Idle,
    /// 阶段 1：发现项目、查缓存
    Discovering,
    /// 阶段 2：深度统计体积
    Analyzing,
    /// 已取消
    Cancelled,
}

/// 单个项目的体积缓存条目（按项目路径 key 存入 settings 的 JSON map）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetCacheEntry {
    /// 浅层构建指纹（target 目录树的少量关键 mtime 摘要）
    pub fingerprint: i64,
    /// 上次统计的 target 总大小（字节）
    pub size: u64,
    /// 上次统计的 target 内文件数量。旧缓存没有该字段，视为未知（0）。
    #[serde(default)]
    pub files: u64,
    /// 上次统计的最后构建时间（Unix 秒）
    pub last_build: Option<i64>,
    /// 上次统计的空间分解（JSON 往返后保留完整明细）
    pub breakdown: Option<TargetBreakdown>,
    /// 各 target 目录的分项统计（多 target 项目用于分目录展示）。
    /// 旧版本缓存没有该字段，反序列化后为空，但总量/合并分解仍可复用。
    #[serde(default)]
    pub target_breakdowns: Vec<TargetDirBreakdown>,
}

/// 全部项目的体积缓存：`project_key -> 条目`
pub type TargetCache = HashMap<String, TargetCacheEntry>;

/// 实时扫描进度（后台线程写入，UI 定时读取快照）。
#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub phase: ScanPhase,
    /// 发现的项目总数
    pub discovered: usize,
    /// 需要深度统计的项目数（缓存未命中）
    pub pending: usize,
    /// 已完成深度统计的项目数
    pub done: usize,
    /// 缓存命中、直接复用上次体积的项目数（不含无 target 的空项目）
    pub cached: usize,
    /// 没有 target 目录（未构建）的项目数：0 B 属正常，不是缓存失败
    pub no_target: usize,
    /// 阶段 1 已遍历的目录条目数（让用户看到发现阶段在动）
    pub visited: usize,
    /// 阶段 1 当前正在遍历的目录名
    pub current_dir: Option<String>,
    /// 当前正在深度统计的项目名
    pub current: Option<String>,
    /// 当前正在深度统计的项目 key（用于把实时大小定位到列表行）
    pub current_key: Option<String>,
    /// 当前项目已遍历的字节数（后台遍历线程累加，UI 定时读取）。
    /// 用原子计数避免每个文件都去抢进度锁。
    pub live_bytes: std::sync::Arc<AtomicU64>,
    /// 扫描开始时刻（UI 计算已耗时）
    pub started: Option<Instant>,
}

impl Default for ScanProgress {
    fn default() -> Self {
        Self {
            phase: ScanPhase::Idle,
            discovered: 0,
            pending: 0,
            done: 0,
            cached: 0,
            no_target: 0,
            visited: 0,
            current_dir: None,
            current: None,
            current_key: None,
            live_bytes: std::sync::Arc::new(AtomicU64::new(0)),
            started: None,
        }
    }
}

/// 共享进度句柄：后台写、UI 读。
pub type ProgressHandle = std::sync::Arc<Mutex<ScanProgress>>;

/// 创建一个新的共享进度句柄，并标记为发现阶段。
pub fn new_progress() -> ProgressHandle {
    std::sync::Arc::new(Mutex::new(ScanProgress {
        phase: ScanPhase::Discovering,
        started: Some(Instant::now()),
        ..ScanProgress::default()
    }))
}
