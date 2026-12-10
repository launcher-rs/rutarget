//! rutarget 的更新配置：应用专属信息与偏好在此注入，通用逻辑来自 `rgpui-extra`。
//!
//! 版本比较 / 镜像回退 / 下载解压 / 替换重启全部由组件负责，
//! 本文件只提供 rutarget 的仓库、平台、资产名与中文文案。

use rgpui_extra::updater::{Config, Provider};

/// 当前程序版本（来自 Cargo.toml，与发布 tag 一致）。
pub(crate) const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) use rgpui_extra::updater::{
    DownloadProgress, InstallOptions, ReleaseAsset, check, download_and_stage, load_staged_update,
    open_release_page, run_blocking, spawn_install_helper,
};

/// 构造 rutarget 的更新配置。
pub(crate) fn updater_config(custom_mirrors: Vec<String>, use_mirrors: bool) -> Config {
    let mut config = Config::new("launcher-rs/rutarget", "rutarget");
    config.provider = Provider::GitHub;
    config.user_agent = "rutarget-updater/1.0".to_string();
    config.custom_mirrors = custom_mirrors;
    config.use_mirrors = use_mirrors;
    config
}

/// 候选配置：官方直连优先；开启镜像回退时再追加镜像配置。
pub(crate) fn fallback_configs(custom_mirrors: Vec<String>, use_mirrors: bool) -> Vec<Config> {
    let mut configs = vec![updater_config(Vec::new(), false)];
    if use_mirrors {
        configs.push(updater_config(custom_mirrors, true));
    }
    configs
}

/// 依次尝试候选配置，返回第一个成功结果；全失败时保留最后一个错误。
pub(crate) fn try_configs<T, F>(configs: Vec<Config>, mut job: F) -> anyhow::Result<T>
where
    F: FnMut(&Config) -> anyhow::Result<T>,
{
    let mut last_error = None;
    for config in &configs {
        match job(config) {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("没有可用的更新通道")))
}

/// 更新暂存目录：平台数据目录下的 rutarget/update。
pub(crate) fn updates_dir() -> std::path::PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("rutarget")
        .join("update")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_points_to_rutarget_and_defaults_to_direct() {
        let config = updater_config(vec!["https://mirror.example".into()], false);
        assert_eq!(
            config.api_url(),
            "https://api.github.com/repos/launcher-rs/rutarget/releases/latest"
        );
        assert_eq!(config.candidate_mirrors(), vec![String::new()]);

        let config = updater_config(vec!["https://mirror.example".into()], true);
        assert_eq!(config.candidate_mirrors()[0], "https://mirror.example");
    }

    #[test]
    fn fallback_configs_order() {
        let direct = fallback_configs(Vec::new(), false);
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].candidate_mirrors(), vec![String::new()]);
        let with_fallback = fallback_configs(vec!["https://mirror.example".into()], true);
        assert_eq!(with_fallback.len(), 2);
        assert_eq!(with_fallback[0].candidate_mirrors(), vec![String::new()]);
        assert_eq!(
            with_fallback[1].candidate_mirrors()[0],
            "https://mirror.example"
        );
    }

    #[test]
    fn asset_name_matches_release_naming() {
        let name = updater_config(Vec::new(), false).asset_name();
        assert!(
            name.starts_with("rutarget-"),
            "资产名应以 rutarget- 开头：{name}"
        );
    }
}
