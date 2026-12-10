//! rutarget-core：数据模型、Analyzer trait 与历史存储。
//!
//! 该 crate 不依赖 UI 框架，CLI 与 GUI 共用同一套扫描/存储能力。

pub mod analyze;
pub mod cancel;
pub mod format;
pub mod fsutil;
pub mod model;
pub mod parallel;
pub mod scan_state;
pub mod store;
pub mod targetdir;

pub use analyze::Analyzer;
pub use cancel::CancelToken;
pub use model::{HistoryEntry, ProfileBreakdown, ProjectInfo, TargetBreakdown, TargetDirBreakdown};
pub use scan_state::{
    ProgressHandle, ScanPhase, ScanProgress, TargetCache, TargetCacheEntry, new_progress,
};
pub use store::{ProjectSnapshot, Store};

/// 统一结果类型
pub type Result<T> = std::result::Result<T, Error>;

/// 统一错误类型
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 文件系统读写失败
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    /// 数据库访问失败（toasty / turso）
    #[error("数据库错误: {0}")]
    Db(#[from] toasty::Error),
    /// 其他错误（如平台目录缺失）
    #[error("{0}")]
    Message(String),
}
