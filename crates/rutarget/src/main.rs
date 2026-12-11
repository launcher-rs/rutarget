// Release 构建隐藏控制台窗口；Debug 保留命令行输出便于排查问题
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! rutarget GUI 入口。
//!
//! 热更新开发：`rgpui dev serve --bin rutarget --profile rgpui-hot --features hot-reload`
//! （预检要求：workspace 有 `rgpui-hot` profile（inherits = "dev"）、
//! 本 crate 的 `hot-reload` feature 转发 `rgpui/hot-reload`、bin 导出 `main`）。

mod app;
mod docs_view;
mod update;
mod update_ui;

use rgpui::App;
use rgpui_platform::application;

fn main() {
    application().run(|cx: &mut App| {
        // 热更新连接（未开 hot-reload feature 时为空实现）
        rgpui::hot_reload::connect();
        app::init(cx);
    });
}
