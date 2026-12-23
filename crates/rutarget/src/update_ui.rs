//! 检查更新的 UI 驱动：组件调用 → 更新对话框 → 状态栏下载进度。
//!
//! 版本比较 / 镜像回退 / 下载解压 / 替换重启由 `rgpui-extra` 负责，
//! 本文件只做应用侧编排（中文文案、对话框、进度回传）。

use std::path::PathBuf;
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use rgpui::*;
use rgpui_extra::updater::ui::{
    UpdateChoice, UpdateDialogContent, UpdateDialogStrings, UpdatePhase, UpdateStatus,
    render_update_dialog,
};

use crate::app::RutargetApp;
use crate::update as updater;

/// 更新对话框需要的数据（下载时据此选择资产）。
#[derive(Clone, Debug)]
pub(crate) struct UpdateDialogState {
    pub(crate) current: String,
    pub(crate) remote: String,
    pub(crate) published: String,
    pub(crate) notes: String,
    pub(crate) asset: Option<updater::ReleaseAsset>,
    /// 本地已暂存且版本匹配的更新版本号；`Some` 时可直接安装，无需重新下载。
    pub(crate) staged_version: Option<String>,
}

impl RutargetApp {
    /// 从菜单触发的手动检查更新。
    pub(crate) fn check_for_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.update_status.phase != UpdatePhase::Idle {
            return;
        }
        self.update_status = UpdateStatus::checking();
        cx.notify();

        // 默认直连，不启用镜像（rutarget 未提供镜像偏好入口）。
        let configs = updater::fallback_configs(Vec::new(), false);
        let staged_config = configs[0].clone();
        let weak = cx.entity().downgrade();
        let window_handle = window.window_handle();

        cx.spawn(async move |_this, cx: &mut AsyncApp| {
            let result = updater::run_blocking(move || {
                updater::try_configs(configs, |config| {
                    updater::check(config, updater::CURRENT_VERSION)
                })
            })
            .await;
            // 结果已拿到：先收起状态栏进度，避免弹窗与「正在检查更新…」并存。
            let _ = weak.update(cx, |app, cx| {
                app.update_status = UpdateStatus::default();
                cx.notify();
            });

            match result {
                Ok(check) if check.newer => {
                    let remote_version = check.remote.version_string();
                    // 上次下载后点了「稍后」时本地仍留着对应版本的暂存文件。
                    let staged_version = {
                        let dir = updater::updates_dir();
                        updater::load_staged_update(
                            &dir,
                            &staged_config.executable_name,
                            &remote_version,
                        )
                        .map(|_| remote_version.clone())
                    };
                    let state = UpdateDialogState {
                        current: check.current.version_string(),
                        remote: remote_version,
                        published: if check.release.published_at.is_empty() {
                            "-".to_string()
                        } else {
                            check.release.published_at.clone()
                        },
                        notes: check.release.body.clone(),
                        asset: check.asset,
                        staged_version,
                    };
                    let _ = weak.update(cx, |app, cx| {
                        app.update_dialog = Some(state);
                        cx.notify();
                    });
                }
                Ok(_) => {
                    let _ = show_prompt(
                        cx,
                        window_handle,
                        "已是最新版本",
                        &format!("当前版本 {}", updater::CURRENT_VERSION),
                        &["好的"],
                    )
                    .await;
                }
                Err(err) => {
                    let text = err.to_string();
                    // 限流时给出可理解的说明；其他错误保留原始信息
                    let detail = if is_rate_limit_error(&text) {
                        format!(
                            "GitHub 接口访问频率受限（未登录请求每 IP 每小时 60 次），请稍后再试。\n\n原始错误：{text}"
                        )
                    } else {
                        text
                    };
                    let choice = show_prompt(
                        cx,
                        window_handle,
                        "检查更新失败",
                        &detail,
                        &["好的", "打开发布页"],
                    )
                    .await;
                    if choice == 1 {
                        let config = updater::updater_config(Vec::new(), false);
                        let _ = updater::run_blocking(move || updater::open_release_page(&config))
                            .await;
                    }
                }
            }
        })
        .detach();
    }

    /// 更新对话框按钮回调：稍后 / 打开发布页 / 下载或安装。
    pub(crate) fn on_update_choice(
        &mut self,
        choice: UpdateChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.update_dialog.take() else {
            return;
        };
        cx.notify();

        match choice {
            UpdateChoice::Later => {}
            UpdateChoice::OpenRelease => {
                let config = updater::updater_config(Vec::new(), false);
                cx.spawn(async move |_this, _cx: &mut AsyncApp| {
                    let _ =
                        updater::run_blocking(move || updater::open_release_page(&config)).await;
                })
                .detach();
            }
            UpdateChoice::Download => {
                // 已有匹配版本的暂存文件时直接走安装确认，跳过下载。
                let staged = dialog.staged_version.as_deref().and_then(|version| {
                    let config = updater::updater_config(Vec::new(), false);
                    updater::load_staged_update(
                        &updater::updates_dir(),
                        &config.executable_name,
                        version,
                    )
                });
                if let Some(staged) = staged {
                    let weak = cx.entity().downgrade();
                    let window_handle = window.window_handle();
                    cx.spawn(async move |_this, cx: &mut AsyncApp| {
                        let installed = confirm_and_install(staged.path, window_handle, cx).await;
                        if !installed {
                            let _ = weak.update(cx, |app, cx| {
                                app.update_status = UpdateStatus::default();
                                cx.notify();
                            });
                        }
                    })
                    .detach();
                    return;
                }

                let Some(asset) = dialog.asset else {
                    let detail = format!(
                        "Release 中未找到当前平台的资产 {}",
                        updater::updater_config(Vec::new(), false).asset_name()
                    );
                    let window_handle = window.window_handle();
                    cx.spawn(async move |_this, cx: &mut AsyncApp| {
                        let _ = show_prompt(cx, window_handle, "检查更新失败", &detail, &["好的"])
                            .await;
                    })
                    .detach();
                    return;
                };

                self.start_download(asset, dialog.remote, window, cx);
            }
        }
    }

    /// 后台下载，并把进度回传给状态栏。
    fn start_download(
        &mut self,
        asset: updater::ReleaseAsset,
        version: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_status = UpdateStatus::downloading();
        cx.notify();

        let configs = updater::fallback_configs(Vec::new(), false);
        let (tx, rx) = mpsc::channel::<updater::DownloadProgress>();

        // 进度泵：后台只 send，这里定时切回 UI 线程，每次排空队列只保留最新一条。
        let pump_weak = cx.entity().downgrade();
        cx.spawn(async move |_this, cx: &mut AsyncApp| {
            loop {
                let (latest, disconnected) = drain_latest_progress(&rx);
                if let Some(progress) = latest {
                    let _ = pump_weak.update(cx, |app, cx| {
                        if app.update_status.phase == UpdatePhase::Downloading {
                            app.update_status.progress = Some(progress);
                            cx.notify();
                        }
                    });
                }
                if disconnected {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
            }
        })
        .detach();

        let finish_weak = cx.entity().downgrade();
        let window_handle = window.window_handle();

        cx.spawn(async move |_this, cx: &mut AsyncApp| {
            let dest = updater::updates_dir();
            // 失败后允许重试：保留 asset/version/configs，每次尝试重新克隆
            loop {
                let attempt_tx = tx.clone();
                let attempt_configs = configs.clone();
                let attempt_asset = asset.clone();
                let attempt_version = version.clone();
                let attempt_dest = dest.clone();
                let result = updater::run_blocking(move || {
                    updater::try_configs(attempt_configs, |config| {
                        updater::download_and_stage(
                            config,
                            &attempt_asset,
                            &attempt_version,
                            &attempt_dest,
                            |progress| {
                                let _ = attempt_tx.send(progress);
                            },
                        )
                    })
                })
                .await;

                match result {
                    Ok(path) => {
                        // 下载完成：立刻切到「下载完成」状态，再弹确认框。
                        let _ = finish_weak.update(cx, |app, cx| {
                            app.update_status = UpdateStatus::downloaded();
                            cx.notify();
                        });
                        let _ = confirm_and_install(path, window_handle, cx).await;
                        break;
                    }
                    Err(err) => {
                        // 失败期间不再显示「正在下载」，避免状态栏与错误框矛盾
                        let _ = finish_weak.update(cx, |app, cx| {
                            app.update_status = UpdateStatus::default();
                            cx.notify();
                        });
                        let detail = download_error_detail(&err.to_string());
                        let choice = show_prompt(
                            cx,
                            window_handle,
                            "下载更新失败",
                            &detail,
                            &["好的", "重试", "打开发布页"],
                        )
                        .await;
                        match choice {
                            1 => {
                                let _ = finish_weak.update(cx, |app, cx| {
                                    app.update_status = UpdateStatus::downloading();
                                    cx.notify();
                                });
                                continue;
                            }
                            2 => {
                                let config = updater::updater_config(Vec::new(), false);
                                let _ = updater::run_blocking(move || {
                                    updater::open_release_page(&config)
                                })
                                .await;
                            }
                            _ => {}
                        }
                        break;
                    }
                }
            }
            // 释放最后一个发送端，进度泵随之退出
            drop(tx);
            let _ = finish_weak.update(cx, |app, cx| {
                app.update_status = UpdateStatus::default();
                cx.notify();
            });
        })
        .detach();
    }

    /// 渲染更新对话框覆盖层；无待处理对话框时返回 `None`。
    pub(crate) fn render_update_dialog_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.update_dialog.as_ref()?;
        let strings = UpdateDialogStrings {
            title: "发现新版本".to_string(),
            current_label: "当前版本".to_string(),
            new_label: "新版本".to_string(),
            published_label: "发布日期".to_string(),
            notes_label: "更新说明".to_string(),
            download: if dialog.staged_version.is_some() {
                "安装已下载的更新".to_string()
            } else {
                "下载更新".to_string()
            },
            later: "稍后".to_string(),
            open_release: "打开发布页".to_string(),
            empty_notes: "-".to_string(),
        };
        let content = UpdateDialogContent {
            current: dialog.current.clone(),
            remote: dialog.remote.clone(),
            published: dialog.published.clone(),
            notes: dialog.notes.clone(),
            notes_max_height: 220.0,
        };
        Some(render_update_dialog(
            cx,
            &strings,
            &content,
            Self::on_update_choice,
        ))
    }
}

/// 弹出简单提示并等待用户点击，返回按钮索引。
async fn show_prompt(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
    title: &str,
    detail: &str,
    answers: &[&str],
) -> usize {
    let title = title.to_string();
    let detail = detail.to_string();
    let answers: Vec<String> = answers.iter().map(|s| s.to_string()).collect();
    let receiver = cx.update_window(
        window_handle,
        move |_view: AnyView, window: &mut Window, cx: &mut App| {
            let answer_refs: Vec<&str> = answers.iter().map(|s| s.as_str()).collect();
            window.prompt(PromptLevel::Info, &title, Some(&detail), &answer_refs, cx)
        },
    );
    match receiver {
        Ok(rx) => rx.await.unwrap_or(0),
        Err(_) => 0,
    }
}

/// 弹出安装确认框；确认后启动 helper 并退出程序。
/// 返回 `true` 表示安装已启动（主程序即将退出）；`false` 表示用户取消或启动失败。
async fn confirm_and_install(
    path: PathBuf,
    window_handle: AnyWindowHandle,
    cx: &mut AsyncApp,
) -> bool {
    // 「取消」放在索引 0：对话框异常关闭时兜底返回 0，默认行为是不安装。
    let answer = show_prompt(
        cx,
        window_handle,
        "安装更新",
        "下载完成，是否立即安装并重启 rutarget？",
        &["取消", "立即安装"],
    )
    .await;
    if answer != 1 {
        return false;
    }

    let current_exe =
        cx.update(|_| std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rutarget")));
    let options = updater::InstallOptions {
        current_exe,
        staged_exe: path,
        process_id: std::process::id(),
        // 重启保留原始命令行参数（若有）。
        restart_args: std::env::args().skip(1).collect(),
    };

    match updater::spawn_install_helper(&options) {
        Ok(_) => {
            // helper 已在后台等待主进程退出；优雅退出应用。
            cx.update(|cx: &mut App| cx.quit());
            true
        }
        Err(err) => {
            let _ = show_prompt(
                cx,
                window_handle,
                "安装更新失败",
                &err.to_string(),
                &["好的"],
            )
            .await;
            false
        }
    }
}

/// 是否为 GitHub API 限流错误（匿名请求每 IP 每小时 60 次）。
fn is_rate_limit_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("rate limit") || (lower.contains("403") && lower.contains("api.github.com"))
}

/// 下载失败的友好说明：网络类错误给出可操作建议，其余保留原始错误。
fn download_error_detail(text: &str) -> String {
    if is_rate_limit_error(text) {
        return format!(
            "GitHub 接口访问频率受限（未登录请求每 IP 每小时 60 次），请稍后再试。\n\n原始错误：{text}"
        );
    }
    let lower = text.to_lowercase();
    let network = [
        "error sending request",
        "connection",
        "timed out",
        "timeout",
        "dns",
        "proxy",
        "tcp",
        "network",
    ]
    .iter()
    .any(|hint| lower.contains(hint));
    if network {
        format!(
            "无法连接 GitHub 下载更新包：可能是网络超时、被防火墙/代理拦截，或下载地址不可达。\n请检查网络或代理设置后重试，也可以打开发布页手动下载。\n\n原始错误：{text}"
        )
    } else {
        text.to_string()
    }
}

/// 排空进度 channel，返回 (最新进度, 发送端是否已断开)。
fn drain_latest_progress(
    rx: &mpsc::Receiver<updater::DownloadProgress>,
) -> (Option<updater::DownloadProgress>, bool) {
    let mut latest = None;
    let mut disconnected = false;
    loop {
        match rx.try_recv() {
            Ok(progress) => latest = Some(progress),
            Err(TryRecvError::Disconnected) => {
                disconnected = true;
                break;
            }
            Err(TryRecvError::Empty) => break,
        }
    }
    (latest, disconnected)
}

#[cfg(test)]
mod tests {
    // 不能用 `use super::*`：父模块的 `use rgpui::*` 会带来同名 `test` 宏导致递归展开。
    use std::sync::mpsc;

    use crate::update as updater;

    use super::{download_error_detail, drain_latest_progress, is_rate_limit_error};

    #[test]
    fn drain_keeps_only_latest_progress() {
        let (tx, rx) = mpsc::channel();
        tx.send(updater::DownloadProgress {
            downloaded: 1,
            total: Some(10),
        })
        .unwrap();
        tx.send(updater::DownloadProgress {
            downloaded: 5,
            total: Some(10),
        })
        .unwrap();
        drop(tx);
        let (latest, disconnected) = drain_latest_progress(&rx);
        assert!(disconnected);
        assert_eq!(latest.unwrap().downloaded, 5);
    }

    #[test]
    fn drain_on_empty_channel_reports_no_update() {
        let (tx, rx) = mpsc::channel::<updater::DownloadProgress>();
        let (latest, disconnected) = drain_latest_progress(&rx);
        assert!(latest.is_none());
        assert!(!disconnected);
        drop(tx);
    }

    #[test]
    fn rate_limit_errors_are_recognized() {
        assert!(is_rate_limit_error(
            "HTTP status client error (403 rate limit exceeded) for url (https://api.github.com/repos/launcher-rs/rutarget/releases/latest)"
        ));
        assert!(!is_rate_limit_error(
            "error sending request for url (https://api.github.com/repos/launcher-rs/rutarget/releases/latest)"
        ));
        assert!(!is_rate_limit_error("404 not found"));
    }

    #[test]
    fn download_errors_get_friendly_network_hint() {
        let raw = "error sending request for url (https://github.com/launcher-rs/rutarget/releases/download/v0.3.0/rutarget-windows-x86_64.zip)";
        let detail = download_error_detail(raw);
        assert!(detail.contains("网络"), "{detail}");
        assert!(detail.contains(raw), "应保留原始错误：{detail}");

        // 非网络错误保持原文
        assert_eq!(download_error_detail("404 not found"), "404 not found");
    }
}
