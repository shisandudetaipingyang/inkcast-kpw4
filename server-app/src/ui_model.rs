//! Platform-independent UI state model shared by Linux GTK4 (`main.rs`) and
//! Windows Win32 (`win32_ui.rs`). Pure logic with zero GUI FFI dependencies so
//! all state transitions, progress formatting, and mode/tone cycles are unit-tested on Linux.

use crate::deploy_core::state::{DeploymentState, DeploymentStatus, DownloadProgress};
use crate::engine::ServerEngine;
use inkcast_server::pipeline::TonePreset;
use inkcast_server::scheduler::RefreshProfile;
use inkcast_server::session::LiveSessionConfig;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimaryButtonStyle {
    Primary,
    Stop,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Ok,
    Warn,
    Neutral,
}

#[derive(Clone, Debug)]
pub struct UiPrimaryInput<'a> {
    pub deployment: &'a DeploymentStatus,
    pub running: bool,
    pub starting: bool,
    pub stopping: bool,
    pub needs_deploy: bool,
    pub fanqie_installed: bool,
    pub active_clients: usize,
    pub usb_mounted: bool,
    pub usb_net_ok: bool,
    pub is_windows: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrimaryView {
    pub status_text: String,
    pub status_tone: StatusTone,
    pub toggle_label: &'static str,
    pub toggle_enabled: bool,
    pub toggle_style: PrimaryButtonStyle,
    pub gc16_enabled: bool,
    pub fanqie_label: &'static str,
    pub fanqie_enabled: bool,
    pub eject_label: &'static str,
    pub eject_enabled: bool,
    pub uninstall_enabled: bool,
    pub kindle_banner: String,
}

/// Format structured download progress into a concise Chinese status line (`MB / %`).
pub fn format_download_progress(progress: &DownloadProgress) -> String {
    let dl_mb = (progress.downloaded_bytes as f64) / (1024.0 * 1024.0);
    let retry_suffix = if progress.attempt > 1 {
        if progress.max_attempts >= progress.attempt {
            format!(" · 第 {}/{} 次重试", progress.attempt, progress.max_attempts)
        } else {
            format!(" · 第 {} 次重试", progress.attempt)
        }
    } else {
        String::new()
    };
    match progress.total_bytes {
        Some(total) if total > 0 => {
            let total_mb = (total as f64) / (1024.0 * 1024.0);
            let pct = ((progress.downloaded_bytes.saturating_mul(100)) / total).min(100);
            format!(
                "正在下载运行时包：{dl_mb:.1} / {total_mb:.1} MB ({pct}%){retry_suffix}"
            )
        }
        _ => format!("正在下载运行时包：已下载 {dl_mb:.1} MB{retry_suffix}"),
    }
}

/// Compute unified labels, enabled states, and plain-language status copy for both desktop UIs.
pub fn compute_primary_view(input: &UiPrimaryInput<'_>) -> PrimaryView {
    let deploy_state = input.deployment.state;
    let deploying = deploy_state.busy();
    let needs_reboot = deploy_state == DeploymentState::NeedsReboot;
    let failed = deploy_state == DeploymentState::Failed;

    let (status_text, status_tone, toggle_label, toggle_enabled, toggle_style) =
        if deploy_state == DeploymentState::Uninstalling {
            (
                "● 正在卸载环境...".to_string(),
                StatusTone::Warn,
                "卸载中...",
                false,
                PrimaryButtonStyle::Disabled,
            )
        } else if deploy_state == DeploymentState::Downloading {
            (
                "● 正在下载运行时包...".to_string(),
                StatusTone::Warn,
                "部署中...",
                false,
                PrimaryButtonStyle::Disabled,
            )
        } else if deploying {
            (
                "● 正在一键部署...".to_string(),
                StatusTone::Warn,
                "部署中...",
                false,
                PrimaryButtonStyle::Disabled,
            )
        } else if needs_reboot {
            (
                "● 请重启电脑完成部署".to_string(),
                StatusTone::Warn,
                "重启后自动继续",
                false,
                PrimaryButtonStyle::Disabled,
            )
        } else if input.stopping {
            (
                "● 正在停止...".to_string(),
                StatusTone::Warn,
                "停止中...",
                false,
                PrimaryButtonStyle::Disabled,
            )
        } else if input.running {
            (
                "● 正在运行".to_string(),
                StatusTone::Ok,
                "停止服务",
                true,
                PrimaryButtonStyle::Stop,
            )
        } else if input.starting {
            (
                "● 正在启动...".to_string(),
                StatusTone::Warn,
                "启动中...",
                false,
                PrimaryButtonStyle::Disabled,
            )
        } else if failed && input.is_windows {
            let lbl = if input.needs_deploy {
                "重试一键部署"
            } else {
                "启动服务"
            };
            (
                "● 部署未完成 · 可重试".to_string(),
                StatusTone::Warn,
                lbl,
                true,
                PrimaryButtonStyle::Primary,
            )
        } else if input.needs_deploy && input.is_windows {
            (
                "○ 首次使用 · 待一键部署".to_string(),
                StatusTone::Neutral,
                "一键部署并启动",
                true,
                PrimaryButtonStyle::Primary,
            )
        } else {
            (
                "○ 未启动".to_string(),
                StatusTone::Neutral,
                "启动服务",
                true,
                PrimaryButtonStyle::Primary,
            )
        };

    let kindle_banner = if deploy_state == DeploymentState::Downloading {
        if let Some(ref p) = input.deployment.progress {
            format_download_progress(p)
        } else if !input.deployment.stage_message.is_empty() {
            input.deployment.stage_message.clone()
        } else {
            "正在下载并校验 Redroid 运行时包，请稍候...".to_string()
        }
    } else if deploying {
        if !input.deployment.stage_message.is_empty() {
            input.deployment.stage_message.clone()
        } else {
            "正在自动配置 WSL2 + Redroid 离线环境（免装 Docker Desktop），请稍候...".to_string()
        }
    } else if needs_reboot {
        "已开启 WSL2 并记录待续装状态，请重启 Windows 电脑以自动完成部署".to_string()
    } else if failed && !input.running && input.is_windows {
        input
            .deployment
            .last_error
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                (!input.deployment.stage_message.is_empty())
                    .then(|| input.deployment.stage_message.clone())
            })
            .unwrap_or_else(|| "上次部署未完成，请检查上方提示后点击重试".to_string())
    } else if input.needs_deploy && !input.running && input.is_windows {
        "空白电脑零配置：点击「一键部署并启动」即可自动配置并启动阅读服务".to_string()
    } else if input.active_clients > 0 {
        format!("Kindle 已连接（{} 台设备正在看书）", input.active_clients)
    } else if input.running && input.is_windows && !input.fanqie_installed {
        "环境已就绪！点击「安装番茄小说」自动安装，再插上 Kindle 同步配置".to_string()
    } else if input.usb_mounted {
        if input.usb_net_ok {
            "已插上 Kindle，网络与配置已自动同步，点「安全弹出」后拔线即可看书".to_string()
        } else {
            "已插上 Kindle，配置已写入，正在等待服务启动完成...".to_string()
        }
    } else if input.running {
        "服务已就绪 · 在 Kindle 书架点「InkCast 番茄小说」即可连接".to_string()
    } else {
        "请先点击「启动服务」，插上 Kindle 数据线会自动配好网络".to_string()
    };

    let controls_active = input.running && !input.stopping;
    let fanqie_label = if input.running && input.is_windows && !input.fanqie_installed {
        "安装番茄小说"
    } else {
        "回到番茄小说"
    };
    let eject_label = if input.usb_mounted {
        "安全弹出 Kindle"
    } else {
        "未插入 Kindle USB"
    };
    let uninstall_enabled = !deploying && !input.starting && !input.stopping;

    PrimaryView {
        status_text,
        status_tone,
        toggle_label,
        toggle_enabled,
        toggle_style,
        gc16_enabled: controls_active,
        fanqie_label,
        fanqie_enabled: controls_active,
        eject_label,
        eject_enabled: input.usb_mounted,
        uninstall_enabled,
        kindle_banner,
    }
}

pub fn refresh_mode_label(live: &LiveSessionConfig) -> &'static str {
    let prof = RefreshProfile::from_u8(live.profile.load(Ordering::Relaxed));
    let lite = live.ultra_lite_y1.load(Ordering::Relaxed);
    match (prof, lite) {
        (RefreshProfile::Adaptive, true) => "阅读模式：极速省流",
        (RefreshProfile::Fast, _) => "阅读模式：极速翻页",
        (RefreshProfile::Crisp, _) => "阅读模式：精致图文",
        _ => "阅读模式：智能清晰",
    }
}

/// Cycle through the 4 reading refresh modes aligned with KPW4 HUD and log the transition.
pub fn cycle_refresh_mode(engine: &ServerEngine) -> &'static str {
    let prof = RefreshProfile::from_u8(engine.live_cfg.profile.load(Ordering::Relaxed));
    let lite = engine.live_cfg.ultra_lite_y1.load(Ordering::Relaxed);
    match (prof, lite) {
        (RefreshProfile::Adaptive, false) => {
            engine.live_cfg.set_profile(RefreshProfile::Adaptive);
            engine.live_cfg.set_ultra_lite_y1(true);
            engine.log("✓ 已切换：极速省流模式（Y1 黑白快翻）");
        }
        (RefreshProfile::Adaptive, true) => {
            engine.live_cfg.set_ultra_lite_y1(false);
            engine.live_cfg.set_profile(RefreshProfile::Fast);
            engine.log("✓ 已切换：极速翻页模式（Fast）");
        }
        (RefreshProfile::Fast, _) => {
            engine.live_cfg.set_ultra_lite_y1(false);
            engine.live_cfg.set_profile(RefreshProfile::Crisp);
            engine.log("✓ 已切换：精致图文模式（Crisp 16灰）");
        }
        _ => {
            engine.live_cfg.set_ultra_lite_y1(false);
            engine.live_cfg.set_profile(RefreshProfile::Adaptive);
            engine.log("✓ 已切换：智能清晰模式（DU4 清晰文字）");
        }
    }
    refresh_mode_label(&engine.live_cfg)
}

pub fn tone_preset_label(live: &LiveSessionConfig) -> &'static str {
    match TonePreset::from_u8(live.tone_preset.load(Ordering::Relaxed)) {
        TonePreset::DarkInvert => "画质色调：夜间反色",
        TonePreset::Standard => "画质色调：标准原色",
        TonePreset::Reading => "画质色调：阅读高对比",
    }
}

/// Cycle through the 3 tone presets (`Reading -> DarkInvert -> Standard -> Reading`).
pub fn cycle_tone_preset(engine: &ServerEngine) -> TonePreset {
    let cur = TonePreset::from_u8(engine.live_cfg.tone_preset.load(Ordering::Relaxed));
    let next = match cur {
        TonePreset::Reading => TonePreset::DarkInvert,
        TonePreset::DarkInvert => TonePreset::Standard,
        TonePreset::Standard => TonePreset::Reading,
    };
    engine.apply_tone_preset(next);
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineConfig;

    fn base_input<'a>(deployment: &'a DeploymentStatus) -> UiPrimaryInput<'a> {
        UiPrimaryInput {
            deployment,
            running: false,
            starting: false,
            stopping: false,
            needs_deploy: false,
            fanqie_installed: true,
            active_clients: 0,
            usb_mounted: false,
            usb_net_ok: false,
            is_windows: true,
        }
    }

    #[test]
    fn format_download_progress_formats_percent_and_retries() {
        let p1 = DownloadProgress {
            downloaded_bytes: 350 * 1024 * 1024,
            total_bytes: Some(1000 * 1024 * 1024),
            attempt: 1,
            max_attempts: 3,
        };
        assert_eq!(
            format_download_progress(&p1),
            "正在下载运行时包：350.0 / 1000.0 MB (35%)"
        );

        let p2 = DownloadProgress {
            downloaded_bytes: 128 * 1024 * 1024,
            total_bytes: Some(512 * 1024 * 1024),
            attempt: 2,
            max_attempts: 3,
        };
        assert_eq!(
            format_download_progress(&p2),
            "正在下载运行时包：128.0 / 512.0 MB (25%) · 第 2/3 次重试"
        );

        let p3 = DownloadProgress {
            downloaded_bytes: 42 * 1024 * 1024,
            total_bytes: None,
            attempt: 3,
            max_attempts: 3,
        };
        assert_eq!(
            format_download_progress(&p3),
            "正在下载运行时包：已下载 42.0 MB · 第 3/3 次重试"
        );
    }

    #[test]
    fn primary_view_maps_deployment_and_runtime_states() {
        // First-time Windows deploy
        let idle = DeploymentStatus::default();
        let mut inp = base_input(&idle);
        inp.needs_deploy = true;
        let v = compute_primary_view(&inp);
        assert_eq!(v.toggle_label, "一键部署并启动");
        assert!(v.toggle_enabled);
        assert!(v.uninstall_enabled);
        assert_eq!(v.toggle_style, PrimaryButtonStyle::Primary);

        // Downloading with structured progress
        let dl = DeploymentStatus {
            state: DeploymentState::Downloading,
            progress: Some(DownloadProgress {
                downloaded_bytes: 445 * 1024 * 1024,
                total_bytes: Some(890 * 1024 * 1024),
                attempt: 1,
                max_attempts: 3,
            }),
            stage_message: "downloading".into(),
            last_error: None,
        };
        let v_dl = compute_primary_view(&base_input(&dl));
        assert_eq!(v_dl.status_text, "● 正在下载运行时包...");
        assert!(!v_dl.toggle_enabled);
        assert!(!v_dl.uninstall_enabled);
        assert!(v_dl.kindle_banner.contains("445.0 / 890.0 MB (50%)"));

        // NeedsReboot
        let reboot = DeploymentStatus::stage(DeploymentState::NeedsReboot, "reboot");
        let v_rb = compute_primary_view(&base_input(&reboot));
        assert_eq!(v_rb.toggle_label, "重启后自动继续");
        assert!(!v_rb.toggle_enabled);
        assert!(v_rb.uninstall_enabled);

        // Failed allows retry
        let failed = DeploymentStatus::stage(DeploymentState::Failed, "部署失败: 磁盘空间不足");
        let mut f_inp = base_input(&failed);
        f_inp.needs_deploy = true;
        let v_fail = compute_primary_view(&f_inp);
        assert_eq!(v_fail.toggle_label, "重试一键部署");
        assert!(v_fail.toggle_enabled);
        assert!(v_fail.kindle_banner.contains("磁盘空间不足"));

        // Running with missing Fanqie on Windows + mounted Kindle USB
        let mut run_inp = base_input(&idle);
        run_inp.running = true;
        run_inp.fanqie_installed = false;
        run_inp.usb_mounted = true;
        run_inp.usb_net_ok = true;
        let v_run = compute_primary_view(&run_inp);
        assert_eq!(v_run.toggle_label, "停止服务");
        assert_eq!(v_run.toggle_style, PrimaryButtonStyle::Stop);
        assert_eq!(v_run.fanqie_label, "安装番茄小说");
        assert!(v_run.fanqie_enabled);
        assert!(v_run.gc16_enabled);
        assert_eq!(v_run.eject_label, "安全弹出 Kindle");
        assert!(v_run.eject_enabled);
        assert!(v_run.uninstall_enabled);

        // Running on Linux does not prompt Fanqie install button label
        run_inp.is_windows = false;
        let v_linux = compute_primary_view(&run_inp);
        assert_eq!(v_linux.fanqie_label, "回到番茄小说");
        assert!(v_linux.kindle_banner.contains("已插上 Kindle"));
    }

    #[test]
    fn cycle_refresh_mode_and_tone_preset_loop_cleanly() {
        let eng = ServerEngine::new(EngineConfig::default());
        assert_eq!(refresh_mode_label(&eng.live_cfg), "阅读模式：智能清晰");
        assert_eq!(cycle_refresh_mode(&eng), "阅读模式：极速省流");
        assert_eq!(cycle_refresh_mode(&eng), "阅读模式：极速翻页");
        assert_eq!(cycle_refresh_mode(&eng), "阅读模式：精致图文");
        assert_eq!(cycle_refresh_mode(&eng), "阅读模式：智能清晰");

        assert_eq!(tone_preset_label(&eng.live_cfg), "画质色调：阅读高对比");
        assert_eq!(cycle_tone_preset(&eng), TonePreset::DarkInvert);
        assert_eq!(tone_preset_label(&eng.live_cfg), "画质色调：夜间反色");
        assert_eq!(cycle_tone_preset(&eng), TonePreset::Standard);
        assert_eq!(tone_preset_label(&eng.live_cfg), "画质色调：标准原色");
        assert_eq!(cycle_tone_preset(&eng), TonePreset::Reading);
        assert_eq!(tone_preset_label(&eng.live_cfg), "画质色调：阅读高对比");
    }
}
