//! 协作式取消令牌：后台扫描的各热点循环定期检查，收到取消后尽快退出。
//!
//! 与直接丢弃任务不同，令牌能真正中止目录遍历，避免停止扫描后磁盘 I/O 仍在继续。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// 扫描取消令牌（可克隆，跨线程共享同一状态）
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// 新建未取消的令牌
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// 请求取消
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// 是否已请求取消
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// 重置为未取消（开始新一轮扫描前调用）
    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_and_reset_across_clones() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
        token.reset();
        assert!(!clone.is_cancelled());
    }
}
