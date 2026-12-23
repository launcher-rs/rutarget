//! rutarget 命令行入口。
//!
//! 子命令：list（列出入库项目）、scan（扫描目录并入库）、
//! clean（清理指定项目 target）、history（查看大小历史）。

use std::path::{Path, PathBuf};

use clap::{ArgGroup, Parser, Subcommand};

use rutarget_cleaner::{CleanLevel, clean_detailed};
use rutarget_core::format::{format_date, format_relative_time, format_size};
use rutarget_core::{ProjectInfo, Store};
use rutarget_scanner::Scanner;

/// Rust target 目录管理器
#[derive(Parser)]
#[command(name = "rutarget", version, about = "Rust target 目录管理器")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 列出最近一次扫描入库的项目
    List,
    /// 扫描目录下的 Rust 项目并保存历史（默认当前目录）
    Scan {
        /// 要扫描的根目录（可多个）
        #[arg(default_value = ".")]
        dirs: Vec<PathBuf>,
    },
    /// 清理指定项目的 target（默认只清 incremental 缓存）
    #[command(group(ArgGroup::new("clean_level").args([
        "incremental",
        "debug",
        "release",
        "all",
        "cargo_clean",
    ])))]
    Clean {
        /// 项目名或项目路径
        project: String,
        /// 清理 incremental 增量缓存（默认级别）
        #[arg(long)]
        incremental: bool,
        /// 清理 debug 构建产物
        #[arg(long)]
        debug: bool,
        /// 清理 release 构建产物
        #[arg(long)]
        release: bool,
        /// 全部清理（内置算法，删除 target 构建产物）
        #[arg(long)]
        all: bool,
        /// 调用官方 cargo clean（可能等待 target 锁）
        #[arg(long)]
        cargo_clean: bool,
    },
    /// 查看项目 target 大小历史
    History {
        /// 项目名或项目路径
        project: String,
        /// 显示条数
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::List => cmd_list().await,
        Commands::Scan { dirs } => cmd_scan(&dirs).await,
        Commands::Clean {
            project,
            debug,
            release,
            all,
            cargo_clean,
            ..
        } => {
            // 五个级别参数由 clap 的 ArgGroup 保证互斥，这里只需按优先级取值。
            let level = if cargo_clean {
                CleanLevel::CargoAll
            } else if all {
                CleanLevel::All
            } else if release {
                CleanLevel::Release
            } else if debug {
                CleanLevel::Debug
            } else {
                CleanLevel::Incremental
            };
            cmd_clean(&project, level).await
        }
        Commands::History { project, limit } => cmd_history(&project, limit).await,
    };
    if let Err(err) = result {
        eprintln!("错误: {err}");
        std::process::exit(1);
    }
}

/// 列出入库项目
async fn cmd_list() -> rutarget_core::Result<()> {
    let store = Store::open_default().await?;
    let snaps = store.latest_snapshots().await?;
    if snaps.is_empty() {
        println!("尚无扫描记录，请先运行：rutarget scan <目录>");
        return Ok(());
    }
    println!(
        "{} {:>10}   {} 路径",
        pad("项目", 24),
        "Target",
        pad("最后构建", 12)
    );
    for snap in &snaps {
        let last_build = snap
            .last_build
            .map(format_relative_time)
            .unwrap_or_else(|| "从未构建".to_string());
        println!(
            "{} {:>10}   {} {}",
            pad(&snap.name, 24),
            format_size(snap.size),
            pad(&last_build, 12),
            snap.path.display()
        );
    }
    let total: u64 = snaps.iter().map(|s| s.size).sum();
    println!(
        "\n共 {} 个项目，target 合计 {}",
        snaps.len(),
        format_size(total)
    );
    Ok(())
}

/// 扫描目录并入库
async fn cmd_scan(dirs: &[PathBuf]) -> rutarget_core::Result<()> {
    let infos = Scanner::new().scan_roots(dirs);
    if infos.is_empty() {
        println!("未发现 Rust 项目（含 Cargo.toml 的目录）");
        return Ok(());
    }
    println!("{:<24} {:>10}   {:<12} 路径", "项目", "Target", "最后构建");
    for info in &infos {
        print_row(info);
    }
    let total: u64 = infos.iter().map(|i| i.target_size).sum();
    println!(
        "\n共 {} 个项目，target 合计 {}",
        infos.len(),
        format_size(total)
    );

    let store = Store::open_default().await?;
    store.record_scan(&infos).await?;
    if !dirs.is_empty() {
        let roots = dirs
            .iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(";");
        store.set_setting("scan_root", &roots).await?;
    }
    println!("已保存到历史记录");
    Ok(())
}

/// 清理项目，并把清理后的体积写回历史
async fn cmd_clean(project: &str, level: CleanLevel) -> rutarget_core::Result<()> {
    let store = Store::open_default().await?;
    let path = resolve_project(&store, project).await?;
    println!("清理 {} 的{} ...", path.display(), level.label());
    let result = clean_detailed(&path, level)?;
    println!("已释放 {}", format_size(result.freed));
    for failure in &result.failures {
        eprintln!(
            "  无法删除 {}：{}（{}）",
            failure.path.display(),
            failure.message,
            failure.advice()
        );
    }
    if result.was_cancelled() {
        println!("清理已取消（已删除的部分不会回滚）");
    }
    // 清理后重新统计并入库，保证 list / history 看到的是最新大小
    let infos = Scanner::new().scan_projects(std::slice::from_ref(&path));
    if !infos.is_empty() {
        store.record_scan(&infos).await?;
    }
    Ok(())
}

/// 查看历史
async fn cmd_history(project: &str, limit: usize) -> rutarget_core::Result<()> {
    let store = Store::open_default().await?;
    let path = resolve_project(&store, project).await?;
    let history = store.history(&path, limit).await?;
    if history.is_empty() {
        println!("{} 尚无历史记录（先运行 rutarget scan）", path.display());
        return Ok(());
    }
    println!(
        "{:<12} {:>10} {:>10} {:>10} {:>10}  变化",
        "时间", "合计", "debug", "release", "inc"
    );
    for (i, entry) in history.iter().enumerate() {
        // 变化 = 与上一次（更旧）记录相比
        let delta = match history.get(i + 1) {
            Some(older) if entry.size >= older.size => {
                format!("+{}", format_size(entry.size - older.size))
            }
            Some(older) => format!("-{}", format_size(older.size - entry.size)),
            None => "首次记录".to_string(),
        };
        println!(
            "{:<12} {:>10} {:>10} {:>10} {:>10}  {}",
            format_date(entry.time),
            format_size(entry.size),
            format_size(entry.debug_size),
            format_size(entry.release_size),
            format_size(entry.incremental_size),
            delta
        );
    }
    Ok(())
}

/// 打印一行项目信息
fn print_row(info: &ProjectInfo) {
    let last_build = info
        .last_build
        .map(format_relative_time)
        .unwrap_or_else(|| "从未构建".to_string());
    println!(
        "{} {:>10}   {} {}",
        pad(&info.name, 24),
        format_size(info.target_size),
        pad(&last_build, 12),
        info.path.display()
    );
}

/// 解析用户输入的项目名或路径
async fn resolve_project(store: &Store, input: &str) -> rutarget_core::Result<PathBuf> {
    let path = Path::new(input);
    if path.join("Cargo.toml").is_file() {
        return Ok(path.to_path_buf());
    }
    let snaps = store.latest_snapshots().await?;
    let matched: Vec<_> = snaps
        .iter()
        .filter(|s| s.name.eq_ignore_ascii_case(input))
        .collect();
    match matched.as_slice() {
        [one] => Ok(one.path.clone()),
        [] => Err(rutarget_core::Error::Message(format!(
            "未找到项目「{input}」（可改用项目路径，或先 rutarget scan 扫描入库）"
        ))),
        _ => Err(rutarget_core::Error::Message(format!(
            "项目名「{input}」不唯一，请改用项目路径"
        ))),
    }
}

/// 单个字符的显示宽度：ASCII 1 列，中日韩等宽字符 2 列。
fn char_width(c: char) -> usize {
    if c.is_ascii() { 1 } else { 2 }
}

/// 字符串的显示宽度（终端列数）。
fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// 按显示宽度截断过长名称（超出时以 `..` 结尾）。
fn truncate(name: &str, max: usize) -> String {
    if display_width(name) <= max {
        return name.to_string();
    }
    let budget = max.saturating_sub(2);
    let mut width = 0;
    let mut out = String::new();
    for c in name.chars() {
        let w = char_width(c);
        if width + w > budget {
            break;
        }
        width += w;
        out.push(c);
    }
    out.push_str("..");
    out
}

/// 左对齐补空格到指定显示宽度（`{:<N}` 按字符数补齐，中文会错位）。
fn pad(text: &str, width: usize) -> String {
    let text = truncate(text, width);
    let fill = width.saturating_sub(display_width(&text));
    format!("{text}{}", " ".repeat(fill))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_and_pad_count_display_width() {
        // 中文按 2 列计：4 个汉字 = 8 列
        assert_eq!(display_width("项目目录"), 8);
        assert_eq!(truncate("项目目录测试", 10), "项目目录..");
        assert_eq!(pad("项目", 8), "项目    ");
        // ASCII 行为不变
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(pad("hello", 8), "hello   ");
    }
}
