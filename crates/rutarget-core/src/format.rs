//! 展示格式化：大小与时间的可读文本。

use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};

/// 人类可读大小："12.3 GB"
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// 千分位数字："1,234,567"
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, ch) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 相对时间："刚刚" / "5 分钟前" / "3 小时前" / "昨天" / "3 天前" / 具体日期
pub fn format_relative_time(time: SystemTime) -> String {
    let Ok(elapsed) = SystemTime::now().duration_since(time) else {
        return "刚刚".to_string();
    };
    if elapsed < Duration::from_secs(60) {
        "刚刚".to_string()
    } else if elapsed < Duration::from_secs(3600) {
        format!("{} 分钟前", elapsed.as_secs() / 60)
    } else if elapsed < Duration::from_secs(86400) {
        format!("{} 小时前", elapsed.as_secs() / 3600)
    } else if elapsed < Duration::from_secs(2 * 86400) {
        "昨天".to_string()
    } else if elapsed < Duration::from_secs(30 * 86400) {
        format!("{} 天前", elapsed.as_secs() / 86400)
    } else {
        format_date(time)
    }
}

/// 绝对日期："2025-12-08"
pub fn format_date(time: SystemTime) -> String {
    DateTime::<Local>::from(time).format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_size_uses_binary_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_size(36 * 1024 * 1024 * 1024), "36.0 GB");
    }

    #[test]
    fn format_relative_time_buckets() {
        let now = SystemTime::now();
        assert_eq!(format_relative_time(now), "刚刚");
        assert_eq!(
            format_relative_time(now - Duration::from_secs(300)),
            "5 分钟前"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(3 * 3600)),
            "3 小时前"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(30 * 3600)),
            "昨天"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(5 * 86400)),
            "5 天前"
        );
    }
}
