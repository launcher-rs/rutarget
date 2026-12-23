//! rutarget 主界面：项目扫描列表、target 空间分解、安全清理。

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rgpui::components::status_bar::{StatusBar, StatusBarItem};
use rgpui::theme::ScrollbarShow;
use rgpui::title_bar::TitleBar;
use rgpui::{
    Anchor, Animation, AnimationExt, AnyElement, App, Bounds, Button, ButtonVariant,
    ButtonVariants, Card, Checkbox, ClipboardItem, Context, ContextMenuExt, DialogButtonProps,
    Disableable, Div, DropdownMenu, ExternalPaths, Icon, IconName, IntoElement, PathPromptOptions,
    Point, Popover, PopupMenuItem, Render, Root, ScrollHandle, ScrollStrategy, ScrollableElement,
    Scrollbar, ScrollbarAxis, SharedString, Spinner, Stateful, Task, Tooltip,
    UniformListScrollHandle, WeakEntity, Window, WindowBounds, WindowExt, WindowOptions, div, hsla,
    prelude::*, px, rgb, size, uniform_list,
};

use rutarget_cleaner::{CleanLevel, clean_detailed_cancellable, detect_in_use_many};
use rutarget_core::format::{format_count, format_date, format_relative_time, format_size};
use rutarget_core::fsutil::project_key;
use rutarget_core::scan_state::{
    ProgressHandle, ScanPhase, TargetCache, new_progress as make_progress,
};
use rutarget_core::{CancelToken, HistoryEntry, ProjectInfo, Store};
use rutarget_scanner::Scanner;

/// 详情面板展示的历史条数上限
const HISTORY_LIMIT: usize = 6;

/// 项目显示名（取目录名，取不到时用完整路径）
fn project_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// 状态栏的次要描述：扫描正在进行时附在清理提示之后。
///
/// 统一由 `refresh_status` 派生，不让扫描定时器和清理轮询各自直接写 `status`，
/// 否则两者并发时会互相覆盖，出现「正在清理 / 正在统计」来回跳。
#[derive(Clone, Default)]
struct ScanStatusNote {
    detail: Option<SharedString>,
}

/// 状态栏文案合成：清理优先，扫描作为次要信息附加。
fn status_from_parts(clean: Option<&SharedString>, scan: Option<&SharedString>) -> SharedString {
    match (clean, scan) {
        (Some(clean), Some(scan)) => format!("{clean} · {scan}").into(),
        (Some(clean), None) => clean.clone(),
        (None, Some(scan)) => scan.clone(),
        (None, None) => "就绪".into(),
    }
}

/// 清理进度快照：当前项目已删字节/文件数与预计总量，用于状态栏文案和进度条。
#[derive(Clone)]
struct CleanProgress {
    /// 当前第几个（1 起，0 表示还没开始）
    index: usize,
    /// 队列里共几个项目
    total: usize,
    /// 当前项目名
    name: String,
    /// 当前项目 key（用于把百分比显示到正确的项目行）
    key: String,
    /// 当前项目已释放字节
    freed: u64,
    /// 当前项目预计可释放字节（分母；已知 target 大小时才有意义）
    expected: u64,
    /// 当前项目已删除文件数
    files: u64,
    /// 当前项目 target 里的文件总数（扫描时统计，0 表示未知）
    files_total: u64,
    /// 清理级别：cargo clean 路径没有细粒度进度，文案单独处理
    level: CleanLevel,
    /// 本项清理开始时刻（用于算速度与剩余时间）
    started: std::time::Instant,
}

impl CleanProgress {
    /// 进度百分比 0.0~1.0。
    ///
    /// 优先用「文件数」：删 7 GB 但只有几千个文件时字节进度会一次跳很多，
    /// 文件数进度更平滑；没有文件总数时才退回字节进度。
    fn ratio(&self) -> Option<f32> {
        if self.level == CleanLevel::CargoAll {
            return None;
        }
        if self.files_total > 0 {
            return Some((self.files as f32 / self.files_total as f32).clamp(0.0, 1.0));
        }
        (self.expected > 0).then(|| (self.freed as f32 / self.expected as f32).clamp(0.0, 1.0))
    }
}

/// 本次清理预计删除的字节数（进度分母）：按级别取空间分解里对应的部分。
///
/// `All` / `CargoAll` 删除整个 target，其余级别只删对应产物；
/// 没有分解数据（仅历史快照）时返回 0，进度条不显示百分比。
fn expected_clean_bytes(info: &ProjectInfo, level: CleanLevel) -> u64 {
    match level {
        CleanLevel::Incremental => info.breakdown.as_ref().map(|b| b.incremental_size()),
        CleanLevel::Debug => info.breakdown.as_ref().map(|b| b.debug_size()),
        CleanLevel::Release => info.breakdown.as_ref().map(|b| b.release_size()),
        CleanLevel::All | CleanLevel::CargoAll => Some(info.target_size),
    }
    .unwrap_or(0)
}

/// 清理进行中的状态栏文案，例如
/// `正在清理 3/12：audio-cpp-rs · 36%（8,512/23,612 个文件）· 1.2/7.4 GB · 剩约 40 秒`
fn clean_status_text(p: &CleanProgress, freed_total: u64) -> String {
    let mut text = if p.total > 1 {
        format!("正在清理 {}/{}：{}", p.index, p.total, p.name)
    } else {
        format!("正在清理 {}", p.name)
    };
    if p.level == CleanLevel::CargoAll {
        let elapsed = p.started.elapsed().as_secs_f64();
        return format!(
            "{text} · 正在执行 cargo clean（可能等待 target 锁，无实时进度）… 已等待 {}",
            format_duration(elapsed as u64)
        );
    }
    if let Some(ratio) = p.ratio() {
        text.push_str(&format!(" · {}%", (ratio * 100.0).round() as u32));
    }
    if p.files_total > 0 {
        text.push_str(&format!(
            "（{}/{} 个文件）",
            format_count(p.files),
            format_count(p.files_total)
        ));
    }
    if p.expected > 0 {
        text.push_str(&format!(
            " · {}/{}",
            format_size(p.freed),
            format_size(p.expected)
        ));
    } else {
        text.push_str(&format!(" · 已释放 {}", format_size(p.freed)));
    }
    // 速度与剩余时间：让用户知道还要多久，而不是干等
    let elapsed = p.started.elapsed().as_secs_f64();
    if elapsed > 1.0 && p.files > 0 && p.files_total > p.files {
        let rate = p.files as f64 / elapsed;
        let remain = (p.files_total - p.files) as f64 / rate.max(1.0);
        if rate >= 1.0 {
            text.push_str(&format!(" · {:.0} 个文件/秒", rate));
        }
        if remain >= 1.0 {
            text.push_str(&format!(" · 剩约 {}", format_duration(remain as u64)));
        }
    }
    if p.total > 1 && freed_total > 0 {
        text.push_str(&format!(" · 累计 {}", format_size(freed_total)));
    }
    text
}

/// 秒数转「40 秒」「3 分 20 秒」「1 小时 5 分」
fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

/// 拆分根目录文本（支持 `;`、`；`、换行分隔，去重）
fn split_roots(text: &str) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    text.split([';', '；', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| seen.insert(project_key(p)))
        .collect()
}

/// 路径过长时保留尾部（最有辨识度的目录名），开头用 `…` 省略。
///
/// 按显示宽度计数：ASCII 算 1 列，中日韩等宽字符算 2 列，避免中文路径被过度截断。
fn shorten_path_tail(text: &str, max_cols: usize) -> String {
    let col = |c: char| if c.is_ascii() { 1 } else { 2 };
    let total: usize = text.chars().map(col).sum();
    if total <= max_cols {
        return text.to_string();
    }
    let mut out = String::from("…");
    let mut used = 2usize; // 省略号占 2 列
    let mut tail = Vec::new();
    for c in text.chars().rev() {
        let w = col(c);
        if used + w > max_cols {
            break;
        }
        used += w;
        tail.push(c);
    }
    tail.reverse();
    for c in tail {
        out.push(c);
    }
    out
}

/// 根目录列表合并为 `;` 分隔的文本
fn join_roots(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(";")
}

/// 项目归属的根目录索引：取最长前缀匹配，不属于任何根返回 None
fn root_index_of(roots: &[PathBuf], path: &Path) -> Option<usize> {
    let key = project_key(path);
    roots
        .iter()
        .enumerate()
        .filter(|(_, root)| {
            // 常规前缀匹配优先；历史库里的路径写法可能与当前根目录大小写不同，
            // 再退回到规范化 key 的前缀匹配（按组件边界，避免 abc/abcd 误判）。
            path.starts_with(root) || {
                let root_key = project_key(root);
                let root_key = root_key.trim_end_matches('/');
                key.strip_prefix(root_key)
                    .is_some_and(|rest| rest.starts_with('/'))
            }
        })
        .max_by_key(|(_, root)| root.components().count())
        .map(|(ix, _)| ix)
}

/// 把耗时格式化为 `M 分 S 秒` / `S 秒`
fn format_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs} 秒")
    } else {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    }
}

/// 构造扫描详情面板（Popover 内容），展示阶段、进度、当前项目与缓存命中情况。
fn scan_detail_panel(progress: &ProgressHandle) -> AnyElement {
    let snap = progress
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let title: SharedString = match snap.phase {
        ScanPhase::Discovering => "阶段 1/2：正在发现项目（快）".into(),
        ScanPhase::Analyzing => "阶段 2/2：正在统计 target 体积（较慢）".into(),
        ScanPhase::Cancelled => "扫描已取消".into(),
        ScanPhase::Idle => "扫描已结束".into(),
    };
    let elapsed = snap
        .started
        .map(|t| format_elapsed(t.elapsed()))
        .unwrap_or_else(|| "—".into());
    let cached_note = if snap.cached > 0 {
        format!(
            "其中 {} 个 target 未变化，已复用上次结果；{} 个尚未构建（0 B 属正常）",
            snap.cached, snap.no_target
        )
    } else {
        format!("{} 个尚未构建（0 B 属正常）", snap.no_target)
    };
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .w(px(320.))
        .child(
            div()
                .text_sm()
                .font_semibold()
                .text_color(rgb(0x1f2937))
                .child(title),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x4b5563))
                .child(SharedString::from(format!(
                    "已发现项目：{} 个",
                    snap.discovered
                ))),
        )
        .when(snap.phase == ScanPhase::Discovering, |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6b7280))
                    .child(SharedString::from(format!(
                        "已遍历：{} 个目录项",
                        snap.visited
                    ))),
            )
        })
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x4b5563))
                .child(SharedString::from(format!(
                    "深度统计：{}/{} 个完成",
                    snap.done,
                    snap.pending.max(snap.done)
                ))),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x6b7280))
                .child(SharedString::from(cached_note)),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x6b7280))
                .child(SharedString::from(format!("已耗时：{elapsed}"))),
        );
    if let Some(current) = &snap.current_dir {
        col = col.child(
            div()
                .text_xs()
                .text_color(rgb(0x2f6fed))
                .child(SharedString::from(format!("当前目录：{current}"))),
        );
    }
    if let Some(current) = &snap.current {
        col = col.child(
            div()
                .text_xs()
                .text_color(rgb(0x2f6fed))
                .child(SharedString::from(format!("当前项目：{current}"))),
        );
    }
    col.child(
        div().text_xs().text_color(rgb(0x9ca3af)).child(
            "发现层数可在「扫描目录 → 扫描深度」调整；统计体积较慢属正常，可点「停止」中断。",
        ),
    )
    .into_any_element()
}

/// 把清理失败诊断汇总成状态栏文案（按类别给出可操作建议）
fn format_clean_failures(failures: &[rutarget_cleaner::CleanFailure]) -> String {
    if failures.is_empty() {
        return String::new();
    }
    // 去重同类建议，避免多个文件占用时重复刷屏
    let mut kinds = Vec::new();
    for failure in failures {
        if !kinds.contains(&failure.kind) {
            kinds.push(failure.kind);
        }
    }
    let mut parts: Vec<String> = kinds
        .iter()
        .map(|kind| {
            let label = match kind {
                rutarget_cleaner::FailureKind::InUse => "文件被占用",
                rutarget_cleaner::FailureKind::Corrupt => "文件系统损坏",
                rutarget_cleaner::FailureKind::Other => "其他错误",
            };
            format!("{label}：{}", kind.advice())
        })
        .collect();
    // 附加上首个失败文件的路径，便于用户定位
    if let Some(first) = failures.first() {
        parts.push(format!(
            "例如 {}",
            first
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| first.path.display().to_string())
        ));
    }
    format!(" ⚠ {} 项无法删除（{}）", failures.len(), parts.join(" "))
}

/// 检测待清理项目是否有正在运行的程序占用，生成对话框提醒文案
fn busy_note(paths: &[PathBuf], level: CleanLevel) -> String {
    // 整批共享一份检测预算，避免选中项目越多、UI 阻塞越久
    let busy_files = detect_in_use_many(paths);
    if busy_files.is_empty() {
        return String::new();
    }
    let names: Vec<String> = busy_files
        .iter()
        .take(3)
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    let more = if busy_files.len() > 3 {
        format!(" 等 {} 个文件", busy_files.len())
    } else {
        String::new()
    };
    let action = if level == CleanLevel::CargoAll {
        "官方 cargo clean 会等待 target 锁，可能长时间无响应；内置清理则会跳过被占用文件。"
    } else {
        "将使用内置清理逐个跳过被占用文件；如需全部删除，请先关闭相关程序后重试。"
    };
    format!(
        "\n\n⚠ 检测到 {} 个构建产物正被占用（{}{}），可能有程序正在运行。{action}",
        busy_files.len(),
        names.join("、"),
        more
    )
}

/// 从弱引用读取指定行的项目路径并检测占用
fn busy_note_for_rows(
    this: &WeakEntity<RutargetApp>,
    rows: &[usize],
    level: CleanLevel,
    cx: &App,
) -> String {
    let Some(entity) = this.upgrade() else {
        return String::new();
    };
    let app = entity.read(cx);
    let paths: Vec<PathBuf> = rows
        .iter()
        .filter_map(|&ix| app.rows.get(ix).map(|row| row.info.path.clone()))
        .collect();
    busy_note(&paths, level)
}

/// 从弱引用读取所有勾选行的路径并检测占用
fn busy_note_for_selected(this: &WeakEntity<RutargetApp>, level: CleanLevel, cx: &App) -> String {
    let Some(entity) = this.upgrade() else {
        return String::new();
    };
    let app = entity.read(cx);
    let paths: Vec<PathBuf> = app
        .rows
        .iter()
        .filter(|row| row.selected)
        .map(|row| row.info.path.clone())
        .collect();
    busy_note(&paths, level)
}

/// 弹出清理确认对话框（详情面板与右键菜单共用）
fn open_clean_dialog(
    this: WeakEntity<RutargetApp>,
    name: SharedString,
    ix: usize,
    level: CleanLevel,
    danger: bool,
    window: &mut Window,
    cx: &mut App,
) {
    // 清理前检测是否有程序正在运行占用构建产物，给出醒目提醒
    let busy_note = busy_note_for_rows(&this, &[ix], level, cx);
    let action = if level == CleanLevel::CargoAll {
        format!("将调用官方 cargo clean 删除 {name} 的全部构建产物（可能等待 target 锁）")
    } else {
        format!("将删除 {name} 的{}", level.label())
    };
    let desc = SharedString::from(format!(
        "{action}。不会影响源码，下次构建自动重建。{busy_note}"
    ));
    window.open_alert_dialog(cx, move |alert, _, _| {
        let this = this.clone();
        alert
            .title(SharedString::from(format!("确认清理 {name}")))
            .description(desc.clone())
            .button_props(
                DialogButtonProps::default()
                    .ok_text("清理")
                    .ok_variant(if danger {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Primary
                    })
                    .cancel_text("取消")
                    .show_cancel(true),
            )
            .on_ok(move |_, _, cx| {
                this.update(cx, |this, cx| this.start_clean(ix, level, cx))
                    .ok();
                true
            })
    });
}

/// 弹出批量清理确认对话框（工具栏与右键菜单共用）
fn open_batch_clean_dialog(
    this: WeakEntity<RutargetApp>,
    count: usize,
    level: CleanLevel,
    danger: bool,
    window: &mut Window,
    cx: &mut App,
) {
    // 批量清理前检测勾选项目中是否有正在运行的程序占用
    let note = busy_note_for_selected(&this, level, cx);
    let action = if level == CleanLevel::CargoAll {
        format!("将调用官方 cargo clean 清理 {count} 个项目的全部构建产物（可能等待 target 锁）")
    } else {
        format!("将清理 {count} 个项目的{}", level.label())
    };
    let desc = SharedString::from(format!("{action}。不会影响源码，下次构建自动重建。{note}"));
    window.open_alert_dialog(cx, move |alert, _, _| {
        let this = this.clone();
        alert
            .title(SharedString::from(format!("确认批量清理 {count} 个项目")))
            .description(desc.clone())
            .button_props(
                DialogButtonProps::default()
                    .ok_text("清理")
                    .ok_variant(if danger {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Primary
                    })
                    .cancel_text("取消")
                    .show_cancel(true),
            )
            .on_ok(move |_, _, cx| {
                this.update(cx, |this, cx| this.start_clean_selected(level, cx))
                    .ok();
                true
            })
    });
}

/// 确认移除单个扫描目录
fn open_remove_root_dialog(
    this: WeakEntity<RutargetApp>,
    path: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    let label = path.to_string_lossy().to_string();
    window.open_alert_dialog(cx, move |alert, _, _| {
        let this = this.clone();
        let path = path.clone();
        alert
            .title(SharedString::from("移除扫描目录"))
            .description(SharedString::from(format!(
                "将从扫描列表中移除该目录：\n{label}\n\n不会删除磁盘上的文件。"
            )))
            .button_props(
                DialogButtonProps::default()
                    .ok_text("移除")
                    .ok_variant(ButtonVariant::Danger)
                    .cancel_text("取消")
                    .show_cancel(true),
            )
            .on_ok(move |_, window, cx| {
                this.update(cx, |this, cx| this.remove_saved_root(&path, window, cx))
                    .ok();
                true
            })
    });
}
fn open_clear_history_dialog(this: WeakEntity<RutargetApp>, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |alert, _, _| {
        let this = this.clone();
        alert
            .title(SharedString::from("清空历史记录"))
            .description(SharedString::from(
                "将删除所有项目的大小历史记录。项目列表和目录配置不受影响。",
            ))
            .button_props(
                DialogButtonProps::default()
                    .ok_text("清除")
                    .ok_variant(ButtonVariant::Danger)
                    .cancel_text("取消")
                    .show_cancel(true),
            )
            .on_ok(move |_, _, cx| {
                this.update(cx, |this, cx| this.start_clear_history(cx))
                    .ok();
                true
            })
    });
}

/// 弹出「关于」对话框：版本、用途与项目主页
fn open_about_dialog(window: &mut Window, cx: &mut App) {
    let description = format!(
        "版本 {}\n\nRust target 目录管理器：扫描磁盘上的 Rust 项目，统计 target 占用并按构建产物分解，支持安全清理与大小历史追踪。\n\n项目主页：https://github.com/launcher-rs/rutarget",
        crate::update::CURRENT_VERSION
    );
    window.open_alert_dialog(cx, move |alert, _, _| {
        alert
            .title(SharedString::from("关于 rutarget"))
            .description(SharedString::from(description.clone()))
            .button_props(
                DialogButtonProps::default()
                    .ok_text("关闭")
                    .show_cancel(false),
            )
    });
}

/// 列表可选列（项目名称列始终显示）
#[derive(Clone, Copy)]
struct Columns {
    /// 所在目录（项目父目录）
    path: bool,
    /// Target 大小
    size: bool,
    /// 最后构建时间
    last_build: bool,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            path: false,
            size: true,
            last_build: true,
        }
    }
}

impl Columns {
    /// 从 setting "columns" 解析（未保存过时用默认列）
    fn parse(text: Option<&str>) -> Self {
        let Some(text) = text else {
            return Self::default();
        };
        let mut columns = Self {
            path: false,
            size: false,
            last_build: false,
        };
        for part in text.split(',') {
            match part.trim() {
                "path" => columns.path = true,
                "size" => columns.size = true,
                "last" => columns.last_build = true,
                _ => {}
            }
        }
        columns
    }

    /// 序列化为 setting "columns"
    fn serialize(self) -> String {
        let mut parts = Vec::new();
        if self.path {
            parts.push("path");
        }
        if self.size {
            parts.push("size");
        }
        if self.last_build {
            parts.push("last");
        }
        parts.join(",")
    }
}

/// 项目列表排序方式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    /// 按 target 大小（大到小）
    Size,
    /// 按项目名称（A→Z）
    Name,
    /// 按最后构建时间（新到旧）
    LastBuild,
    /// 按项目路径
    Path,
}

impl SortMode {
    /// 该列首次点击时的排序方向：数值/时间默认降序，文本默认升序
    fn default_desc(self) -> bool {
        matches!(self, SortMode::Size | SortMode::LastBuild)
    }

    /// 从 setting "sort" 解析（兼容旧版只有列名的格式）
    fn parse(text: Option<&str>) -> (Self, bool) {
        let (key, desc) = match text {
            Some(text) => {
                let mut parts = text.split(':');
                (parts.next().unwrap_or(""), parts.next() == Some("desc"))
            }
            None => ("size", true),
        };
        let mode = match key {
            "name" => SortMode::Name,
            "last" => SortMode::LastBuild,
            "path" => SortMode::Path,
            _ => SortMode::Size,
        };
        (
            mode,
            if text.is_some_and(|t| t.contains(':')) {
                desc
            } else {
                mode.default_desc()
            },
        )
    }

    /// 序列化为 setting "sort"
    fn key(self, desc: bool) -> String {
        let key = match self {
            SortMode::Size => "size",
            SortMode::Name => "name",
            SortMode::LastBuild => "last",
            SortMode::Path => "path",
        };
        if desc {
            format!("{key}:desc")
        } else {
            format!("{key}:asc")
        }
    }
}

/// 项目行：扫描结果 + 勾选状态
#[derive(Clone)]
struct ProjectRow {
    /// 扫描结果
    info: ProjectInfo,
    /// 是否勾选（批量清理）
    selected: bool,
    /// 该行数据的新鲜度：本次统计 / 未变化复用 / 正在刷新 / 未构建
    source: DataState,
    /// 当前正在深度统计时，已遍历的字节数（实时大小；其他行为 None）
    live_size: Option<u64>,
}

/// 行数据状态（在列表「状态」列展示）。
///
/// 描述的是「这个值还能不能信」，而不是「值是从缓存还是历史库读出来的」——
/// 对用户来说缓存和历史快照是同一件事（都是上次的结果），分成两个词只会让人困惑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataState {
    /// 本次扫描刚统计完，值是最新的
    Scanned,
    /// target 未变化（浅层指纹一致），直接复用上次统计的值
    Unchanged,
    /// 显示的是上次的值，但 target 已变化，正在等待重新统计
    Refreshing,
    /// 没有任何历史数据，等待首次统计
    Pending,
    /// 没有 target 目录（未构建）
    NoTarget,
    /// 正在清理该项目 target
    Cleaning,
    /// 已勾选批量清理，排队等待前一个项目完成
    Queued,
    /// 清理完成（等待/已完成重新统计）
    Cleaned,
}

impl DataState {
    fn label(self, scanning: bool) -> &'static str {
        match self {
            Self::Scanned => "最新",
            Self::Unchanged => "未变",
            Self::Refreshing => {
                if scanning {
                    "刷新中"
                } else {
                    "未刷新"
                }
            }
            Self::Pending => "待统计",
            Self::NoTarget => "未构建",
            Self::Cleaning => "清理中…",
            Self::Queued => "等待清理",
            Self::Cleaned => "已清理",
        }
    }

    fn hint(self, scanning: bool) -> &'static str {
        match self {
            Self::Scanned => "本次扫描已统计完成，值是最新的",
            Self::Unchanged => "target 自上次统计后未变化，复用了上次结果",
            Self::Refreshing => {
                if scanning {
                    "target 有变化，正在重新统计（当前显示上次值）"
                } else {
                    "target 有变化，但当前未在扫描（当前显示上次值）"
                }
            }
            Self::Pending => "没有历史数据，等待首次统计",
            Self::NoTarget => "项目下没有 target 目录（尚未构建），0 B 属正常",
            Self::Cleaning => "正在清理该项目的 target 目录",
            Self::Queued => "已加入清理队列，等前面的项目清理完成",
            Self::Cleaned => "清理已完成，已重新统计该项目",
        }
    }

    /// 清理相关的状态会抢占「统计中」的显示：一行同时被扫描和清理时，
    /// 以清理为准，否则会出现「图标是清理、文字却是统计中」的自相矛盾。
    fn is_cleaning(self) -> bool {
        matches!(self, Self::Cleaning | Self::Queued | Self::Cleaned)
    }

    /// 状态列最终显示的文案（文字, 悬停提示）。
    ///
    /// `live` 表示该行正在实时统计（大小在增长）。清理状态优先于实时统计，
    /// 两者同时成立时按清理显示，保证图标与文字一致。
    fn display(self, scanning: bool, live: bool) -> (&'static str, &'static str) {
        if live && !self.is_cleaning() {
            return ("统计中", "正在遍历 target 目录，右侧大小实时增长");
        }
        (self.label(scanning), self.hint(scanning))
    }

    fn color(self) -> rgpui::Hsla {
        match self {
            Self::Scanned => hsla(142. / 360., 0.7, 0.36, 1.),
            Self::Unchanged => hsla(220. / 360., 0.8, 0.55, 1.),
            Self::Refreshing => hsla(32. / 360., 0.85, 0.45, 1.),
            Self::Pending => hsla(0., 0., 0.55, 1.),
            Self::NoTarget => hsla(0., 0., 0.60, 1.),
            Self::Cleaning => hsla(28. / 360., 0.90, 0.48, 1.),
            Self::Queued => hsla(28. / 360., 0.55, 0.50, 1.),
            Self::Cleaned => hsla(142. / 360., 0.65, 0.40, 1.),
        }
    }
}

struct TabDrag {
    from: usize,
}

/// 页签拖拽时跟随鼠标的浮层
struct TabDragPreview {
    label: SharedString,
}

impl Render for TabDragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(12.))
            .py(px(4.))
            .rounded(px(6.))
            .bg(rgb(0xeef4ff))
            .border_1()
            .border_color(rgb(0x2f6fed))
            .text_sm()
            .text_color(rgb(0x2f6fed))
            .child(self.label.clone())
    }
}

/// 应用根视图（热更新要求状态全部放在实体字段里）
pub struct RutargetApp {
    /// 当前参与扫描的根目录
    roots: Vec<PathBuf>,
    /// 已保存的扫描根目录（标题栏菜单里的候选列表，含未勾选项）
    known_roots: Vec<PathBuf>,
    /// 列表可选列
    columns: Columns,
    /// 项目列表排序方式
    sort: SortMode,
    /// 当前排序方向：true 降序，false 升序
    sort_desc: bool,
    /// 项目行
    rows: Vec<ProjectRow>,
    /// 当前页签：0 项目列表 / >=1 对应根目录（索引 = tab - 1）
    tab: usize,
    /// 详情面板展示的行号
    detail_ix: Option<usize>,
    /// 是否正在扫描
    scanning: bool,
    /// 扫描取消令牌：停止按钮触发，后台遍历检查后尽快退出
    scan_cancel: CancelToken,
    /// 扫描代次：丢弃上一轮扫描迟到的完成回调，避免覆盖新一轮结果
    scan_generation: u64,
    /// 扫描期间又加入了新根目录：当前扫描结束后自动补扫
    scan_pending: bool,
    /// 项目发现深度（1~8 层，默认 3；可在「扫描目录」菜单调整）
    scan_depth: usize,
    /// 状态栏主文案（由 `refresh_status` 统一派生）
    status: SharedString,
    /// 扫描中的简短/详细文案，供清理并发时合并显示
    scan_status: ScanStatusNote,
    /// 清理过程中的状态栏文案；有值时优先于扫描提示
    clean_status: Option<SharedString>,
    /// 历史存储（未打开数据库时为 None）
    store: Option<Store>,
    /// 详情面板的大小历史缓存（异步加载，恒为当前选中项目）
    history: Vec<HistoryEntry>,
    /// 历史加载任务（持有防 drop 取消）
    history_task: Option<Task<()>>,
    /// 扫描任务（持有防 drop 取消）
    scan_task: Option<Task<()>>,
    /// 定时刷新扫描进度的任务（每 120ms 触发一次 UI 重绘）
    scan_tick_task: Option<Task<()>>,
    /// 扫描进度共享句柄（后台写入、UI 读取，供详情面板展示）
    scan_progress: Option<ProgressHandle>,
    /// Discovered project dirs streamed during scan (background writes, UI drains).
    scan_discovered_sink: Option<std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>>,

    /// Project keys currently being cleaned; scan should skip them to avoid contention/stale overwrite.
    scan_cleaning_keys: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// 体积缓存：浅层指纹未变的项目直接复用上次统计
    target_cache: TargetCache,
    /// 清理任务（只保留最新一个，仅用于生命周期；不要用 drop 取消——
    /// 取消会跳过收尾逻辑，导致清理标记残留、行一直停在「清理中」）
    clean_task: Option<Task<()>>,
    /// 清理取消令牌：「取消清理」按钮触发，删除热点检查后尽快退出
    clean_cancel: CancelToken,
    /// 清理进度（None 表示没有清理在跑），驱动状态栏文案与进度条
    clean_progress: Option<CleanProgress>,
    /// 正在后台补算文件数的项目 key（旧缓存没有文件数，点开详情时补算一次）
    file_count_pending: Option<String>,
    /// 设置持久化任务：按设置 key 保存，同一个 key 只保留最新一个
    /// （新值总是完整状态，取消旧任务安全），不同 key 的任务互不取消
    settings_tasks: std::collections::HashMap<String, Task<()>>,
    /// 详情面板滚动句柄
    detail_scroll: ScrollHandle,
    /// 项目列表滚动句柄（用于绘制滚动条）
    list_scroll: UniformListScrollHandle,
    /// 页签栏横向滚动句柄（文件夹页签溢出时）
    tab_scroll: ScrollHandle,
    /// 详情分区折叠状态：空间分解 / 清理 / 大小历史
    fold_breakdown: bool,
    fold_clean: bool,
    fold_history: bool,
    /// 多 target 目录分解的折叠状态（key=target dir path）
    folded_target_dirs: std::collections::HashSet<String>,
    /// 更新状态栏进度模型（检查/下载进度）
    pub(crate) update_status: rgpui_extra::updater::ui::UpdateStatus,
    /// 待处理的更新对话框数据
    pub(crate) update_dialog: Option<crate::update_ui::UpdateDialogState>,
}

/// 初始化应用：初始化 Tokio 运行时、打开数据库并创建主窗口
pub fn init(cx: &mut App) {
    if !rgpui::tokio::is_initialized(cx) {
        rgpui::tokio::init(cx);
    }
    let handle = rgpui::tokio::Tokio::handle(cx);
    let (
        store,
        last_root,
        known_text,
        columns_text,
        sort_text,
        snapshots,
        target_cache,
        depth_text,
    ) = match handle.block_on(async {
        let store = Store::open_default().await?;
        let root = store.setting("scan_root").await?;
        let known = store.setting("known_roots").await?;
        let columns = store.setting("columns").await?;
        let sort = store.setting("sort").await?;
        let depth = store.setting("scan_depth").await?;
        // 先读出上次扫描结果，让窗口一打开就有内容（后台扫描完成后替换）
        let snapshots = store.latest_snapshots().await.unwrap_or_default();
        // 体积缓存：target 未变化时跳过耗时的深度统计
        let cache = store.target_cache().await;
        Ok::<_, rutarget_core::Error>((store, root, known, columns, sort, snapshots, cache, depth))
    }) {
        Ok((store, root, known, columns, sort, snapshots, cache, depth)) => (
            Some(store),
            root,
            known,
            columns,
            sort,
            snapshots,
            cache,
            depth,
        ),
        Err(err) => {
            eprintln!("打开历史数据库失败（历史记录不可用）: {err}");
            (
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                TargetCache::new(),
                None,
            )
        }
    };
    let scan_depth = depth_text
        .as_deref()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|d| d.clamp(1, 8))
        .unwrap_or(3);
    let columns = Columns::parse(columns_text.as_deref());
    let (sort, sort_desc) = SortMode::parse(sort_text.as_deref());
    // 首次运行或旧版本升级：以当前扫描根目录作为已保存列表的起点
    let mut known_roots = known_text.as_deref().map(split_roots).unwrap_or_default();
    if known_roots.is_empty()
        && let Some(root) = &last_root
    {
        known_roots = split_roots(root);
    }
    let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(760.0), px(480.0))),
            // 自绘标题栏：标题栏拖拽、双击最大化、窗口控制按钮由 TitleBar 负责
            ..TitleBar::window_options()
        },
        |window, cx| {
            cx.new(|cx| {
                RutargetApp::new(
                    window,
                    cx,
                    store,
                    last_root,
                    known_roots,
                    columns,
                    sort,
                    sort_desc,
                    snapshots.clone(),
                    target_cache.clone(),
                    scan_depth,
                )
            })
        },
    );
    if let Err(err) = opened {
        eprintln!("打开窗口失败: {err}");
    }
    cx.activate(true);
}

impl RutargetApp {
    /// 创建根视图：恢复上次扫描根目录并自动扫描
    // 构造参数即启动时要恢复的全部配置，打包成 struct 只会多一层间接，收益有限
    #[allow(clippy::too_many_arguments)]
    fn new(
        _window: &mut Window,
        cx: &mut Context<Self>,
        store: Option<Store>,
        last_root: Option<String>,
        known_roots: Vec<PathBuf>,
        columns: Columns,
        sort: SortMode,
        sort_desc: bool,
        snapshots: Vec<rutarget_core::ProjectSnapshot>,
        target_cache: TargetCache,
        scan_depth: usize,
    ) -> Self {
        let roots = last_root.as_deref().map(split_roots).unwrap_or_default();
        // 上次扫描结果作为占位列表，只保留属于当前根目录的项目
        let rows: Vec<ProjectRow> = snapshots
            .into_iter()
            .filter(|s| root_index_of(&roots, &s.path).is_some())
            .map(|s| ProjectRow {
                info: ProjectInfo {
                    name: s.name,
                    path: s.path.clone(),
                    // 历史库未保存 target-shim 等目录，后台扫描完成后会补全
                    target_dirs: Vec::new(),
                    target_size: s.size,
                    file_count: 0,
                    breakdown: None,
                    target_breakdowns: Vec::new(),
                    last_build: s.last_build,
                },
                selected: false,
                // 启动时显示的是上次扫描结果，扫描完成后会被刷新
                source: DataState::Refreshing,
                live_size: None,
            })
            .collect();
        let has_cached = !rows.is_empty();
        let mut app = Self {
            roots,
            known_roots,
            columns,
            sort,
            sort_desc,
            rows,
            tab: 0,
            detail_ix: has_cached.then_some(0),
            scanning: false,
            scan_cancel: CancelToken::new(),
            scan_generation: 0,
            scan_pending: false,
            scan_depth,
            status: "就绪".into(),
            scan_status: ScanStatusNote::default(),
            clean_status: None,
            store,
            history: Vec::new(),
            history_task: None,
            scan_task: None,
            scan_tick_task: None,
            scan_progress: None,
            scan_discovered_sink: None,
            scan_cleaning_keys: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            target_cache,
            clean_task: None,
            clean_cancel: CancelToken::new(),
            clean_progress: None,
            file_count_pending: None,
            settings_tasks: std::collections::HashMap::new(),
            detail_scroll: ScrollHandle::new(),
            list_scroll: UniformListScrollHandle::new(),
            tab_scroll: ScrollHandle::new(),
            fold_breakdown: false,
            fold_clean: false,
            fold_history: false,
            folded_target_dirs: std::collections::HashSet::new(),
            update_status: rgpui_extra::updater::ui::UpdateStatus::default(),
            update_dialog: None,
        };
        if has_cached {
            app.sort_rows();
            app.refresh_history(cx);
        }
        // 恢复上次扫描根目录并自动扫描；有缓存时先显示上次结果
        if !app.roots.is_empty() {
            app.start_scan(cx);
            if has_cached {
                app.set_scan_status("正在扫描（先显示上次扫描结果）…");
                cx.notify();
            }
        }
        app
    }

    /// 当前参与扫描的根目录
    fn root_paths(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    /// 项目归属的根目录索引（取最长前缀；不属于任何根返回 None）
    fn root_of(&self, path: &Path) -> Option<usize> {
        root_index_of(&self.roots, path)
    }

    /// 更新当前根目录列表，并记住新出现的目录
    fn apply_roots(&mut self, roots: &[PathBuf], _window: &mut Window, cx: &mut Context<Self>) {
        self.roots = roots.to_vec();
        // 当前页签指向被移除的文件夹时回到「项目列表」
        // tab>=1 表示文件夹页签（索引 tab-1），越界条件等价于 tab > roots.len()
        if self.tab > self.roots.len() {
            self.tab = 0;
        }
        self.remember_roots(roots);
        self.persist_known_roots(cx);
        self.ensure_detail_visible(cx);
        cx.notify();
    }

    /// 把根目录加入已保存列表（去重）
    fn remember_roots(&mut self, roots: &[PathBuf]) {
        for root in roots {
            if !self.known_roots.contains(root) {
                self.known_roots.push(root.clone());
            }
        }
    }

    /// 记住一个设置写入任务：只替换同一个 key 的旧任务。
    ///
    /// 直接 `settings_task = Some(..)` 会在切换不同设置时把上一个在途写入
    /// drop 掉（Task drop = 取消），导致无关设置丢失。
    fn keep_settings_task(&mut self, key: &str, task: Task<()>) {
        self.settings_tasks.insert(key.to_string(), task);
    }

    /// 持久化已保存根目录列表
    fn persist_known_roots(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let text = join_roots(&self.known_roots);
        let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
            store.set_setting("known_roots", &text).await?;
            Ok(())
        });
        let task = cx.spawn(async move |_, _| {
            if let Err(err) = task.await {
                eprintln!("保存根目录列表失败: {err}");
            }
        });
        self.keep_settings_task("known_roots", task);
    }

    /// 设置项目发现深度并持久化（1~8 层）
    fn set_scan_depth(&mut self, depth: usize, cx: &mut Context<Self>) {
        self.scan_depth = depth.clamp(1, 8);
        if let Some(store) = self.store.clone() {
            let value = self.scan_depth.to_string();
            let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                store.set_setting("scan_depth", &value).await?;
                Ok(())
            });
            let task = cx.spawn(async move |_, _| {
                if let Err(err) = task.await {
                    eprintln!("保存扫描深度失败: {err}");
                }
            });
            self.keep_settings_task("scan_depth", task);
        }
        self.status = format!("扫描深度已设为 {} 层，下次扫描生效", self.scan_depth).into();
        cx.notify();
    }

    /// 把根目录勾选/取消勾选（子菜单点击），不自动扫描
    fn toggle_root(&mut self, path: &std::path::Path, window: &mut Window, cx: &mut Context<Self>) {
        let mut roots = self.root_paths();
        let removed = match roots.iter().position(|p| p == path) {
            Some(pos) => {
                roots.remove(pos);
                true
            }
            None => {
                roots.push(path.to_path_buf());
                false
            }
        };
        self.apply_roots(&roots, window, cx);
        self.status = if removed {
            format!("已从扫描列表移除 {}，点击「扫描」生效", path.display())
        } else {
            format!("已加入扫描列表 {}，点击「扫描」生效", path.display())
        }
        .into();
        cx.notify();
    }

    /// 清空扫描根目录（保留已保存列表）
    /// Remove one saved directory from both active roots and known list.
    fn remove_saved_root(
        &mut self,
        path: &std::path::Path,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.roots.retain(|p| p != path);
        self.known_roots.retain(|p| p != path);
        let roots = self.roots.clone();
        self.rows
            .retain(|r| root_index_of(&roots, &r.info.path).is_some());
        if self.detail_ix.unwrap_or(0) >= self.rows.len() {
            self.detail_ix = if self.rows.is_empty() { None } else { Some(0) };
        }
        self.persist_known_roots(cx);
        if let Some(store) = self.store.clone() {
            let root_str = join_roots(&self.roots);
            let known_str = join_roots(&self.known_roots);
            let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                store.set_setting("scan_root", &root_str).await?;
                store.set_setting("known_roots", &known_str).await?;
                Ok(())
            });
            task.detach();
        }
        self.status = format!("已移除目录 {}", path.display()).into();
        cx.notify();
    }

    /// Remove saved directories that no longer exist.
    fn remove_missing_roots(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let before = self.known_roots.len();
        self.known_roots.retain(|p| p.is_dir());
        self.roots.retain(|p| p.is_dir());
        let removed = before.saturating_sub(self.known_roots.len());
        let roots = self.roots.clone();
        self.rows
            .retain(|r| root_index_of(&roots, &r.info.path).is_some());
        if self.detail_ix.unwrap_or(0) >= self.rows.len() {
            self.detail_ix = if self.rows.is_empty() { None } else { Some(0) };
        }
        self.persist_known_roots(cx);
        if let Some(store) = self.store.clone() {
            let root_str = join_roots(&self.roots);
            let known_str = join_roots(&self.known_roots);
            let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                store.set_setting("scan_root", &root_str).await?;
                store.set_setting("known_roots", &known_str).await?;
                Ok(())
            });
            task.detach();
        }
        self.status = if removed == 0 {
            "没有失效目录".into()
        } else {
            format!("已移除 {} 个失效目录", removed).into()
        };
        cx.notify();
    }

    fn clear_roots(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.scanning {
            self.stop_scan(cx);
        }
        self.roots.clear();
        self.known_roots.clear();
        self.rows.clear();
        self.history.clear();
        self.detail_ix = None;
        self.tab = 0;
        self.persist_known_roots(cx);
        if let Some(store) = self.store.clone() {
            let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                store.set_setting("scan_root", "").await?;
                store.set_setting("known_roots", "").await?;
                Ok(())
            });
            task.detach();
        }
        self.status = "已清空目录列表".into();
        cx.notify();
    }

    /// 目录选择器选中的目录加入扫描列表并立即扫描
    fn add_roots(&mut self, roots: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let mut all = self.root_paths();
        let before = all.len();
        for root in roots {
            if !all.contains(&root) {
                all.push(root);
            }
        }
        let added = all.len() - before;
        self.apply_roots(&all, window, cx);
        if added == 0 {
            self.status = "所选目录已在扫描列表中".into();
            cx.notify();
            return;
        }
        self.start_scan(cx);
    }

    /// 打开系统目录选择器，选中的目录加入扫描列表并立即扫描（菜单与工具栏共用）
    fn pick_roots(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some(SharedString::from("选择要扫描的目录")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(picked))) = receiver.await else {
                return;
            };
            let roots: Vec<PathBuf> = picked.into_iter().map(|p| p.into_path()).collect();
            this.update_in(cx, |this, window, cx| this.add_roots(roots, window, cx))
                .ok();
        })
        .detach();
    }

    /// 切换可选列的显示状态并持久化
    fn toggle_column(&mut self, key: &'static str, cx: &mut Context<Self>) {
        match key {
            "path" => self.columns.path = !self.columns.path,
            "size" => self.columns.size = !self.columns.size,
            "last" => self.columns.last_build = !self.columns.last_build,
            _ => {}
        }
        if let Some(store) = self.store.clone() {
            let text = self.columns.serialize();
            let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                store.set_setting("columns", &text).await?;
                Ok(())
            });
            let task = cx.spawn(async move |_, _| {
                if let Err(err) = task.await {
                    eprintln!("保存显示列失败: {err}");
                }
            });
            self.keep_settings_task("columns", task);
        }
        cx.notify();
    }

    /// 拖放文件夹到窗口：目录加入扫描列表并扫描（拖入文件时取其父目录）
    fn add_dropped_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut roots = Vec::new();
        for path in paths {
            let dir = if path.is_dir() {
                path
            } else if let Some(parent) = path.parent() {
                parent.to_path_buf()
            } else {
                continue;
            };
            if !roots.contains(&dir) {
                roots.push(dir);
            }
        }
        if roots.is_empty() {
            self.status = "没有可扫描的目录".into();
            cx.notify();
            return;
        }
        self.add_roots(roots, window, cx);
    }

    /// 启动后台扫描：完成后刷新列表并写入历史
    fn drain_discovered_sink(&mut self) {
        let Some(sink) = &self.scan_discovered_sink else {
            return;
        };
        let drained: Vec<PathBuf> = {
            let Ok(mut g) = sink.lock() else {
                return;
            };
            if g.is_empty() {
                return;
            }
            std::mem::take(&mut *g)
        };
        let mut changed = false;
        for dir in drained {
            let key = project_key(&dir);
            if self.rows.iter().any(|r| project_key(&r.info.path) == key) {
                continue;
            }
            // 跳过疑似 workspace 成员；scanner 发现阶段已过滤，这里做防御性二次过滤，
            // 与最终收敛用同一判定，避免流式行与最终列表不一致。
            if rutarget_scanner::is_workspace_member_like(&dir) {
                continue;
            }
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.to_string_lossy().into_owned());
            self.rows.push(ProjectRow {
                info: ProjectInfo {
                    name,
                    path: dir,
                    target_dirs: Vec::new(),
                    target_size: 0,
                    file_count: 0,
                    breakdown: None,
                    target_breakdowns: Vec::new(),
                    last_build: None,
                },
                selected: false,
                source: DataState::Pending,
                live_size: None,
            });
            changed = true;
        }
        if changed {
            self.sort_rows();
            if self.detail_ix.is_none() && !self.rows.is_empty() {
                self.detail_ix = Some(0);
            }
        }
    }

    /// 启动扫描：发现项目并统计缓存未命中的 target 体积
    fn start_scan(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            // 扫描中新增根目录：记下，等本轮结束后补扫
            self.scan_pending = true;
            return;
        }
        let roots = self.root_paths();
        if roots.is_empty() {
            self.status = "请先添加扫描目录（标题栏「扫描目录」→「选择文件夹…」）".into();
            cx.notify();
            return;
        }
        let (roots, missing): (Vec<_>, Vec<_>) = roots.into_iter().partition(|r| r.is_dir());
        if roots.is_empty() {
            self.status = format!(
                "目录不存在: {}",
                missing
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            )
            .into();
            cx.notify();
            return;
        }
        // 新一轮：递增代次并换用独立令牌。旧任务手上的旧令牌永远保持取消态，
        // 不会因为新一轮 reset() 而“复活”继续写缓存。
        self.scan_generation = self.scan_generation.wrapping_add(1);
        let generation = self.scan_generation;
        self.scan_cancel = CancelToken::new();
        let cancel = self.scan_cancel.clone();
        self.scanning = true;
        self.set_scan_status(if roots.len() == 1 {
            format!("正在扫描 {} ...", roots[0].display())
        } else {
            format!("正在扫描 {} 个目录 ...", roots.len())
        });
        cx.notify();
        let root_str = roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(";");
        let scanned_roots = roots.clone();
        let missing_count = missing.len();

        // 共享进度：后台写入，UI 通过定时 tick 重绘读取
        let progress = make_progress();
        self.scan_progress = Some(progress.clone());
        let live_bytes = progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_bytes
            .clone();
        {
            let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
            p.current = None;
            p.current_key = None;
        }
        // 定时刷新：让详情面板的耗时/进度实时跳动（不阻塞扫描后台任务）。
        // 先 drop 上一轮 tick，避免多轮扫描叠加多个定时器。
        self.scan_tick_task = None;
        self.scan_tick_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.scanning {
                            this.drain_discovered_sink();
                            // 克隆句柄后再读：这样可以在持锁期间安全地更新 rows，
                            // 不会与 this.scan_progress 的借用冲突。
                            let progress = this.scan_progress.clone();
                            if let Some(progress) = &progress
                                && let Ok(g) = progress.lock()
                            {
                                // 扫描与清理可以同时进行：有清理任务时把清理提示放到前面，
                                // 不要每 120ms 用扫描进度把「正在清理…」覆盖掉。
                                match g.phase {
                                    ScanPhase::Discovering => {
                                        let text: SharedString =
                                            format!("正在发现项目… 已发现 {} 个", g.discovered)
                                                .into();
                                        this.scan_status.detail = Some(text.clone());
                                        this.refresh_status();
                                    }
                                    ScanPhase::Analyzing => {
                                        let total = g.pending;
                                        let done = g.done.min(total);
                                        let name = g.current.as_deref().unwrap_or("");
                                        let live =
                                            g.live_bytes.load(std::sync::atomic::Ordering::Relaxed);
                                        let scan_text: SharedString = if name.is_empty() {
                                            format!("正在统计 target 大小… {}/{}", done, total)
                                                .into()
                                        } else {
                                            format!(
                                                "正在统计 target 大小… {}/{} ({name} · 已扫描 {})",
                                                done,
                                                total,
                                                format_size(live)
                                            )
                                            .into()
                                        };
                                        this.scan_status.detail = Some(scan_text);
                                        this.refresh_status();
                                        // 把实时大小写到当前项目行，数字持续增长即可
                                        // 让用户确认没有卡住；扫描完成后由准确结果覆盖。
                                        // 该行已被用户拉去清理时不再写入：清理会删掉目录，
                                        // 实时增长的数字和「清理中」状态会互相打架。
                                        if let Some(key) = &g.current_key
                                            && let Some(row) = this
                                                .rows
                                                .iter_mut()
                                                .find(|r| project_key(&r.info.path) == *key)
                                            && !row.source.is_cleaning()
                                        {
                                            row.live_size = Some(live);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        }));

        let cache = self.target_cache.clone();
        // 已知大小（上次结果/历史快照）：阶段 2 先扫小项目，让列表尽快出现「最新」，
        // 超大 target 放最后，避免一启动就卡在 100 GB+ 的项目上。
        let previous_sizes: std::collections::HashMap<String, u64> = self
            .rows
            .iter()
            .map(|r| (project_key(&r.info.path), r.info.target_size))
            .collect();
        let scan_depth = self.scan_depth;
        let discovered_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        self.scan_discovered_sink = Some(discovered_sink.clone());
        let cleaning_keys = self.scan_cleaning_keys.clone();
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            // ===== 阶段 1：发现项目（快），命中缓存的项目立即得到完整体积 =====
            let discover_cancel = cancel.clone();
            let discover_progress = progress.clone();
            let discover_sink = discovered_sink.clone();
            let dirs = cx
                .background_spawn({
                    let c = discover_cancel.clone();
                    async move {
                        let mut scanner = Scanner::new();
                        scanner.max_depth = scan_depth;
                        scanner.discover_roots_streaming(
                            &roots,
                            &c,
                            &discover_progress,
                            &discover_sink,
                        )
                    }
                })
                .await;
            if discover_cancel.is_cancelled() {
                this.update(cx, |this, cx| {
                    if generation == this.scan_generation {
                        this.scanning = false;
                        this.scan_status.detail = None;
                        this.set_scan_status("扫描已停止");
                        cx.notify();
                    }
                })
                .ok();
                return;
            }

            let scanner = Scanner::new();
            let prepared: Vec<_> = dirs
                .iter()
                .map(|dir| scanner.prepare_project(dir, &cache))
                .collect();
            let no_target_n = prepared.iter().filter(|p| p.no_target).count();
            // 真正命中缓存的数量：排除"没有 target 目录"的空项目
            let cached_n = prepared
                .iter()
                .filter(|p| p.cached.is_some() && !p.no_target)
                .count();
            let mut missed_dirs: Vec<PathBuf> = prepared
                .iter()
                .filter(|p| p.cached.is_none())
                .map(|p| p.dir.clone())
                .collect();
            // 小项目优先：先完成的可立即标记「最新」，大 target 放最后。
            // 未知大小（新项目）按 0 处理，优先统计。
            missed_dirs
                .sort_by_key(|dir| previous_sizes.get(&project_key(dir)).copied().unwrap_or(0));
            let missed_n = missed_dirs.len();
            {
                let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                p.discovered = dirs.len();
                p.cached = cached_n;
                p.no_target = no_target_n;
                p.pending = missed_n;
                p.phase = if missed_n == 0 {
                    ScanPhase::Idle
                } else {
                    ScanPhase::Analyzing
                };
            }

            // 阶段 1 结果立刻显示。关键：未命中缓存的项目**保留旧值**（过期缓存或启动快照），
            // 标记为「上次」，避免扫描期间把已有的大小/构建时间清空。
            this.update(cx, |this, cx| {
                if generation != this.scan_generation {
                    return;
                }
                // 启动快照（当前 rows）按 key 索引，作为最后兜底
                let previous: std::collections::HashMap<String, ProjectInfo> = this
                    .rows
                    .iter()
                    .map(|r| (project_key(&r.info.path), r.info.clone()))
                    .collect();
                let mut rows = Vec::with_capacity(prepared.len());
                for p in prepared {
                    let (info, source) = if let Some(info) = p.cached {
                        let source = if p.no_target {
                            DataState::NoTarget
                        } else {
                            DataState::Unchanged
                        };
                        (info, source)
                    } else if let Some(stale) = p.stale {
                        (stale, DataState::Refreshing)
                    } else if let Some(old) = previous.get(&project_key(&p.dir)) {
                        (old.clone(), DataState::Refreshing)
                    } else {
                        (
                            ProjectInfo {
                                name: p
                                    .dir
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                path: p.dir,
                                target_dirs: Vec::new(),
                                target_size: 0,
                                file_count: 0,
                                breakdown: None,
                                target_breakdowns: Vec::new(),
                                last_build: None,
                            },
                            DataState::Pending,
                        )
                    };
                    rows.push(ProjectRow {
                        info,
                        selected: false,
                        source,
                        live_size: None,
                    });
                }
                // 详情选中项按项目 key 迁移：行会被整体替换并重新排序，按下标会错位。
                let detail_key = this
                    .detail_ix
                    .and_then(|ix| this.rows.get(ix))
                    .map(|row| project_key(&row.info.path));
                this.rows = rows;
                // Preserve user's selected sort (including when showing cached rows during scan).
                this.sort_rows();
                this.detail_ix = detail_key
                    .and_then(|key| {
                        this.rows
                            .iter()
                            .position(|row| project_key(&row.info.path) == key)
                    })
                    .or_else(|| this.rows.first().map(|_| 0));
                this.reset_detail_scroll();
                if missed_n == 0 {
                    // 全部命中缓存：直接收尾
                    this.scanning = false;
                }
                cx.notify();
            })
            .ok();

            // ===== 阶段 2：只对缓存未命中的项目做深度统计，逐批上报进度 =====
            // 按大小升序（上面已排序），小项目先完成。
            // 批大小保持 1：当前项目的大小要实时增长，两个项目并行会让
            // 「已扫描字节」无法准确归属到某一行，也会让进度数字等待整批。
            let batch_size = 1usize;
            let mut updated_cache = cache;
            let mut done_count = 0usize;
            let mut batches_since_save = 0usize;
            let mut last_cache_save = std::time::Instant::now();
            for chunk_start in (0..missed_dirs.len()).step_by(batch_size) {
                if cancel.is_cancelled() {
                    break;
                }
                let mut chunk: Vec<PathBuf> = missed_dirs[chunk_start..]
                    .iter()
                    .take(batch_size)
                    .cloned()
                    .collect();
                if let Ok(g) = cleaning_keys.lock() {
                    chunk.retain(|p| !g.contains(&project_key(p)));
                }
                if chunk.is_empty() {
                    continue;
                }
                {
                    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                    let names: Vec<String> = chunk
                        .iter()
                        .filter_map(|d| d.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .collect();
                    p.current = (!names.is_empty()).then(|| names.join("、"));
                    p.current_key = chunk.first().map(|d| project_key(d));
                }
                // 当前项目的实时大小从 0 开始累计（只影响展示，不影响最终统计）
                live_bytes.store(0, std::sync::atomic::Ordering::Relaxed);
                let batch_cancel = cancel.clone();
                let cleaning_for_batch = cleaning_keys.clone();
                let scan_live = live_bytes.clone();
                let results = cx
                    .background_spawn(async move {
                        Scanner::new().with_live(scan_live).analyze_batch_with_skip(
                            &chunk,
                            &batch_cancel,
                            &|p| {
                                cleaning_for_batch
                                    .lock()
                                    .ok()
                                    .is_some_and(|g| g.contains(&project_key(p)))
                            },
                        )
                    })
                    .await;

                // 取消后本批可能是“部分统计”（analyzer 只 break 不报错）：
                // 整批丢弃，绝不能把部分体积写进缓存或标记为「最新」。
                if cancel.is_cancelled() {
                    break;
                }

                // 拆成 UI 更新（按 key 定位行）与后台状态（缓存/done），避免跨闭包转移所有权。
                // 不能用 missed_dirs 的下标：阶段 1 已排序，且缓存命中行排在占位行之前。
                let mut patches: Vec<(String, ProjectInfo)> = Vec::new();
                let mut entries: Vec<(String, rutarget_core::TargetCacheEntry)> = Vec::new();
                let cleaning_snapshot = cleaning_keys.lock().ok().map(|g| g.clone());
                for (info, entry, key) in results.into_iter().flatten() {
                    if cleaning_snapshot.as_ref().is_some_and(|g| g.contains(&key)) {
                        continue;
                    }
                    patches.push((key.clone(), info));
                    entries.push((key, entry));
                }
                done_count += patches.len();
                this.update(cx, |this, cx| {
                    if generation != this.scan_generation {
                        return;
                    }
                    for (key, info) in patches {
                        if let Some(row) = this
                            .rows
                            .iter_mut()
                            .find(|r| project_key(&r.info.path) == key)
                        {
                            row.info = info;
                            row.source = DataState::Scanned;
                            row.live_size = None;
                        }
                    }
                    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                    p.done = done_count;
                    cx.notify();
                })
                .ok();
                for (key, entry) in entries {
                    updated_cache.insert(key, entry);
                }
                // 每批统计完就写盘：深度统计较慢，中途关闭程序也不丢失已完成的结果
                // Periodically persist cache (finalization also saves). This reduces IO overhead.
                batches_since_save += 1;
                let should_save = batches_since_save >= 5
                    || last_cache_save.elapsed() >= std::time::Duration::from_secs(10);
                if should_save {
                    batches_since_save = 0;
                    last_cache_save = std::time::Instant::now();
                    let cache_snapshot = updated_cache.clone();
                    this.update(cx, |this, cx| {
                        if let Some(store) = this.store.clone() {
                            rgpui::tokio::Tokio::spawn_result(cx, async move {
                                store.save_target_cache(&cache_snapshot).await?;
                                Ok(())
                            })
                            .detach();
                        }
                        if let Some(p) = &this.scan_progress
                            && let Ok(mut g) = p.lock()
                        {
                            g.current = None;
                            g.current_key = None;
                        }
                    })
                    .ok();
                } else if let Ok(mut p) = progress.lock() {
                    p.current = None;
                    p.current_key = None;
                }
            }

            // 收尾： solid 列表 -> 排序 -> 写历史与缓存
            this.update(cx, |this, cx| {
                if generation != this.scan_generation {
                    return;
                }
                if this.scan_cancel.is_cancelled() {
                    this.target_cache = updated_cache.clone();
                    this.scanning = false;
                    this.scan_pending = false;
                    this.set_scan_status("扫描已停止");
                    if let Some(store) = this.store.clone() {
                        let cache_to_save = this.target_cache.clone();
                        let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                            store.save_target_cache(&cache_to_save).await?;
                            Ok(())
                        });
                        task.detach();
                    }
                    cx.notify();
                    return;
                }
                this.sort_rows();
                this.target_cache = updated_cache;
                this.scanning = false;
                // 保留用户当前选中的项目；没有选中时才回落到第一行
                if this.detail_ix.is_none() {
                    this.detail_ix = this.rows.first().map(|_| 0);
                }
                this.reset_detail_scroll();
                this.ensure_detail_visible(cx);
                this.remember_roots(&scanned_roots);
                {
                    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                    p.phase = ScanPhase::Idle;
                }
                let total: u64 = this.rows.iter().map(|r| r.info.target_size).sum();
                let suffix = if missing_count > 0 {
                    format!("（忽略 {missing_count} 个不存在的目录）")
                } else {
                    String::new()
                };
                let reused = if cached_n > 0 {
                    format!("，其中 {cached_n} 项 target 未变化沿用上次结果")
                } else {
                    String::new()
                };
                this.scan_status = ScanStatusNote::default();
                // 清理进行中时不打断清理提示；扫描结果已在列表中体现。
                if this.clean_status.is_none() {
                    this.status = format!(
                        "扫描完成：{} 个项目，target 合计 {}{reused}{suffix}",
                        this.rows.len(),
                        format_size(total),
                    )
                    .into();
                }
                // 写入历史与缓存（tokio 后台执行，不阻塞界面）
                if let Some(store) = this.store.clone() {
                    let infos: Vec<ProjectInfo> =
                        this.rows.iter().map(|r| r.info.clone()).collect();
                    let cache_to_save = this.target_cache.clone();
                    let known_str = join_roots(&this.known_roots);
                    let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                        // 先落盘体积缓存：历史快照写失败不应该连带把缓存一起丢掉，
                        // 否则下次启动又会全部退化成「未刷新」。
                        store.save_target_cache(&cache_to_save).await?;
                        store.record_scan(&infos).await?;
                        store.set_setting("scan_root", &root_str).await?;
                        store.set_setting("known_roots", &known_str).await?;
                        Ok(())
                    });
                    cx.spawn(async move |this, cx| {
                        let result = task.await;
                        this.update(cx, |this, cx| {
                            match result {
                                Ok(()) => this.refresh_history(cx),
                                // 历史/缓存写入失败只记日志，不污染状态栏：
                                // 扫描结果本身有效，用户无需看到底层数据库错误。
                                Err(err) => eprintln!("写入扫描历史/缓存失败: {err}"),
                            }
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach();
                } else {
                    this.refresh_history(cx);
                }
                cx.notify();
                // 扫描期间新拖入/选择的根目录：本轮结束后补扫
                if std::mem::take(&mut this.scan_pending) {
                    this.start_scan(cx);
                }
            })
            .ok();
        }));
    }

    /// 停止当前扫描：请求后台遍历尽快退出，界面立即恢复可操作
    fn stop_scan(&mut self, cx: &mut Context<Self>) {
        if !self.scanning {
            return;
        }
        self.scan_cancel.cancel();
        // Bump generation so any in-flight scan task ignores stale completion.
        self.scan_generation = self.scan_generation.wrapping_add(1);
        self.scanning = false;
        self.scan_pending = false;
        if let Some(progress) = &self.scan_progress {
            let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
            p.phase = ScanPhase::Cancelled;
            p.current = None;
            p.current_key = None;
        }
        // 停止后不保留“扫描中”的实时大小，恢复显示上次的完整值
        for row in &mut self.rows {
            row.live_size = None;
        }
        self.set_scan_status("已停止扫描");
        cx.notify();
    }

    /// 异步刷新详情面板的大小历史缓存
    fn refresh_history(&mut self, cx: &mut Context<Self>) {
        self.history.clear();
        let Some((store, path)) = self.store.clone().zip(
            self.detail_ix
                .and_then(|ix| self.rows.get(ix))
                .map(|r| r.info.path.clone()),
        ) else {
            return;
        };
        let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
            let history = store.history(&path, HISTORY_LIMIT).await?;
            Ok((path, history))
        });
        self.history_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Ok((path, history)) = result {
                    // 详情仍指向同一项目时才应用，避免换行竞态
                    let current = this
                        .detail_ix
                        .and_then(|ix| this.rows.get(ix))
                        .map(|r| &r.info.path);
                    if current == Some(&path) {
                        this.history = history;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// 清空大小历史（确认后执行），完成后刷新详情
    fn start_clear_history(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            self.status = "历史数据库不可用".into();
            cx.notify();
            return;
        };
        let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
            store.clear_history().await?;
            Ok(())
        });
        self.history_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.history.clear();
                        this.status = "已清除扫描历史".into();
                        this.refresh_history(cx);
                    }
                    Err(err) => this.status = format!("清除历史失败: {err}").into(),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// 把定向重算结果写入历史快照，完成后刷新详情历史
    fn persist_snapshot(&mut self, infos: Vec<ProjectInfo>, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            self.refresh_history(cx);
            return;
        };
        let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
            store.record_scan(&infos).await?;
            Ok(())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Err(err) = result {
                    eprintln!("写入历史快照失败: {err}");
                }
                this.refresh_history(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 详情面板需要「文件数」：旧版本缓存里没有这个字段（读到 0），
    /// 打开详情时在后台补算一次，只遍历不计体积，不阻塞界面。
    fn ensure_file_count(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix) else {
            return;
        };
        if row.info.file_count > 0 || row.info.target_size == 0 || row.info.target_dirs.is_empty() {
            return;
        }
        let key = project_key(&row.info.path);
        if self.file_count_pending.as_deref() == Some(key.as_str()) {
            return;
        }
        let dirs = row.info.target_dirs.clone();
        self.file_count_pending = Some(key.clone());
        cx.spawn(async move |this, cx| {
            let count = cx
                .background_spawn(async move {
                    let cancel = CancelToken::default();
                    let mut total = 0u64;
                    for dir in &dirs {
                        let mut latest = None;
                        let (_, files) =
                            rutarget_core::fsutil::directory_stats_cancellable_with_progress(
                                dir,
                                &mut latest,
                                &cancel,
                                None,
                                None,
                            );
                        total += files;
                    }
                    total
                })
                .await;
            this.update(cx, |this, cx| {
                this.file_count_pending = None;
                if let Some(row) = this
                    .rows
                    .iter_mut()
                    .find(|r| project_key(&r.info.path) == key)
                {
                    row.info.file_count = count;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 用定向重算结果原地更新对应行（保持排序与选中），并记录快照
    fn apply_infos(&mut self, infos: Vec<ProjectInfo>, cx: &mut Context<Self>) {
        let mut updated = Vec::with_capacity(infos.len());
        for info in infos {
            if let Some(row) = self
                .rows
                .iter_mut()
                .find(|r| project_key(&r.info.path) == project_key(&info.path))
            {
                row.info = info.clone();
                row.source = DataState::Scanned;
                row.live_size = None;
            }
            updated.push(info);
        }
        // 重算后的新体积同步进体积缓存：否则下次启动指纹不匹配，又要全量重扫。
        // 存储层按条目合并，扫描并发写入时也不会互相覆盖。
        let scanner = Scanner::new();
        let mut cache_entries = TargetCache::new();
        for info in &updated {
            if let Some(entry) = scanner.cache_entry(info) {
                cache_entries.insert(project_key(&info.path), entry);
            }
        }
        if !cache_entries.is_empty() {
            for (key, entry) in &cache_entries {
                self.target_cache.insert(key.clone(), entry.clone());
            }
            if let Some(store) = self.store.clone() {
                let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                    store.save_target_cache(&cache_entries).await?;
                    Ok(())
                });
                task.detach();
            }
        }
        self.sort_rows();
        self.persist_snapshot(updated, cx);
        cx.notify();
    }

    /// 设置扫描提示：有清理任务时作为次要信息附加，不抢占清理状态。
    fn set_scan_status(&mut self, text: impl Into<SharedString>) {
        self.scan_status.detail = Some(text.into());
        self.refresh_status();
    }

    /// 根据「清理进度优先，扫描次要」的统一规则刷新状态栏。
    fn refresh_status(&mut self) {
        self.status =
            status_from_parts(self.clean_status.as_ref(), self.scan_status.detail.as_ref());
    }

    /// 清理单个项目
    fn start_clean(&mut self, ix: usize, level: CleanLevel, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix) else {
            return;
        };
        let path = row.info.path.clone();
        self.start_clean_queue(vec![path], level, cx);
    }

    /// 批量清理勾选项目：按列表顺序逐个清理，状态依次为「等待清理 → 清理中 → 已清理」。
    ///
    /// 逐个做而不是一次性并发删：一是让用户看到明确的进度（第 n/N 个、当前项目名、
    /// 已释放空间），二是避免多个超大 target 同时删把磁盘压满。扫描中也可清理，
    /// 扫描会跳过正在清理/排队的项目，避免竞争。
    fn start_clean_selected(&mut self, level: CleanLevel, cx: &mut Context<Self>) {
        let targets: Vec<PathBuf> = self
            .rows
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.info.path.clone())
            .collect();
        if targets.is_empty() {
            self.status = "请先勾选要清理的项目".into();
            cx.notify();
            return;
        }
        self.start_clean_queue(targets, level, cx);
    }

    /// 清理队列：逐个项目删除，边删边把「已释放 / 预计」写回界面驱动进度条。
    fn start_clean_queue(
        &mut self,
        targets: Vec<PathBuf>,
        level: CleanLevel,
        cx: &mut Context<Self>,
    ) {
        // 已在清理时不再启动第二轮：新旧任务会争用同一份进度/状态，收尾还会互相覆盖
        if self.clean_progress.is_some() {
            self.status = "正在清理，请先取消或等待完成".into();
            cx.notify();
            return;
        }
        let total = targets.len();
        if total == 0 {
            return;
        }
        let keys: Vec<String> = targets.iter().map(|p| project_key(p)).collect();
        // 记住各行原始状态：取消时把尚未开始的项目恢复回去，不留「等待清理」残影
        let original_sources: Vec<DataState> = keys
            .iter()
            .map(|key| {
                self.rows
                    .iter()
                    .find(|r| project_key(&r.info.path) == *key)
                    .map(|r| r.source)
                    .unwrap_or(DataState::Scanned)
            })
            .collect();
        // 进度分母：按级别取本次实际要删除的部分。用整个 target 会让
        // incremental/debug/release 级别永远到不了 100%。
        // 文件数只有「全部」级别有准确总数，其余级别退回字节进度。
        let expected: Vec<u64> = targets
            .iter()
            .map(|p| {
                self.rows
                    .iter()
                    .find(|r| project_key(&r.info.path) == project_key(p))
                    .map(|r| expected_clean_bytes(&r.info, level))
                    .unwrap_or(0)
            })
            .collect();
        let expected_files: Vec<u64> = targets
            .iter()
            .map(|p| {
                if level != CleanLevel::All {
                    return 0;
                }
                self.rows
                    .iter()
                    .find(|r| project_key(&r.info.path) == project_key(p))
                    .map(|r| r.info.file_count)
                    .unwrap_or(0)
            })
            .collect();
        if let Ok(mut g) = self.scan_cleaning_keys.lock() {
            for k in &keys {
                g.insert(k.clone());
            }
        }
        // 第一个项目立即「清理中」，其余保持「等待清理」，让队列一目了然
        for (ix, key) in keys.iter().enumerate() {
            for row in &mut self.rows {
                if project_key(&row.info.path) == *key {
                    row.source = if ix == 0 {
                        DataState::Cleaning
                    } else {
                        DataState::Queued
                    };
                    // 清掉扫描残留的实时值，避免与清理状态并存
                    row.live_size = None;
                }
            }
        }
        let first_name = project_name(&targets[0]);
        self.clean_status = Some(if total == 1 {
            format!("正在清理 {first_name}（{}）…", level.label()).into()
        } else {
            format!("正在清理 1/{total}：{first_name}（{}）…", level.label()).into()
        });
        self.refresh_status();
        self.clean_progress = Some(CleanProgress {
            index: 1,
            total,
            name: first_name,
            key: keys[0].clone(),
            freed: 0,
            expected: expected[0],
            files: 0,
            files_total: expected_files[0],
            level,
            started: std::time::Instant::now(),
        });
        cx.notify();
        // 每轮清理复用同一个令牌：开始前重置，按钮点击后由删除热点检查并退出
        self.clean_cancel.reset();
        let cancel = self.clean_cancel.clone();
        let cleaning_keys = self.scan_cleaning_keys.clone();
        // 上一个清理任务不要 drop（drop 会取消它）：取消会跳过收尾逻辑，
        // 清理标记残留、行会永远停在「清理中」。
        if let Some(prev) = self.clean_task.take() {
            prev.detach();
        }
        self.clean_task = Some(cx.spawn(async move |this, cx| {
            let mut freed_total = 0u64;
            let mut failures: Vec<rutarget_cleaner::CleanFailure> = Vec::new();
            let mut done = 0usize;
            let mut cancelled = false;
            for (ix, path) in targets.iter().enumerate() {
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                let key = keys[ix].clone();
                let name = project_name(path);
                let expect = expected[ix];
                let expect_files = expected_files[ix];
                // 进入本项：标记「清理中」，状态栏显示第几个以及当前项目
                {
                    let key = key.clone();
                    let name = name.clone();
                    this.update(cx, |this, cx| {
                        for row in &mut this.rows {
                            if project_key(&row.info.path) == key {
                                row.source = DataState::Cleaning;
                            }
                        }
                        this.clean_progress = Some(CleanProgress {
                            index: ix + 1,
                            total,
                            name: name.clone(),
                            key: key.clone(),
                            freed: 0,
                            expected: expect,
                            files: 0,
                            files_total: expect_files,
                            level,
                            started: std::time::Instant::now(),
                        });
                        this.clean_status = Some(
                            this.clean_progress
                                .as_ref()
                                .map(|p| clean_status_text(p, freed_total))
                                .unwrap_or_default()
                                .into(),
                        );
                        this.refresh_status();
                        cx.notify();
                    })
                    .ok();
                }
                // 后台删，前台每 120ms 读一次累计字节/文件数刷新进度条
                let live = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let live_files = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let live_bg = live.clone();
                let live_files_bg = live_files.clone();
                let finished_bg = finished.clone();
                let clean_path = path.clone();
                let scan_path = path.clone();
                let cancel_bg = cancel.clone();
                let bg = cx.background_spawn(async move {
                    let result = clean_detailed_cancellable(
                        &clean_path,
                        level,
                        &mut |delta, delta_files| {
                            live_bg.fetch_add(delta, std::sync::atomic::Ordering::Relaxed);
                            live_files_bg
                                .fetch_add(delta_files, std::sync::atomic::Ordering::Relaxed);
                        },
                        &cancel_bg,
                    );
                    // 删除结束就放行轮询，之后的重新统计体积单独提示，
                    // 免得大 target 被清成空目录后还要再走一遍时看起来像卡住
                    finished_bg.store(true, std::sync::atomic::Ordering::Release);
                    let infos = Scanner::new().scan_projects(std::slice::from_ref(&scan_path));
                    (result, infos)
                });
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(120))
                        .await;
                    let freed = live.load(std::sync::atomic::Ordering::Relaxed);
                    let files = live_files.load(std::sync::atomic::Ordering::Relaxed);
                    let last = finished.load(std::sync::atomic::Ordering::Acquire);
                    let cancel_ui = cancel.clone();
                    this.update(cx, |this, cx| {
                        let text = if let Some(p) = &mut this.clean_progress {
                            p.freed = freed;
                            p.files = files;
                            clean_status_text(p, freed_total)
                        } else {
                            clean_status_text(
                                &CleanProgress {
                                    index: ix + 1,
                                    total,
                                    name: name.clone(),
                                    key: key.clone(),
                                    freed,
                                    expected: expect,
                                    files,
                                    files_total: expect_files,
                                    level,
                                    started: std::time::Instant::now(),
                                },
                                freed_total,
                            )
                        };
                        // 取消后不再让轮询文案盖掉「正在取消清理…」
                        this.clean_status = Some(if cancel_ui.is_cancelled() {
                            "正在取消清理…".into()
                        } else {
                            text.into()
                        });
                        this.refresh_status();
                        cx.notify();
                    })
                    .ok();
                    if last {
                        break;
                    }
                }
                // 换进度条状态：删除完了，接下来是重新统计体积（取消则跳过）
                if !cancel.is_cancelled() {
                    let name = name.clone();
                    this.update(cx, |this, cx| {
                        this.clean_status =
                            Some(format!("已删除 {name} 的 target，正在重新统计体积…").into());
                        this.refresh_status();
                        cx.notify();
                    })
                    .ok();
                }
                let (result, infos) = bg.await;
                let (freed, failure_list, failed) = match &result {
                    Ok(outcome) => (outcome.freed, outcome.failures.clone(), None),
                    Err(err) => (0, Vec::new(), Some(err.to_string())),
                };
                // 取消可能发生在拆块/删除途中，也可能用户按键时还没轮到这一项
                let cancelled_now = result
                    .as_ref()
                    .map(|outcome| outcome.cancelled)
                    .unwrap_or(false)
                    || cancel.is_cancelled();
                if let Ok(mut g) = cleaning_keys.lock() {
                    g.remove(&key);
                }
                freed_total += freed;
                failures.extend(failure_list);
                if cancelled_now {
                    cancelled = true;
                } else {
                    done = ix + 1;
                }
                {
                    let key = key.clone();
                    let name = name.clone();
                    let failed = failed.clone();
                    let keys = keys.clone();
                    let original_sources = original_sources.clone();
                    let cleaning_keys = cleaning_keys.clone();
                    this.update(cx, |this, cx| {
                        // 重新统计该项目的体积（清理后通常为 0）
                        this.apply_infos(infos, cx);
                        if let Some(row) = this
                            .rows
                            .iter_mut()
                            .find(|r| project_key(&r.info.path) == key)
                        {
                            // 取消后只删了一部分，统一标成「最新」；原始状态已不可信
                            row.source = if cancelled_now || failed.is_some() {
                                DataState::Scanned
                            } else {
                                DataState::Cleaned
                            };
                            row.live_size = None;
                            // 完成后取消勾选避免误操作；取消则保留勾选，方便重试
                            if !cancelled_now {
                                row.selected = false;
                            }
                        }
                        if cancelled_now {
                            // 尚未开始的项目恢复原状态并放行扫描，不留「等待清理」残影
                            for (j, rest_key) in keys.iter().enumerate().skip(ix + 1) {
                                for row in &mut this.rows {
                                    if project_key(&row.info.path) == *rest_key {
                                        row.source = original_sources[j];
                                        row.live_size = None;
                                    }
                                }
                                if let Ok(mut g) = cleaning_keys.lock() {
                                    g.remove(rest_key);
                                }
                            }
                            this.clean_status = Some("正在取消清理…".into());
                            this.refresh_status();
                            cx.notify();
                            return;
                        }
                        let mut text = if total == 1 {
                            format!(
                                "已清理 {name} · 释放 {}（{}）",
                                format_size(freed),
                                level.label()
                            )
                        } else {
                            format!(
                                "已清理 {done}/{total}：{name} · 释放 {}（累计 {}）",
                                format_size(freed),
                                format_size(freed_total)
                            )
                        };
                        if let Some(err) = &failed {
                            text.push_str(&format!(" ⚠ 清理失败：{err}"));
                        }
                        this.clean_status = Some(text.into());
                        this.refresh_status();
                        cx.notify();
                    })
                    .ok();
                }
                if cancelled_now {
                    break;
                }
            }
            // 收尾：清掉进度条并汇总本次释放量与失败诊断；取消用单独文案，
            // 强调这是主动中止而非完成，且已释放的空间不会回滚
            this.update(cx, |this, cx| {
                this.clean_progress = None;
                let mut text = if cancelled {
                    if total == 1 {
                        format!(
                            "已取消清理 · 已释放 {}（{}，已中断项统计已刷新）",
                            format_size(freed_total),
                            level.label()
                        )
                    } else {
                        format!(
                            "已取消清理 {done}/{total} 个项目 · 已释放 {}（{}，已中断项统计已刷新）",
                            format_size(freed_total),
                            level.label()
                        )
                    }
                } else if total == 1 {
                    format!(
                        "清理完成 · 共释放 {}（{}）",
                        format_size(freed_total),
                        level.label()
                    )
                } else {
                    format!(
                        "清理完成 {done}/{total} 个项目 · 共释放 {}（{}）",
                        format_size(freed_total),
                        level.label()
                    )
                };
                text.push_str(&format_clean_failures(&failures));
                if cancelled {
                    // 兜底：取消发生在任务刚启动、一项都还没处理时，上面的逐项收尾
                    // 不会运行。只恢复仍停在清理态的行，避免覆盖已写入的新统计值。
                    for (j, key) in keys.iter().enumerate() {
                        for row in &mut this.rows {
                            if project_key(&row.info.path) == *key
                                && matches!(row.source, DataState::Cleaning | DataState::Queued)
                            {
                                row.source = original_sources[j];
                                row.live_size = None;
                            }
                        }
                    }
                    if let Ok(mut g) = cleaning_keys.lock() {
                        for key in &keys {
                            g.remove(key);
                        }
                    }
                }
                this.clean_status = None;
                this.status = text.into();
                cx.notify();
            })
            .ok();
        }));
    }

    /// 取消当前清理：请求后台尽快停止，已删除的部分不会回滚。
    ///
    /// 真正的收尾（恢复行状态、清掉进度条与汇总文案）由清理任务检测到令牌后完成，
    /// 这里只做即时反馈，避免用户点了按钮却看不到任何变化。
    fn cancel_clean(&mut self, cx: &mut Context<Self>) {
        if self.clean_progress.is_none() {
            return;
        }
        self.clean_cancel.cancel();
        self.clean_status = Some("正在取消清理…".into());
        self.refresh_status();
        cx.notify();
    }

    fn toggle_selected(&mut self, ix: usize, on: bool, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get_mut(ix) {
            row.selected = on;
        }
        cx.notify();
    }

    /// 勾选/取消勾选给定行（当前页签可见行）
    fn toggle_rows(&mut self, visible: &[usize], on: bool, cx: &mut Context<Self>) {
        for &ix in visible {
            if let Some(row) = self.rows.get_mut(ix) {
                row.selected = on;
            }
        }
        cx.notify();
    }

    /// 按当前排序方式重排项目行，并保持详情选中项不变
    fn sort_rows(&mut self) {
        let detail_path = self
            .detail_ix
            .and_then(|ix| self.rows.get(ix))
            .map(|row| row.info.path.clone());
        let desc = self.sort_desc;
        match self.sort {
            SortMode::Size => self.rows.sort_by(|a, b| {
                let ord = a.info.target_size.cmp(&b.info.target_size);
                if desc { ord.reverse() } else { ord }
            }),
            SortMode::Name => self.rows.sort_by(|a, b| {
                let ord = a.info.name.to_lowercase().cmp(&b.info.name.to_lowercase());
                if desc { ord.reverse() } else { ord }
            }),
            SortMode::LastBuild => self.rows.sort_by(|a, b| {
                let ord = a.info.last_build.cmp(&b.info.last_build);
                if desc { ord.reverse() } else { ord }
            }),
            SortMode::Path => self.rows.sort_by(|a, b| {
                let ord = a
                    .info
                    .path
                    .to_string_lossy()
                    .cmp(&b.info.path.to_string_lossy());
                if desc { ord.reverse() } else { ord }
            }),
        }
        self.detail_ix = detail_path.and_then(|path| {
            let key = project_key(&path);
            self.rows
                .iter()
                .position(|row| project_key(&row.info.path) == key)
        });
    }

    /// 点击表头：同列切换升/降序，换列使用该列的默认方向
    fn click_sort(&mut self, mode: SortMode, cx: &mut Context<Self>) {
        let desc = if self.sort == mode {
            !self.sort_desc
        } else {
            mode.default_desc()
        };
        self.set_sort(mode, desc, cx);
    }

    /// 切换排序方式并持久化
    fn set_sort(&mut self, mode: SortMode, desc: bool, cx: &mut Context<Self>) {
        self.sort = mode;
        self.sort_desc = desc;
        self.sort_rows();
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        if let Some(store) = self.store.clone() {
            let key = mode.key(desc);
            let task = rgpui::tokio::Tokio::spawn_result(cx, async move {
                store.set_setting("sort", &key).await?;
                Ok(())
            });
            let task = cx.spawn(async move |_, _| {
                if let Err(err) = task.await {
                    eprintln!("保存排序方式失败: {err}");
                }
            });
            self.keep_settings_task("sort", task);
        }
        cx.notify();
    }

    /// 当前页签的可见行号：0 = 全部，>=1 = 对应根目录下的项目
    fn visible_indices(&self) -> Vec<usize> {
        if self.tab >= 1 {
            let root_ix = self.tab - 1;
            (0..self.rows.len())
                .filter(|&ix| self.root_of(&self.rows[ix].info.path) == Some(root_ix))
                .collect()
        } else {
            (0..self.rows.len()).collect()
        }
    }

    /// 详情面板跟随页签：选中行不在可见范围内时切到第一项（无可见项则清空）
    fn ensure_detail_visible(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_indices();
        if !self.detail_ix.is_some_and(|ix| visible.contains(&ix)) {
            self.detail_ix = visible.first().copied();
            self.reset_detail_scroll();
            self.refresh_history(cx);
        }
    }

    /// 详情滚动回顶部（切换项目或页签时避免停留在旧位置）
    fn reset_detail_scroll(&self) {
        self.detail_scroll
            .request_offset(Point::new(px(0.), px(0.)));
    }

    /// 切换页签并同步详情面板
    fn set_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tab == ix {
            return;
        }
        self.tab = ix;
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.ensure_detail_visible(cx);
        self.reset_detail_scroll();
        cx.notify();
    }

    fn toggle_fold_breakdown(&mut self) {
        self.fold_breakdown = !self.fold_breakdown;
    }

    fn toggle_fold_clean(&mut self) {
        self.fold_clean = !self.fold_clean;
    }

    fn toggle_fold_history(&mut self) {
        self.fold_history = !self.fold_history;
    }

    /// 详情分区标题行：点击展开/折叠
    fn section_header(
        &self,
        id: &'static str,
        title: &'static str,
        folded: bool,
        toggle: fn(&mut RutargetApp),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(this);
                cx.notify();
            }))
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child(SharedString::from(title)),
            )
            .child(
                Icon::new(if folded {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .small()
                .text_color(hsla(0., 0., 0.45, 1.)),
            )
    }

    /// 生成清理操作按钮，点击弹出确认对话框
    fn clean_button(
        &self,
        id: &'static str,
        ix: usize,
        level: CleanLevel,
        label: &'static str,
        danger: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let name = SharedString::from(
            self.rows
                .get(ix)
                .map(|row| row.info.name.clone())
                .unwrap_or_default(),
        );
        let button = Button::new((id, ix))
            .small()
            .label(label)
            .disabled(self.clean_progress.is_some());
        let button = if danger {
            button.danger()
        } else {
            button.outline()
        };
        button.on_click({
            let this = cx.entity().downgrade();
            move |_, window, cx| {
                open_clean_dialog(this.clone(), name.clone(), ix, level, danger, window, cx);
            }
        })
    }

    /// 工具栏：添加文件夹 + 扫描 + 批量清理（根目录列表见页签栏）
    fn render_toolbar(
        &self,
        selected_count: usize,
        selected_total: u64,
        cx: &mut Context<Self>,
    ) -> Div {
        let dim = hsla(0., 0., 0.45, 1.);
        // 扫描中的简短进度标签（点击可展开详情）
        let scan_label: SharedString = self
            .scan_progress
            .as_ref()
            .map(|handle| {
                let p = handle.lock().unwrap_or_else(|e| e.into_inner());
                match p.phase {
                    ScanPhase::Discovering => {
                        format!("正在发现项目 {} 个…（点击查看）", p.discovered).into()
                    }
                    ScanPhase::Analyzing => format!(
                        "正在统计 {}/{}（点击查看详情）",
                        p.done,
                        p.pending.max(p.done)
                    )
                    .into(),
                    _ => "正在扫描…（点击查看）".into(),
                }
            })
            .unwrap_or_else(|| "正在扫描…（点击查看）".into());
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(8.))
            .bg(rgb(0xffffff))
            .border_b_1()
            .border_color(rgb(0xd9d9de))
            .child(
                Button::new("pick-roots")
                    .outline()
                    .small()
                    .label("添加文件夹…")
                    .icon(IconName::FolderOpen)
                    .on_click(cx.listener(|this, _, window, cx| this.pick_roots(window, cx))),
            )
            .child(
                Button::new("scan")
                    .primary()
                    .small()
                    .label("扫描")
                    .icon(IconName::Search)
                    .disabled(self.scanning)
                    .on_click(cx.listener(|this, _, _, cx| this.start_scan(cx))),
            )
            .when(self.scanning, |this| {
                let detail_progress = self.scan_progress.clone();
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(Spinner::new().with_size(px(14.)))
                        .child(
                            // 点击"正在统计…"展开 Popover，查看阶段/进度/当前项目/耗时
                            Popover::new("scan-progress-detail")
                                .anchor(Anchor::TopLeft)
                                .trigger(
                                    Button::new("scan-progress-trigger")
                                        .ghost()
                                        .small()
                                        .label(scan_label.clone())
                                        .icon(IconName::Info),
                                )
                                .content({
                                    let handle = detail_progress.clone();
                                    move |_, _, _| match &handle {
                                        Some(h) => scan_detail_panel(h),
                                        None => div().into_any_element(),
                                    }
                                }),
                        )
                        .child(
                            Button::new("stop-scan")
                                .outline()
                                .small()
                                .label("停止")
                                .icon(IconName::CircleX)
                                .on_click(cx.listener(|this, _, _, cx| this.stop_scan(cx))),
                        ),
                )
            })
            .child(div().flex_grow_1())
            .child(
                div()
                    .text_sm()
                    .text_color(dim)
                    .child(SharedString::from(format!(
                        "已选 {selected_count} 项 · {}",
                        format_size(selected_total)
                    ))),
            )
            .child({
                let clean_this = cx.entity().downgrade();
                Button::new("clean-selected")
                    .danger()
                    .small()
                    .label("清理选中")
                    .icon(IconName::Delete)
                    .disabled(selected_count == 0 || self.clean_progress.is_some())
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu;
                        for (label, level, danger) in [
                            ("清理 incremental", CleanLevel::Incremental, false),
                            ("清理 debug", CleanLevel::Debug, false),
                            ("清理 release", CleanLevel::Release, false),
                            ("清理全部", CleanLevel::All, true),
                            ("官方 cargo clean（等待锁）", CleanLevel::CargoAll, true),
                        ] {
                            let this = clean_this.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .icon(IconName::Delete)
                                    .danger(danger)
                                    .on_click(move |_, window, cx| {
                                        let this = this.clone();
                                        open_batch_clean_dialog(
                                            this,
                                            selected_count,
                                            level,
                                            danger,
                                            window,
                                            cx,
                                        );
                                    }),
                            );
                        }
                        menu
                    })
            })
            // 清理中在工具栏右侧、清理按钮旁显示「取消清理」
            .when(self.clean_progress.is_some(), |this| {
                this.child(
                    Button::new("cancel-clean")
                        .outline()
                        .small()
                        .label("取消清理")
                        .icon(IconName::CircleX)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_clean(cx))),
                )
            })
    }

    /// 页签栏：项目列表 / 每个根目录一个文件夹页签
    ///
    /// 自绘而非用框架 TabBar：未激活页签之间需要可见的竖线分隔，
    /// 而 TabBar 默认变体的分隔边框颜色是透明的。
    /// 文件夹页签可拖动排序；页签过多时横向滚动（滚轮 + 底部滚动条）。
    fn render_tabs(&self, cx: &mut Context<Self>) -> Div {
        let mut entries: Vec<(String, usize)> = vec![("项目列表".to_string(), 0)];
        for (ix, root) in self.roots.iter().enumerate() {
            let label = root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.display().to_string());
            entries.push((label, ix + 1));
        }

        let active = self.tab;
        let mut row = div().flex().items_center().h(px(36.));
        for (pos, (label, ix)) in entries.into_iter().enumerate() {
            if pos > 0 {
                row = row.child(div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(rgb(0xd9d9de)));
            }
            let selected = active == ix;
            let mut tab = div()
                .id(("tab", ix))
                .h(px(36.))
                .flex()
                .items_center()
                .flex_shrink_0()
                .px(px(14.))
                .text_sm()
                .border_b_2()
                .border_color(if selected {
                    rgb(0x2f6fed)
                } else {
                    rgb(0xffffff)
                })
                .text_color(if selected {
                    rgb(0x2f6fed)
                } else {
                    rgb(0x666666)
                })
                .when(!selected, |this| {
                    this.hover(|style| style.bg(rgb(0xf0f4fd)))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_tab(ix, cx)));

            let mut tab_content = div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(SharedString::from(label.clone()));
            if ix >= 1 {
                let root_ix = ix - 1;
                let preview = SharedString::from(label.clone());
                let remove_path = self.roots.get(root_ix).cloned();
                tab = tab
                    .on_drag(TabDrag { from: root_ix }, move |_, _, _, cx| {
                        cx.new(|_| TabDragPreview {
                            label: preview.clone(),
                        })
                    })
                    .drag_over::<TabDrag>(|style, _, _, _| {
                        style
                            .border_l(px(2.))
                            .border_color(rgb(0x2f6fed))
                            .bg(rgb(0xeef4ff))
                    })
                    .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
                        this.reorder_root(drag.from, root_ix, cx);
                    }));

                if let Some(remove_path) = remove_path {
                    tab_content = tab_content.child(
                        div()
                            .id(("tab-close", ix))
                            .ml(px(2.))
                            .px(px(4.))
                            .rounded(px(4.))
                            .text_xs()
                            .text_color(rgb(0x999999))
                            .hover(|s| s.bg(rgb(0xfbe9e9)).text_color(rgb(0xd13438)))
                            .child("×")
                            .on_click(cx.listener(move |_this, _, window, cx| {
                                cx.stop_propagation();
                                let weak = cx.entity().downgrade();
                                open_remove_root_dialog(weak, remove_path.clone(), window, cx);
                            })),
                    );
                }
            }
            row = row.child(tab.child(tab_content));
        }
        div()
            .px(px(12.))
            .bg(rgb(0xffffff))
            .border_b_1()
            .border_color(rgb(0xd9d9de))
            .child(
                div()
                    .id("tab-scroll")
                    .relative()
                    .h(px(36.))
                    .flex()
                    .items_center()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .child(row)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(6.))
                            .child(
                                Scrollbar::new(&self.tab_scroll)
                                    .id("tab-scrollbar")
                                    .axis(ScrollbarAxis::Horizontal)
                                    .scrollbar_show(ScrollbarShow::Scrolling),
                            ),
                    ),
            )
    }

    /// 拖动页签调整根目录顺序（同步当前页签与持久化顺序）
    fn reorder_root(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from == to || from >= self.roots.len() || to >= self.roots.len() {
            return;
        }
        // 记录当前激活的根目录路径，重排后重新定位页签
        let active_path = self
            .tab
            .checked_sub(1)
            .and_then(|ix| self.roots.get(ix))
            .cloned();
        let root = self.roots.remove(from);
        self.roots.insert(to, root);
        self.tab = active_path
            .and_then(|path| self.roots.iter().position(|root| *root == path))
            .map_or(self.tab, |pos| pos + 1);
        let roots = self.roots.clone();
        self.remember_roots(&roots);
        self.persist_known_roots(cx);
        cx.notify();
    }

    /// 扫描中的呼吸进度线（rgpui 循环动画，空闲时占位 2px 防止列表跳动）
    fn render_scan_indicator(&self) -> AnyElement {
        if !self.scanning {
            return div().h(px(2.)).w_full().into_any_element();
        }
        div()
            .h(px(3.))
            .w_full()
            .bg(rgb(0xdbe8ff))
            .with_animation(
                "scan-pulse",
                Animation::new(Duration::from_millis(900)).repeat_synced(),
                |el, delta| {
                    let pulse = 0.15 + 0.85 * (1.0 - (2.0 * delta - 1.0).abs());
                    el.bg(rgb(0x2f6fed)).opacity(pulse)
                },
            )
            .into_any_element()
    }

    /// 可点击的表头：同列切换升降序，当前列显示方向箭头
    fn sort_header(
        &self,
        id: &'static str,
        label: &'static str,
        mode: SortMode,
        width: Option<f32>,
        right_align: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.sort == mode;
        let color = if active {
            rgb(0x2f6fed).into()
        } else {
            hsla(0., 0., 0.45, 1.)
        };
        let mut cell = div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(2.))
            .cursor_pointer()
            .text_xs()
            .text_color(color)
            .hover(|style| style.text_color(rgb(0x2f6fed)))
            .on_click(cx.listener(move |this, _, _, cx| this.click_sort(mode, cx)))
            .child(SharedString::from(label));
        if let Some(width) = width {
            cell = cell.w(px(width));
        }
        if right_align {
            cell = cell.justify_end();
        }
        if active {
            cell = cell.child(
                Icon::new(if self.sort_desc {
                    IconName::ArrowDown
                } else {
                    IconName::ArrowUp
                })
                .small(),
            );
        }
        cell
    }

    /// 左侧列表：表头 + 虚拟化项目行
    fn render_project_list(&self, cx: &mut Context<Self>) -> Div {
        let visible = self.visible_indices();
        let all_selected = !visible.is_empty() && visible.iter().all(|&ix| self.rows[ix].selected);
        let columns = self.columns;
        let visible_for_header = visible.clone();

        let dim = hsla(0., 0., 0.45, 1.);
        let header =
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(10.))
                .py(px(6.))
                .bg(rgb(0xf3f4f8))
                .border_b_1()
                .border_color(rgb(0xd9d9de))
                .child(Checkbox::new("select-all").checked(all_selected).on_change(
                    cx.listener_value(move |this, on: bool, _, cx| {
                        this.toggle_rows(&visible_for_header, on, cx);
                    }),
                ))
                .child(
                    self.sort_header("sort-name", "项目", SortMode::Name, None, false, cx)
                        .flex_grow_1(),
                )
                .when(columns.path, |this| {
                    this.child(self.sort_header(
                        "sort-path",
                        "所在目录",
                        SortMode::Path,
                        Some(220.),
                        false,
                        cx,
                    ))
                })
                .when(columns.size, |this| {
                    this.child(self.sort_header(
                        "sort-size",
                        "Target",
                        SortMode::Size,
                        Some(96.),
                        true,
                        cx,
                    ))
                })
                .when(columns.last_build, |this| {
                    this.child(self.sort_header(
                        "sort-last",
                        "最后构建",
                        SortMode::LastBuild,
                        Some(120.),
                        false,
                        cx,
                    ))
                })
                // 数据状态：本次 / 未变 / 刷新中 / 未刷新 / 未构建，悬停单元格看解释
                .child(
                    div()
                        .w(px(64.))
                        .text_xs()
                        .text_color(hsla(0., 0., 0.45, 1.))
                        .child(SharedString::from("状态")),
                );

        let list = if visible.is_empty() {
            div()
                .flex_grow_1()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(10.))
                        .when(self.scanning, |this| {
                            this.child(
                                Spinner::new()
                                    .with_size(px(28.))
                                    .color(rgb(0x2f6fed).into()),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(6.))
                                .child(div().text_sm().text_color(hsla(0., 0., 0.55, 1.)).child(
                                    SharedString::from(if self.scanning {
                                        "正在扫描项目，请稍候…"
                                    } else if self.rows.is_empty() {
                                        "暂无项目"
                                    } else {
                                        "没有符合当前筛选的项目。"
                                    }),
                                ))
                                .when(!self.scanning && self.rows.is_empty(), |this| {
                                    this.child(div().text_xs().text_color(rgb(0x888888)).child(
                                        "点击顶部“添加扫描目录”，或直接将文件夹拖拽到窗口中",
                                    ))
                                    .child(
                                        div()
                                            .mt(px(4.))
                                            .px(px(12.))
                                            .py(px(8.))
                                            .rounded(px(8.))
                                            .border_1()
                                            .border_color(rgb(0xd9d9de))
                                            .bg(rgb(0xfafafa))
                                            .text_xs()
                                            .text_color(rgb(0x666666))
                                            .child("提示：支持拖拽文件夹添加扫描目录"),
                                    )
                                }),
                        ),
                )
        } else {
            let visible_in = visible.clone();
            div()
                .flex_grow_1()
                .relative()
                .child(
                    uniform_list(
                        "project-list",
                        visible.len(),
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            let mut items = Vec::new();
                            for pos in range {
                                let Some(ix) = visible_in.get(pos).copied() else {
                                    continue;
                                };
                                let Some(row) = this.rows.get(ix) else {
                                    continue;
                                };
                                let selected = row.selected;
                                let name = row.info.name.clone();
                                let path = row.info.path.clone();
                                let target_dirs = row.info.target_dirs.clone();
                                let source = row.source;
                                // 扫描中的行显示实时已遍历大小，数字持续增长。
                                // 正在清理/已清理的行不显示实时值：清理时目录在删，
                                // 实时字节数已无意义，而且状态列会与「清理中」冲突。
                                let live_size = row
                                    .live_size
                                    .filter(|_| this.scanning && !source.is_cleaning());
                                let size_text =
                                    format_size(live_size.unwrap_or(row.info.target_size));
                                let last_text = row
                                    .info
                                    .last_build
                                    .map(format_relative_time)
                                    .unwrap_or_else(|| "—".to_string());
                                let dir_text = path
                                    .parent()
                                    .map(|p| p.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                // 列宽 220px（约 36 列 ASCII），过长保留尾部目录名，悬停显示完整路径
                                let dir_short = shorten_path_tail(&dir_text, 36);
                                let item = div()
                                    .id(("row", ix))
                                    .w_full()
                                    .h(px(29.))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .px(px(10.))
                                    .py(px(6.))
                                    .border_b_1()
                                    .border_color(rgb(0xeff0f4))
                                    .when(selected, |this| this.bg(rgb(0xe8f0fe)))
                                    .hover(|style| style.bg(rgb(0xf0f4fd)))
                                    .child(Checkbox::new(("sel", ix)).checked(selected).on_change(
                                        cx.listener_value(move |this, on: bool, _, cx| {
                                            this.toggle_selected(ix, on, cx)
                                        }),
                                    ))
                                    .child(
                                        div()
                                            .flex_grow_1()
                                            .text_sm()
                                            .child(SharedString::from(name.clone())),
                                    )
                                    .when(columns.path, |this| {
                                        this.child(
                                            div()
                                                .w(px(220.))
                                                .text_xs()
                                                .text_color(dim)
                                                .truncate()
                                                .child(SharedString::from(dir_short)),
                                        )
                                    })
                                    .when(columns.size, |this| {
                                        this.child(
                                            div()
                                                .w(px(96.))
                                                .text_sm()
                                                .text_right()
                                                .child(SharedString::from(size_text)),
                                        )
                                    })
                                    .when(columns.last_build, |this| {
                                        this.child(
                                            div()
                                                .w(px(120.))
                                                .text_xs()
                                                .text_color(dim)
                                                .child(SharedString::from(last_text)),
                                        )
                                    })
                                    .child({
                                        // 清理状态优先：正在清理/已清理时不再显示「统计中」，
                                        // 否则图标与文字会对不上。
                                        let live = row.live_size.is_some()
                                            && this.scanning
                                            && !source.is_cleaning();
                                        let (base_label, base_hint) =
                                            source.display(this.scanning, live);
                                        // 正在清理的项目把百分比直接显示在状态列，
                                        // 状态栏只保留一条主提示，两边不再抢同一块文字。
                                        let row_key = project_key(&row.info.path);
                                        let active_clean = if source == DataState::Cleaning {
                                            this.clean_progress
                                                .as_ref()
                                                .filter(|p| p.key == row_key)
                                        } else {
                                            None
                                        };
                                        let (label, hint) = match active_clean {
                                            Some(p) => match p.ratio() {
                                                Some(ratio) => (
                                                    format!("{:.0}%", (ratio * 100.).round()),
                                                    format!(
                                                        "{base_hint} · {}/{} · {}/{} 个文件",
                                                        format_size(p.freed),
                                                        format_size(p.expected),
                                                        format_count(p.files),
                                                        format_count(p.files_total)
                                                    ),
                                                ),
                                                None => (
                                                    base_label.to_string(),
                                                    format!("{base_hint} · 正在执行 cargo clean（可能等待 target 锁）"),
                                                ),
                                            },
                                            None => (base_label.to_string(), base_hint.to_string()),
                                        };
                                        let cell = div()
                                            .id(("state", ix))
                                            .w(px(72.))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_xs()
                                            .text_color(source.color());
                                        let cell = if matches!(source, DataState::Cleaning) || live
                                        {
                                            cell.child(
                                                Spinner::new()
                                                    .with_size(px(12.))
                                                    .color(source.color()),
                                            )
                                        } else {
                                            cell
                                        };
                                        cell.child(SharedString::from(label)).tooltip(
                                            move |window, cx| {
                                                Tooltip::new(SharedString::from(hint.clone()))
                                                    .build(window, cx)
                                            },
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.detail_ix = Some(ix);
                                        this.reset_detail_scroll();
                                        this.refresh_history(cx);
                                        this.ensure_file_count(ix, cx);
                                        cx.notify();
                                    }));
                                // 右键目标行已被选中且选中不止一行：菜单作用于整组选中项
                                let selected_paths: Vec<PathBuf> = if selected {
                                    this.rows
                                        .iter()
                                        .filter(|r| r.selected)
                                        .map(|r| r.info.path.clone())
                                        .collect()
                                } else {
                                    Vec::new()
                                };
                                let batch = selected_paths.len() > 1;
                                let batch_count = selected_paths.len();
                                items.push(item.context_menu({
                                    let this = cx.entity().downgrade();
                                    let path = path.clone();
                                    let target_dirs = target_dirs.clone();
                                    let name = name.clone();
                                    let batch_paths = selected_paths.clone();
                                    move |menu, _, _| {
                                        if batch {
                                            let mut menu = menu.max_w(px(340.)).item(
                                                PopupMenuItem::new(SharedString::from(format!(
                                                    "已选 {batch_count} 个项目"
                                                )))
                                                .disabled(true),
                                            );
                                            menu = menu.separator();
                                            for (label, level, danger) in [
                                                (
                                                    "清理选中项 incremental",
                                                    CleanLevel::Incremental,
                                                    false,
                                                ),
                                                ("清理选中项 debug", CleanLevel::Debug, false),
                                                ("清理选中项 release", CleanLevel::Release, false),
                                                ("清理选中项全部", CleanLevel::All, true),
                                                (
                                                    "官方 cargo clean（等待锁）",
                                                    CleanLevel::CargoAll,
                                                    true,
                                                ),
                                            ] {
                                                let this = this.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(label)
                                                        .icon(IconName::Delete)
                                                        .danger(danger)
                                                        .on_click(move |_, window, cx| {
                                                            let this = this.clone();
                                                            open_batch_clean_dialog(
                                                                this,
                                                                batch_count,
                                                                level,
                                                                danger,
                                                                window,
                                                                cx,
                                                            );
                                                        }),
                                                );
                                            }
                                            let joined = batch_paths
                                                .iter()
                                                .map(|p| p.to_string_lossy().into_owned())
                                                .collect::<Vec<_>>()
                                                .join("\n");
                                            return menu.separator().item(
                                                PopupMenuItem::new(SharedString::from(format!(
                                                    "复制 {batch_count} 个项目路径"
                                                )))
                                                .icon(IconName::Copy)
                                                .on_click(move |_, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(joined.clone()),
                                                    );
                                                }),
                                            );
                                        }
                                        let mut menu = menu
                                            .max_w(px(300.))
                                            .item(
                                                PopupMenuItem::new("在资源管理器中显示")
                                                    .icon(IconName::FolderOpen)
                                                    .on_click({
                                                        let path = path.clone();
                                                        move |_, _, cx| cx.reveal_path(&path)
                                                    }),
                                            )
                                            .item(
                                                PopupMenuItem::new("复制项目路径")
                                                    .icon(IconName::Copy)
                                                    .on_click({
                                                        let path = path.clone();
                                                        move |_, _, cx| {
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    path.to_string_lossy()
                                                                        .into_owned(),
                                                                ),
                                                            );
                                                        }
                                                    }),
                                            );
                                        if target_dirs.len() == 1 {
                                            let dir = target_dirs[0].clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("打开 target 目录")
                                                    .icon(IconName::Folder)
                                                    .on_click(move |_, _, cx| {
                                                        cx.open_with_system(&dir);
                                                    }),
                                            );
                                        } else if !target_dirs.is_empty() {
                                            for dir in &target_dirs {
                                                let name = dir
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().into_owned())
                                                    .unwrap_or_else(|| {
                                                        dir.to_string_lossy().into_owned()
                                                    });
                                                let dir = dir.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(format!(
                                                        "打开 target 目录 ({name})"
                                                    ))
                                                    .icon(IconName::Folder)
                                                    .on_click(move |_, _, cx| {
                                                        cx.open_with_system(&dir);
                                                    }),
                                                );
                                            }
                                        }
                                        let mut menu = menu.separator();
                                        for (label, level, danger) in [
                                            ("清理 incremental", CleanLevel::Incremental, false),
                                            ("清理 debug", CleanLevel::Debug, false),
                                            ("清理 release", CleanLevel::Release, false),
                                            ("清理全部", CleanLevel::All, true),
                                            (
                                                "官方 cargo clean（等待锁）",
                                                CleanLevel::CargoAll,
                                                true,
                                            ),
                                        ] {
                                            let this = this.clone();
                                            let name = name.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(label)
                                                    .icon(IconName::Delete)
                                                    .danger(danger)
                                                    .on_click(move |_, window, cx| {
                                                        let this = this.clone();
                                                        let name = name.clone();
                                                        open_clean_dialog(
                                                            this,
                                                            name.into(),
                                                            ix,
                                                            level,
                                                            danger,
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                            );
                                        }
                                        menu
                                    }
                                }));
                            }
                            items
                        }),
                    )
                    .track_scroll(&self.list_scroll)
                    .h_full(),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .bottom_0()
                        .w(Scrollbar::width())
                        .child(
                            Scrollbar::new(&self.list_scroll)
                                .id("project-list-scrollbar")
                                .axis(ScrollbarAxis::Vertical)
                                .scrollbar_show(ScrollbarShow::Always),
                        ),
                )
        };

        div()
            .flex()
            .flex_col()
            .h_full()
            .flex_grow_1()
            .bg(rgb(0xffffff))
            .border_r_1()
            .border_color(rgb(0xd9d9de))
            .child(header)
            .child(list)
    }

    /// 右侧详情：空间分解 + 清理按钮 + 大小历史
    fn render_detail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // 标签/值一行
        let kv = |key: &str, value: String, indent: f32, dim: bool| {
            let key_color = if dim {
                hsla(0., 0., 0.55, 1.)
            } else {
                hsla(0., 0., 0.2, 1.)
            };
            div()
                .flex()
                .justify_between()
                .pl(px(indent))
                .py(px(2.))
                .child(
                    div()
                        .text_sm()
                        .text_color(key_color)
                        .child(SharedString::from(key.to_string())),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(hsla(0., 0., 0.2, 1.))
                        .child(SharedString::from(value)),
                )
                .into_any_element()
        };

        let Some(row) = self.detail_ix.and_then(|ix| self.rows.get(ix)) else {
            return div()
                .h_full()
                .px(px(16.))
                .py(px(24.))
                .text_sm()
                .text_color(hsla(0., 0., 0.55, 1.))
                .child(SharedString::from("选择左侧项目查看详情。"))
                .overflow_y_scrollbar()
                .into_any_element();
        };
        let ix = self.detail_ix.unwrap_or(0);
        let info = &row.info;
        let path_text = info.path.to_string_lossy().into_owned();
        let custom_target = {
            if info.target_dirs.is_empty() {
                None
            } else {
                let names: Vec<String> = info
                    .target_dirs
                    .iter()
                    .map(|td| {
                        td.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| td.to_string_lossy().into_owned())
                    })
                    .collect();
                let summary = if names.len() == 1 {
                    format!("target 目录: {}", names[0])
                } else {
                    format!("target 目录 ({}): {}", names.len(), names.join(", "))
                };
                Some(summary)
            }
        };
        let last_text = info
            .last_build
            .map(format_relative_time)
            .unwrap_or_else(|| "—".to_string());

        // 空间分解
        let mut breakdown: Vec<rgpui::AnyElement> = Vec::new();
        match &info.breakdown {
            Some(b) => {
                breakdown.push(kv("target 合计", format_size(b.total), 0., false));
                // 文件数：统计大小时顺带累计。旧缓存没有这项，点开详情时后台补算，
                // 补算期间显示「统计中…」而不是空白。
                if info.file_count > 0 {
                    breakdown.push(kv(
                        "文件数",
                        format!("{} 个", format_count(info.file_count)),
                        0.,
                        false,
                    ));
                } else if info.target_size > 0 {
                    breakdown.push(kv("文件数", "统计中…".to_string(), 0., true));
                }
                if info.target_breakdowns.len() > 1 {
                    for td in &info.target_breakdowns {
                        let dir_name = td
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| td.path.to_string_lossy().into_owned());
                        let key = td.path.to_string_lossy().to_string();
                        let folded = self.folded_target_dirs.contains(&key);
                        let arrow = if folded { "▸" } else { "▾" };
                        let label = format!("{arrow} {dir_name}");
                        let size = format_size(td.breakdown.total);
                        let key2 = key.clone();
                        breakdown.push(
                            div()
                                .id(SharedString::from(format!("tdir-{}", key)))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .pl(px(8.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .hover(|style| style.bg(rgb(0xf3f5f8)))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.folded_target_dirs.contains(&key2) {
                                        this.folded_target_dirs.remove(&key2);
                                    } else {
                                        this.folded_target_dirs.insert(key2.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .flex_grow_1()
                                        .text_sm()
                                        .child(SharedString::from(label)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(hsla(0., 0., 0.35, 1.))
                                        .child(SharedString::from(size)),
                                )
                                .into_any_element(),
                        );
                        if !folded {
                            for profile in &td.breakdown.profiles {
                                breakdown.push(kv(
                                    &profile.name,
                                    format_size(profile.total),
                                    24.,
                                    false,
                                ));
                                for (sub_key, value) in [
                                    ("incremental", profile.incremental),
                                    ("deps", profile.deps),
                                    ("build", profile.build),
                                ] {
                                    if value > 0 {
                                        breakdown.push(kv(sub_key, format_size(value), 36., true));
                                    }
                                }
                            }
                            if td.breakdown.other > 0 {
                                breakdown.push(kv(
                                    "其他",
                                    format_size(td.breakdown.other),
                                    24.,
                                    true,
                                ));
                            }
                        }
                    }
                } else {
                    for profile in &b.profiles {
                        breakdown.push(kv(&profile.name, format_size(profile.total), 8., false));
                        for (key, value) in [
                            ("incremental", profile.incremental),
                            ("deps", profile.deps),
                            ("build", profile.build),
                        ] {
                            if value > 0 {
                                breakdown.push(kv(key, format_size(value), 20., true));
                            }
                        }
                    }
                    if b.other > 0 {
                        breakdown.push(kv("其他", format_size(b.other), 8., true));
                    }
                }
            }
            None => {
                breakdown.push(kv("未扫描", "0 B".to_string(), 0., true));
            }
        }

        let history = &self.history;
        let mut history_rows = Vec::new();
        for (i, entry) in history.iter().enumerate() {
            let delta = match history.get(i + 1) {
                Some(older) if entry.size >= older.size => {
                    format!("+{}", format_size(entry.size - older.size))
                }
                Some(older) => format!("-{}", format_size(older.size - entry.size)),
                None if history.len() < HISTORY_LIMIT => "首次记录".to_string(),
                None => "更早记录未显示".to_string(),
            };
            history_rows.push(kv(
                &format_date(entry.time),
                format!("{}  ({delta})", format_size(entry.size)),
                0.,
                true,
            ));
        }
        if history_rows.is_empty() {
            history_rows.push(kv("暂无历史", "扫描后自动记录".to_string(), 0., true));
        }

        div()
            .relative()
            .h_full()
            .child(
                div()
                    .id("detail-scroll")
                    .size_full()
                    .px(px(12.))
                    .py(px(12.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        Card::new()
                            .flex_shrink_0()
                            .title(info.name.clone())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(hsla(0., 0., 0.55, 1.))
                                    .child(SharedString::from(path_text)),
                            )
                            .when_some(custom_target, |this, target| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(hsla(0., 0., 0.55, 1.))
                                        .child(SharedString::from(target)),
                                )
                            })
                            .child(self.section_header(
                                "fold-breakdown",
                                "空间分解",
                                self.fold_breakdown,
                                Self::toggle_fold_breakdown,
                                cx,
                            ))
                            .when(!self.fold_breakdown, |this| this.children(breakdown))
                            .child(kv("最后构建", last_text, 0., true))
                            .child(kv(
                                "数据状态",
                                row.source.label(self.scanning).to_string(),
                                0.,
                                true,
                            )),
                    )
                    .child(
                        Card::new()
                            .flex_shrink_0()
                            .child(self.section_header(
                                "fold-clean",
                                "清理（只删构建产物，不影响源码）",
                                self.fold_clean,
                                Self::toggle_fold_clean,
                                cx,
                            ))
                            .when(!self.fold_clean, |this| {
                                this.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(8.))
                                            .child(
                                                self.clean_button(
                                                    "clean-inc",
                                                    ix,
                                                    CleanLevel::Incremental,
                                                    "incremental 缓存",
                                                    false,
                                                    cx,
                                                )
                                                .flex_1(),
                                            )
                                            .child(
                                                self.clean_button(
                                                    "clean-dbg",
                                                    ix,
                                                    CleanLevel::Debug,
                                                    "debug 产物",
                                                    false,
                                                    cx,
                                                )
                                                .flex_1(),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(8.))
                                            .child(
                                                self.clean_button(
                                                    "clean-rel",
                                                    ix,
                                                    CleanLevel::Release,
                                                    "release 产物",
                                                    false,
                                                    cx,
                                                )
                                                .flex_1(),
                                            )
                                            .child(
                                                self.clean_button(
                                                    "clean-all",
                                                    ix,
                                                    CleanLevel::All,
                                                    "全部清理",
                                                    true,
                                                    cx,
                                                )
                                                .flex_1(),
                                            ),
                                    )
                                    .child(
                                        self.clean_button(
                                            "clean-cargo-all",
                                            ix,
                                            CleanLevel::CargoAll,
                                            "官方 cargo clean（等待锁）",
                                            true,
                                            cx,
                                        )
                                        .flex_1(),
                                    )
                                    .child(
                                        div().text_xs().text_color(hsla(0., 0., 0.55, 1.)).child(
                                            SharedString::from(
                                                "推荐顺序：incremental → debug / release → 全部；cargo clean 仅在其他 cargo 空闲时使用",
                                            ),
                                        ),
                                    ),
                                )
                            }),
                    )
                    .child(
                        Card::new()
                            .flex_shrink_0()
                            .child(self.section_header(
                                "fold-history",
                                "大小历史",
                                self.fold_history,
                                Self::toggle_fold_history,
                                cx,
                            ))
                            .when(!self.fold_history, |this| this.children(history_rows)),
                    )
                    .track_scroll(&self.detail_scroll)
                    .overflow_y_scroll(),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(Scrollbar::width())
                    .child(
                        Scrollbar::new(&self.detail_scroll)
                            .id("detail-scrollbar")
                            .axis(ScrollbarAxis::Vertical)
                            .scrollbar_show(ScrollbarShow::Always),
                    ),
            )
            .into_any_element()
    }
    /// 自绘标题栏：应用图标 + 名称 + 副标题 + 扫描目录/视图菜单（窗口按钮与拖拽由 TitleBar 提供）
    fn render_title_bar(&self, cx: &mut Context<Self>) -> TitleBar {
        let roots = self.root_paths();
        let known = self.known_roots.clone();
        let scanning = self.scanning;
        let has_roots = !roots.is_empty() || !known.is_empty();
        let columns = self.columns;
        let sort = self.sort;
        let scan_depth = self.scan_depth;
        let this = cx.entity().downgrade();

        let roots_menu = Button::new("roots-menu")
            .ghost()
            .small()
            .label("扫描目录")
            .icon(IconName::FolderClosed)
            .dropdown_menu({
                let this = this.clone();
                move |menu, window, cx| {
                    let mut menu = menu.item(
                        PopupMenuItem::new("选择文件夹…")
                            .icon(IconName::FolderOpen)
                            .on_click({
                                let this = this.clone();
                                move |_, window, cx| {
                                    let this = this.clone();
                                    this.update(cx, |this, cx| {
                                        this.pick_roots(window, cx);
                                    })
                                    .ok();
                                }
                            }),
                    );

                    // 子菜单：已保存的扫描目录，勾选状态 = 当前是否参与扫描
                    let known_sub = known.clone();
                    let roots_sub = roots.clone();
                    let this_sub = this.clone();
                    menu = menu.submenu_with_icon(
                        Some(IconName::Folder.into()),
                        "已保存目录",
                        window,
                        cx,
                        move |menu, _window, _cx| {
                            let mut menu = menu;
                            if known_sub.is_empty() {
                                return menu
                                    .item(PopupMenuItem::new("（暂无目录）").disabled(true));
                            }
                            for path in &known_sub {
                                let checked = roots_sub.contains(path);
                                let missing = !path.is_dir();
                                let short = shorten_path_tail(&path.to_string_lossy(), 48);
                                let label = if missing {
                                    SharedString::from(format!("{short}  [失效]"))
                                } else {
                                    SharedString::from(short)
                                };
                                let path = path.clone();
                                let this = this_sub.clone();
                                menu =
                                    menu.item(PopupMenuItem::new(label).checked(checked).on_click(
                                        move |_, window, cx| {
                                            let path = path.clone();
                                            let this = this.clone();
                                            this.update(cx, |this, cx| {
                                                this.toggle_root(&path, window, cx);
                                            })
                                            .ok();
                                        },
                                    ));
                            }
                            menu
                        },
                    );

                    let remove_this = this.clone();
                    let known_for_remove = known.clone();
                    menu = menu.submenu_with_icon(
                        Some(IconName::Delete.into()),
                        "移除指定目录",
                        window,
                        cx,
                        move |menu, _window, _cx| {
                            let mut menu = menu;
                            if known_for_remove.is_empty() {
                                return menu
                                    .item(PopupMenuItem::new("（暂无目录）").disabled(true));
                            }
                            for path in &known_for_remove {
                                let missing = !path.is_dir();
                                let full = path.to_string_lossy().to_string();
                                let short = shorten_path_tail(&full, 48);
                                let label = if missing {
                                    SharedString::from(format!("移除：{}  [失效]", short))
                                } else {
                                    SharedString::from(format!("移除：{}", short))
                                };
                                let path = path.clone();
                                let this = remove_this.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(label).icon(IconName::Delete).on_click(
                                        move |_, window, cx| {
                                            let path = path.clone();
                                            let this = this.clone();
                                            open_remove_root_dialog(this, path, window, cx);
                                        },
                                    ),
                                );
                            }
                            menu
                        },
                    );

                    let depth_this = this.clone();
                    menu = menu.submenu_with_icon(
                        Some(IconName::FolderClosed.into()),
                        "扫描深度",
                        window,
                        cx,
                        move |menu, _, _| {
                            let mut menu = menu;
                            for (label, d) in [
                                ("1 层 · 仅直接子项（最快）", 1usize),
                                ("2 层", 2),
                                ("3 层 · 推荐", 3),
                                ("4 层", 4),
                                ("6 层 · 较慢", 6),
                                ("8 层 · 很慢，特殊需求才用", 8),
                            ] {
                                let this = depth_this.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(label).checked(d == scan_depth).on_click(
                                        move |_, _, cx| {
                                            this.update(cx, |this, cx| this.set_scan_depth(d, cx))
                                                .ok();
                                        },
                                    ),
                                );
                            }
                            menu
                        },
                    );

                    menu.separator()
                        .item(
                            PopupMenuItem::new("立即扫描")
                                .icon(IconName::Search)
                                .disabled(scanning)
                                .on_click({
                                    let this = this.clone();
                                    move |_, _, cx| {
                                        this.update(cx, |this, cx| this.start_scan(cx)).ok();
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new("清空目录列表")
                                .icon(IconName::Delete)
                                .danger(true)
                                .disabled(!has_roots)
                                .on_click({
                                    let this = this.clone();
                                    move |_, window, cx| {
                                        let this = this.clone();
                                        this.update(cx, |this, cx| {
                                            this.clear_roots(window, cx);
                                        })
                                        .ok();
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new("移除失效目录")
                                .icon(IconName::Delete)
                                .disabled(!has_roots)
                                .on_click({
                                    let this = this.clone();
                                    move |_, window, cx| {
                                        let this = this.clone();
                                        this.update(cx, |this, cx| {
                                            this.remove_missing_roots(window, cx);
                                        })
                                        .ok();
                                    }
                                }),
                        )
                }
            });

        let view_menu = Button::new("view-menu")
            .ghost()
            .small()
            .label("视图")
            .icon(IconName::Eye)
            .dropdown_menu({
                let this = this.clone();
                move |menu, window, cx| {
                    let sub_this = this.clone();
                    let menu = menu.submenu_with_icon(
                        Some(IconName::LayoutDashboard.into()),
                        "显示列",
                        window,
                        cx,
                        move |menu, _, _| {
                            let mut menu = menu;
                            menu = menu.item(
                                PopupMenuItem::new("项目名称（必选）")
                                    .checked(true)
                                    .disabled(true),
                            );
                            for (label, key, enabled) in [
                                ("所在目录", "path", columns.path),
                                ("Target 大小", "size", columns.size),
                                ("最后构建时间", "last", columns.last_build),
                            ] {
                                let this = sub_this.clone();
                                menu =
                                    menu.item(PopupMenuItem::new(label).checked(enabled).on_click(
                                        move |_, _, cx| {
                                            this.update(cx, |this, cx| this.toggle_column(key, cx))
                                                .ok();
                                        },
                                    ));
                            }
                            menu
                        },
                    );
                    let sort_this = this.clone();
                    let menu = menu.submenu_with_icon(
                        Some(IconName::SortAscending.into()),
                        "排序",
                        window,
                        cx,
                        move |menu, _, _| {
                            let mut menu = menu;
                            for (label, mode) in [
                                ("按大小（大到小）", SortMode::Size),
                                ("按名称（A→Z）", SortMode::Name),
                                ("按最后构建（新到旧）", SortMode::LastBuild),
                                ("按项目路径", SortMode::Path),
                            ] {
                                let this = sort_this.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(label).checked(sort == mode).on_click(
                                        move |_, _, cx| {
                                            this.update(cx, |this, cx| {
                                                this.set_sort(mode, mode.default_desc(), cx)
                                            })
                                            .ok();
                                        },
                                    ),
                                );
                            }
                            menu
                        },
                    );
                    let clear_history_this = this.clone();
                    menu.item(
                        PopupMenuItem::new("清空历史记录…")
                            .icon(IconName::Delete)
                            .danger(true)
                            .on_click(move |_, window, cx| {
                                open_clear_history_dialog(clear_history_this.clone(), window, cx);
                            }),
                    )
                }
            });

        // 帮助菜单：集中放置「检查更新」「文档」与「关于」，与常规软件一致
        let help_menu = Button::new("help-menu")
            .ghost()
            .small()
            .label("帮助")
            .icon(IconName::Info)
            .dropdown_menu({
                let this = this.clone();
                move |menu, window, cx| {
                    let check_update_this = this.clone();
                    let menu = menu.item(
                        PopupMenuItem::new("检查更新…")
                            .icon(IconName::ArrowDown)
                            .on_click(move |_, window, cx| {
                                check_update_this
                                    .update(cx, |app, cx| app.check_for_updates(window, cx))
                                    .ok();
                            }),
                    );
                    // 文档子菜单：打开内置文档窗口（左侧竖排 tab + Markdown 渲染），
                    // 文档源码编译进二进制，离线可用、与程序版本一致。
                    let menu = menu.submenu_with_icon(
                        Some(IconName::Info.into()),
                        "文档",
                        window,
                        cx,
                        move |menu, _, _| {
                            let mut menu = menu;
                            for (i, title) in crate::docs_view::doc_titles().enumerate() {
                                menu = menu.item(
                                    PopupMenuItem::new(SharedString::from(title)).on_click(
                                        move |_, _, cx| {
                                            if let Err(err) =
                                                crate::docs_view::open_docs_window(cx, i)
                                            {
                                                eprintln!("打开文档窗口失败: {err}");
                                            }
                                        },
                                    ),
                                );
                            }
                            menu
                        },
                    );
                    menu.item(
                        PopupMenuItem::new("关于 rutarget")
                            .icon(IconName::Info)
                            .on_click(move |_, window, cx| {
                                open_about_dialog(window, cx);
                            }),
                    )
                }
            });

        TitleBar::new().child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgb(0x2f6fed))
                        .child(
                            Icon::new(IconName::HardDrive)
                                .small()
                                .text_color(rgb(0xffffff)),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(SharedString::from("rutarget")),
                )
                .child(div().w(px(1.)).h(px(14.)).bg(hsla(0., 0., 0.18, 1.)))
                .child(roots_menu)
                .child(view_menu)
                .child(help_menu),
        )
    }

    /// 状态栏：左侧当前状态，右侧项目汇总
    fn render_status_bar(&self) -> StatusBar {
        let total: u64 = self.rows.iter().map(|r| r.info.target_size).sum();
        let selected_count = self.rows.iter().filter(|r| r.selected).count();
        // 扫描动画由工具栏的 Spinner 与顶部呼吸线承担；状态栏这里只用静态信息图标，
        // 避免 LoaderCircle 静态字形看起来像“卡住不动的动画”，也与工具栏“正在扫描…”重复。
        let mut left = vec![
            StatusBarItem::new(self.status.clone())
                .id("status")
                .icon(IconName::Info)
                .muted(true),
        ];
        // 更新检查/下载进度（用户手动触发后才会有值）
        if let Some(label) =
            self.update_status
                .label("正在检查更新…", "正在下载更新", "更新下载完成，准备安装")
        {
            left.push(
                StatusBarItem::new(label)
                    .id("update-status")
                    .icon(IconName::ArrowDown)
                    .muted(false),
            );
        }
        StatusBar::new().left(left).right(vec![
            StatusBarItem::new(format!("{} 个项目", self.rows.len()))
                .id("count")
                .muted(true),
            StatusBarItem::new(format!("target 合计 {}", format_size(total)))
                .id("total")
                .muted(true),
            StatusBarItem::new(format!("已选 {selected_count} 项"))
                .id("selected")
                .muted(selected_count == 0),
        ])
    }
}

impl Render for RutargetApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_count = self.rows.iter().filter(|r| r.selected).count();
        let selected_total: u64 = self
            .rows
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.info.target_size)
            .sum();
        // 清理进度条所需数据（只在清理进行中且有分母时存在）
        let clean_bar = self.clean_progress.as_ref().and_then(|p| {
            p.ratio()
                .map(|ratio| (ratio, p.name.clone(), p.index, p.total))
        });

        div()
            .id("app-root")
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0xeef0f5))
            // 接收系统文件管理器拖入的文件夹（rgpui 将 OS 拖放转为 ExternalPaths 载荷）
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.add_dropped_paths(paths.paths().to_vec(), window, cx);
            }))
            .child(self.render_title_bar(cx))
            .child(self.render_toolbar(selected_count, selected_total, cx))
            .child(self.render_tabs(cx))
            .child(self.render_scan_indicator())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_grow_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(self.render_project_list(cx))
                    .child(
                        div()
                            .w(px(420.))
                            .h_full()
                            .bg(rgb(0xf6f7fa))
                            .child(self.render_detail(cx)),
                    ),
            )
            .child(self.render_status_bar())
            // 清理进度条：贴在状态栏下方，只在清理进行中显示
            .when_some(clean_bar, |this, (ratio, name, index, total)| {
                this.child(
                    div()
                        .id("clean-progress")
                        .h(px(3.))
                        .w_full()
                        .flex()
                        .bg(rgb(0xe3e6ee))
                        .child(div().h_full().flex_grow(ratio.max(0.001)).bg(hsla(
                            28. / 360.,
                            0.90,
                            0.48,
                            1.,
                        )))
                        .child(div().h_full().flex_grow((1.0 - ratio).max(0.001)))
                        .tooltip(move |window, cx| {
                            Tooltip::new(SharedString::from(format!(
                                "正在清理 {name}（第 {index}/{total} 个）"
                            )))
                            .build(window, cx)
                        }),
                )
            })
            // rgpui 的对话框层需由用户视图手动挂载（Root 自身不渲染）
            .when_some(Root::render_dialog_layer(window, cx), |this, layer| {
                this.child(layer)
            })
            // 更新对话框（自绘 Dialog，随根视图挂载）
            .when_some(self.render_update_dialog_overlay(cx), |this, dialog| {
                this.child(dialog)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_index_prefers_longest_prefix() {
        let roots = vec![PathBuf::from("C:/work"), PathBuf::from("C:/work/sub")];
        assert_eq!(root_index_of(&roots, Path::new("C:/work/a")), Some(0));
        assert_eq!(root_index_of(&roots, Path::new("C:/work/sub/a")), Some(1));
        assert_eq!(root_index_of(&roots, Path::new("C:/other/a")), None);
        // 按路径组件匹配，同名字符串前缀不算命中
        assert_eq!(root_index_of(&roots, Path::new("C:/workshop/a")), None);
    }

    #[test]
    fn shorten_path_tail_keeps_leaf_and_handles_cjk() {
        // 短路径原样返回
        assert_eq!(shorten_path_tail("C:/work/proj", 36), "C:/work/proj");
        // 过长保留尾部，开头省略
        let long = "E:/very/deep/workspace/with/lots/of/nested/dirs/my-project-parent";
        let short = shorten_path_tail(long, 20);
        assert!(short.starts_with('…'));
        assert!(short.ends_with("my-project-parent"));
        assert!(short.len() < long.len());
        // 中文按 2 列计：6 个汉字 = 12 列，恰好完整保留；8 个汉字 = 16 列需省略
        assert_eq!(shorten_path_tail("项目目录测试", 12), "项目目录测试");
        let cut = shorten_path_tail("项目目录测试路径", 12);
        assert!(cut.starts_with('…'));
        assert!(cut.ends_with("录测试路径"));
        assert_eq!(cut.chars().count(), 6); // 省略号 + 5 个汉字
    }

    #[test]
    fn sort_setting_roundtrip_and_legacy_defaults() {
        assert_eq!(SortMode::parse(None), (SortMode::Size, true));
        assert_eq!(SortMode::parse(Some("name")), (SortMode::Name, false));
        assert_eq!(
            SortMode::parse(Some("last:asc")),
            (SortMode::LastBuild, false)
        );
        assert_eq!(SortMode::parse(Some("size:desc")), (SortMode::Size, true));
        assert_eq!(SortMode::Path.key(true), "path:desc");
        assert_eq!(SortMode::Name.key(false), "name:asc");
    }

    #[test]
    fn split_roots_dedups_equivalent_paths() {
        #[cfg(windows)]
        {
            let roots = split_roots("E:/code;E:\\code;D:/x");
            assert_eq!(roots.len(), 2);
            assert_eq!(roots[0], PathBuf::from("E:/code"));
        }
        #[cfg(not(windows))]
        {
            let roots = split_roots("/code;/code;/x");
            assert_eq!(roots.len(), 2);
        }
    }

    #[test]
    fn root_index_matches_normalized_case() {
        #[cfg(windows)]
        {
            let roots = vec![PathBuf::from("E:/Code")];
            assert_eq!(root_index_of(&roots, Path::new("E:\\code\\App")), Some(0));
            assert_eq!(root_index_of(&roots, Path::new("D:/other")), None);
        }
    }

    /// 扫描与清理同时发生时，状态列以清理为准，不能出现「图标清理、文字统计中」
    #[test]
    fn cleaning_state_overrides_live_scanning_label() {
        // 正在清理 + 扫描残留的实时值 → 显示清理中…
        assert_eq!(
            DataState::Cleaning.display(true, true),
            ("清理中…", "正在清理该项目的 target 目录")
        );
        // 已清理也不该被「统计中」盖住
        assert_eq!(
            DataState::Cleaned.display(true, true),
            ("已清理", "清理已完成，已重新统计该项目")
        );
        // 纯扫描中的行仍显示统计中
        assert_eq!(DataState::Refreshing.display(true, true).0, "统计中");
        // 扫描结束后回到正常文案
        assert_eq!(DataState::Refreshing.display(false, false).0, "未刷新");
    }

    /// 清理进度分母必须按级别取值：incremental 级别不能用整个 target 的大小
    #[test]
    fn clean_expected_bytes_follow_level() {
        use rutarget_core::{ProfileBreakdown, TargetBreakdown};

        let info = ProjectInfo {
            name: "demo".to_string(),
            path: PathBuf::from("C:/work/demo"),
            target_dirs: Vec::new(),
            target_size: 1000,
            file_count: 10,
            breakdown: Some(TargetBreakdown {
                total: 1000,
                profiles: vec![
                    ProfileBreakdown {
                        name: "debug".to_string(),
                        total: 600,
                        incremental: 100,
                        ..Default::default()
                    },
                    ProfileBreakdown {
                        name: "release".to_string(),
                        total: 300,
                        incremental: 50,
                        ..Default::default()
                    },
                ],
                other: 100,
            }),
            target_breakdowns: Vec::new(),
            last_build: None,
        };

        assert_eq!(expected_clean_bytes(&info, CleanLevel::Incremental), 150);
        assert_eq!(expected_clean_bytes(&info, CleanLevel::Debug), 600);
        assert_eq!(expected_clean_bytes(&info, CleanLevel::Release), 300);
        assert_eq!(expected_clean_bytes(&info, CleanLevel::All), 1000);

        // 仅历史快照（无分解）时退回 0：进度条只显示已释放量
        let mut bare = info.clone();
        bare.breakdown = None;
        assert_eq!(expected_clean_bytes(&bare, CleanLevel::Debug), 0);
    }

    /// 状态栏统一由清理/扫描两部分派生，清理永远在前且不会被扫描覆盖
    #[test]
    fn status_bar_clean_takes_priority_over_scan() {
        let clean: SharedString = "正在清理 2/5：rgpui".into();
        let scan: SharedString = "正在统计 target 大小… 3/20".into();
        assert_eq!(
            status_from_parts(Some(&clean), Some(&scan)),
            SharedString::from("正在清理 2/5：rgpui · 正在统计 target 大小… 3/20")
        );
        assert_eq!(status_from_parts(Some(&clean), None), clean);
        assert_eq!(status_from_parts(None, Some(&scan)), scan);
        assert_eq!(status_from_parts(None, None), SharedString::from("就绪"));
    }
}
