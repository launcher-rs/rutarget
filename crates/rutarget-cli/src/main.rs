//! rutarget 命令行入口。
//!
//! 子命令：list（列出入库项目）、scan（扫描目录并入库）、
//! clean（清理指定项目 target）、history（查看大小历史）。

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};

use rutarget_cleaner::{CleanLevel, clean};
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
            incremental,
            debug,
            release,
            all,
            cargo_clean,
        } => {
            let level = if cargo_clean {
                CleanLevel::CargoAll
            } else if all {
                CleanLevel::All
            } else if release {
                CleanLevel::Release
            } else if debug {
                CleanLevel::Debug
            } else {
                // --incremental 为默认级别（含显式传入）
                let _ = incremental;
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
    println!("{:<24} {:>10}   {:<12} 路径", "项目", "Target", "最后构建");
    for snap in &snaps {
        let last_build = snap
            .last_build
            .map(format_relative_time)
            .unwrap_or_else(|| "从未构建".to_string());
        println!(
            "{:<24} {:>10}   {:<12} {}",
            truncate(&snap.name, 24),
            format_size(snap.size),
            last_build,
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

/// 清理项目
async fn cmd_clean(project: &str, level: CleanLevel) -> rutarget_core::Result<()> {
    let store = Store::open_default().await?;
    let path = resolve_project(&store, project).await?;
    println!("清理 {} 的{} ...", path.display(), level.label());
    let freed = clean(&path, level)?;
    println!("已释放 {}", format_size(freed));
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
        "{:<24} {:>10}   {:<12} {}",
        truncate(&info.name, 24),
        format_size(info.target_size),
        last_build,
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

/// 截断过长名称（按字符数）
fn truncate(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        name.to_string()
    } else {
        let cut: String = name.chars().take(max.saturating_sub(2)).collect();
        format!("{cut}..")
    }
}
