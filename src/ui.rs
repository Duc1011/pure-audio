use crate::audio::devices::{
    has_pending_recovery_state, recover_from_previous_crash, scan_audio_topology,
    write_unique_corrupt_backup, AudioDeviceInfo, AudioTopology,
};
use crate::audio::wasapi_engine::{play_exclusive_test_chime, PureAudioEngine};
use crate::dsp::fir_eq::{compute_eq_curve_db, parse_autoeq_txt, EqPreset};
use crate::dsp::{DspSettings, SharedDspControl};
use crate::player::{
    d1_confirmation_covers_prompt, probe_d1_volume_safety, probe_track, scan_folder_tracks,
    D1VolumeConfirmation, DirectPlayMode, DirectPlayerEngine, PlaybackStatus, PlayerSnapshot,
    StartOptions, TrackInfo, SUPPORTED_AUDIO_EXTENSIONS,
};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Windows 11 Native (WinUI 3 / Fluent Dark) Palette
const BG_CANVAS: egui::Color32 = egui::Color32::from_rgb(32, 32, 32); // #202020
const CARD_BG: egui::Color32 = egui::Color32::from_rgb(43, 43, 43); // #2B2B2B
const CARD_INNER_BG: egui::Color32 = egui::Color32::from_rgb(50, 50, 50); // #323232
const PLOT_BG: egui::Color32 = egui::Color32::from_rgb(26, 26, 26); // #1A1A1A
const FOOTER_BG: egui::Color32 = egui::Color32::from_rgb(28, 28, 28); // #1C1C1C
const CARD_BORDER: egui::Color32 = egui::Color32::from_rgb(58, 58, 58); // #3A3A3A
const DIVIDER: egui::Color32 = egui::Color32::from_rgb(53, 53, 53); // #353535
const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(243, 243, 243); // #F3F3F3
const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(166, 166, 166); // #A6A6A6
const ACCENT: egui::Color32 = egui::Color32::from_rgb(96, 205, 255); // #60CDFF
const ACCENT_HOVER: egui::Color32 = egui::Color32::from_rgb(118, 213, 255); // #76D5FF
const ACCENT_SUBTLE_BG: egui::Color32 = egui::Color32::from_rgb(30, 52, 64); // #1E3440
const ACCENT_DARK_TEXT: egui::Color32 = egui::Color32::from_rgb(20, 20, 20); // #141414
const STATUS_GREEN: egui::Color32 = egui::Color32::from_rgb(108, 203, 95); // #6CCB5F
const AMBER: egui::Color32 = egui::Color32::from_rgb(224, 168, 46); // #E0A82E
const AMBER_INFOBAR_BG: egui::Color32 = egui::Color32::from_rgb(67, 53, 25); // #433519
const AMBER_INFOBAR_BORDER: egui::Color32 = egui::Color32::from_rgb(107, 84, 38); // #6B5426
const AMBER_TEXT: egui::Color32 = egui::Color32::from_rgb(254, 243, 199);
const RED_LED: egui::Color32 = egui::Color32::from_rgb(255, 107, 107); // #FF6B6B
const RED_INFOBAR_BG: egui::Color32 = egui::Color32::from_rgb(68, 39, 38); // #442726

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppTab {
    SystemWide,
    DirectPlayer,
}

fn default_direct_mode() -> DirectPlayMode {
    DirectPlayMode::BitPerfect
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub dsp: DspSettings,
    pub selected_headphone_id: Option<String>,
    #[serde(default = "default_direct_mode")]
    pub direct_mode: DirectPlayMode,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            dsp: DspSettings::default(),
            selected_headphone_id: None,
            direct_mode: default_direct_mode(),
        }
    }
}

fn legacy_config_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("pure_audio_config.json")))
}

fn config_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("PureAudio").join("config.json");
        }
    }
    legacy_config_path().unwrap_or_else(|| PathBuf::from("pure_audio_config.json"))
}

/// Loads the saved settings. When the settings file exists but cannot be used, returns the defaults
/// and a warning.
fn load_config_from(
    path: &std::path::Path,
    legacy: Option<PathBuf>,
) -> (AppConfig, Option<String>) {
    let problem = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<AppConfig>(&bytes) {
            Ok(cfg) => return (cfg, None),
            // Copy the file now: the next save overwrites it.
            Err(e) => match write_unique_corrupt_backup(path, &bytes) {
                Ok(backup) => format!(
                    "Tệp cấu hình bị hỏng ({e}). Bản sao của tệp: {}.",
                    backup.display()
                ),
                Err(backup_err) => format!(
                    "Tệp cấu hình {} bị hỏng ({e}) và không sao lưu được ({backup_err}). Thay đổi cài đặt sẽ ghi đè tệp này.",
                    path.display()
                ),
            },
        },
        // Settings from versions that kept them next to the program are only taken over while there
        // is no config.json. Later they are out of date, and their volume may be far too loud.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let legacy_config = legacy
                .filter(|legacy_path| legacy_path != path)
                .and_then(|legacy_path| std::fs::read(legacy_path).ok())
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            return (legacy_config.unwrap_or_default(), None);
        }
        Err(e) => format!(
            "Không đọc được tệp cấu hình {} ({e}). Thay đổi cài đặt sẽ ghi đè tệp này.",
            path.display()
        ),
    };
    let defaults = AppConfig::default();
    let warning = format!(
        "{problem} App đang dùng cài đặt mặc định, âm lượng {:.0}%. Hãy kiểm tra lại âm lượng trước khi phát.",
        defaults.dsp.volume_percent
    );
    (defaults, Some(warning))
}

fn config_tmp_path(path: &std::path::Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

#[cfg(windows)]
fn atomic_replace_file(tmp: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    let tmp_w: Vec<u16> = tmp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let ok = unsafe {
        MoveFileExW(
            tmp_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(format!(
            "Failed to replace {} with {}: {}",
            dst.display(),
            tmp.display(),
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace_file(tmp: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::rename(tmp, dst).map_err(|e| {
        format!(
            "Failed to replace {} with {}: {e}",
            dst.display(),
            tmp.display()
        )
    })
}

fn save_config_to(path: &std::path::Path, cfg: &AppConfig) -> Result<(), String> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create config dir {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("Failed to serialize config: {e}"))?;
    let tmp = config_tmp_path(path);
    let write_res = (|| -> Result<(), String> {
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| format!("Failed to create temp config {}: {e}", tmp.display()))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("Failed to write temp config {}: {e}", tmp.display()))?;
        f.flush()
            .map_err(|e| format!("Failed to flush temp config {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("Failed to sync temp config {}: {e}", tmp.display()))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = atomic_replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn save_config(cfg: &AppConfig, dirty: &mut bool, error: &mut Option<String>, last: &mut Instant) {
    let path = config_path();
    finish_config_save(save_config_to(&path, cfg), dirty, error, last);
}

fn finish_config_save(
    result: Result<(), String>,
    dirty: &mut bool,
    error: &mut Option<String>,
    last: &mut Instant,
) {
    *last = Instant::now();
    *dirty = result.is_err();
    *error = result.err().map(|e| format!("Không lưu được cấu hình, sẽ thử lại: {e}"));
}

fn remember_recovery_warning(current: &mut Option<String>, detail: String) {
    match current {
        Some(old) if !old.contains(&detail) => {
            old.push('\n');
            old.push_str(&detail);
        }
        None => *current = Some(detail),
        _ => {}
    }
}

fn is_recovery_warning_msg(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("cảnh báo")
        || lower.contains("chưa khôi phục")
        || lower.contains("chưa xóa được")
        || lower.contains("một phần")
}

pub fn install_vietnamese_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_ui".to_owned(), egui::FontData::from_owned(bytes));
            if let Some(vec) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                vec.insert(0, "win_ui".to_owned());
            }
            if let Some(vec) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                vec.push("win_ui".to_owned());
            }
            ctx.set_fonts(fonts);
            return;
        }
    }
}

#[derive(Clone)]
struct PendingD1Confirm {
    track_idx: usize,
    options: StartOptions,
    device_id: String,
    device_name: String,
    warning: String,
    confirmation: D1VolumeConfirmation,
}

pub struct PureAudioApp {
    config: AppConfig,
    topology: Option<AudioTopology>,
    dsp_control: Arc<SharedDspControl>,
    engine: Option<PureAudioEngine>,
    active_tab: AppTab,
    direct_player: Option<DirectPlayerEngine>,
    playlist: Vec<TrackInfo>,
    current_track_idx: Option<usize>,
    seek_drag_secs: Option<f64>,
    seek_drag_track_idx: Option<usize>,
    pending_d1_confirm: Option<PendingD1Confirm>,
    status_msg: String,
    error_msg: Option<String>,
    recovery_warning: Option<String>,
    scan_error: Option<String>,
    config_dirty: bool,
    config_error: Option<String>,
    chime: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    last_config_edit: Instant,
    last_scan: Instant,
    active_format_str: Option<String>,
}

impl Drop for PureAudioApp {
    fn drop(&mut self) {
        self.stop_system_engine();
        self.stop_direct_player();
        self.flush_config_if_dirty(true);
    }
}

impl PureAudioApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_vietnamese_fonts(&cc.egui_ctx);
        Self::apply_studio_theme(&cc.egui_ctx);

        let recovered_msg = recover_from_previous_crash();
        let (mut config, config_warning) =
            load_config_from(&config_path(), legacy_config_path());
        let (topology, scan_error) = match scan_audio_topology() {
            Ok(topo) => (Some(topo), None),
            Err(e) => (
                None,
                Some(format!("Không quét được thiết bị âm thanh: {e}")),
            ),
        };
        if config.selected_headphone_id.is_none() {
            config.selected_headphone_id = topology
                .as_ref()
                .and_then(|t| t.preferred_headphone_id.clone());
        }

        let dsp_control = SharedDspControl::new(config.dsp.clone());
        let pending_recovery = has_pending_recovery_state();
        let (status_msg, recovery_warning) = match recovered_msg {
            Some(msg) if pending_recovery || is_recovery_warning_msg(&msg) => (
                "Sẵn sàng — còn cảnh báo khôi phục cần kiểm tra".into(),
                Some(msg),
            ),
            Some(msg) => (msg, None),
            None if pending_recovery => (
                "Sẵn sàng — còn trạng thái khôi phục Tab 1 chưa xử lý".into(),
                Some(
                    "Cảnh báo: đang còn tệp khôi phục Tab 1 (recovery_state.json) chưa xử lý xong."
                        .into(),
                ),
            ),
            None => (
                "Sẵn sàng kích hoạt đường truyền 64-bit Exclusive".into(),
                None,
            ),
        };

        Self {
            config,
            topology,
            dsp_control,
            engine: None,
            active_tab: AppTab::SystemWide,
            direct_player: None,
            playlist: Vec::new(),
            current_track_idx: None,
            seek_drag_secs: None,
            seek_drag_track_idx: None,
            pending_d1_confirm: None,
            status_msg,
            error_msg: config_warning,
            recovery_warning,
            scan_error,
            config_dirty: false,
            config_error: None,
            chime: None,
            last_config_edit: Instant::now(),
            last_scan: Instant::now(),
            active_format_str: None,
        }
    }

    fn apply_studio_theme(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.scroll = egui::style::ScrollStyle {
            floating: true,
            bar_width: 6.0,
            floating_width: 4.0,
            bar_inner_margin: 4.0,
            bar_outer_margin: 2.0,
            ..egui::style::ScrollStyle::floating()
        };
        style.visuals = egui::Visuals::dark();
        style.visuals.slider_trailing_fill = true;
        style.visuals.window_fill = BG_CANVAS;
        style.visuals.panel_fill = BG_CANVAS;
        style.visuals.extreme_bg_color = PLOT_BG;
        style.visuals.widgets.noninteractive.bg_fill = CARD_BG;
        style.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, CARD_BORDER);
        style.visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT_MUTED);
        style.visuals.widgets.inactive.bg_fill = CARD_INNER_BG;
        style.visuals.widgets.inactive.weak_bg_fill = CARD_INNER_BG;
        style.visuals.widgets.inactive.bg_stroke =
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(69, 69, 69));
        style.visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT_PRIMARY);
        style.visuals.widgets.inactive.rounding = egui::Rounding::same(4.0);
        style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(60, 60, 60);
        style.visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(60, 60, 60);
        style.visuals.widgets.hovered.bg_stroke =
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(84, 84, 84));
        style.visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, TEXT_PRIMARY);
        style.visuals.widgets.hovered.rounding = egui::Rounding::same(4.0);
        style.visuals.widgets.active.bg_fill = ACCENT;
        style.visuals.widgets.active.weak_bg_fill = ACCENT;
        style.visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ACCENT_DARK_TEXT);
        style.visuals.widgets.active.rounding = egui::Rounding::same(4.0);
        style.visuals.selection.bg_fill = ACCENT;
        style.visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT_HOVER);
        ctx.set_style(style);
    }

    fn studio_card() -> egui::Frame {
        egui::Frame::none()
            .fill(CARD_BG)
            .stroke(egui::Stroke::new(1.0_f32, CARD_BORDER))
            .rounding(8.0)
            .inner_margin(egui::Margin::same(14.0))
    }

    fn refresh_topology(&mut self) {
        self.apply_device_scan(scan_audio_topology());
    }

    fn apply_device_scan(&mut self, result: Result<AudioTopology, String>) {
        // An automatic rescan must not dismiss a playback or restoration warning.
        self.last_scan = Instant::now();
        match result {
            Ok(topo) => {
                if self.config.selected_headphone_id.is_none() {
                    self.config.selected_headphone_id = topo.preferred_headphone_id.clone();
                }
                self.topology = Some(topo);
                self.scan_error = None;
                if let Some(ref pending) = self.pending_d1_confirm {
                    let cur_id = self.selected_headphone().map(|d| d.id.as_str());
                    if cur_id != Some(pending.device_id.as_str()) {
                        self.pending_d1_confirm = None;
                        self.status_msg =
                            "Thiết bị xuất đã thay đổi sau khi quét lại — đã hủy xác nhận D1 cũ"
                                .into();
                    }
                }
            }
            Err(e) => {
                self.scan_error = Some(format!("Không quét được thiết bị âm thanh: {e}"));
            }
        }
    }

    fn selected_headphone(&self) -> Option<&AudioDeviceInfo> {
        let topo = self.topology.as_ref()?;
        if let Some(ref sel) = self.config.selected_headphone_id {
            if let Some(dev) = topo
                .render_devices
                .iter()
                .find(|d| &d.id == sel && !d.is_virtual_cable)
            {
                return Some(dev);
            }
        }
        topo.preferred_headphone_id.as_ref().and_then(|id| {
            topo.render_devices
                .iter()
                .find(|d| &d.id == id && !d.is_virtual_cable)
        })
    }

    fn retry_recovery(&mut self) {
        if self.engine.is_some() || self.direct_player.is_some() || self.chime.is_some() {
            self.status_msg = "Hãy dừng phát âm thanh trước khi thử khôi phục.".into();
            return;
        }
        let msg = recover_from_previous_crash();
        if has_pending_recovery_state() {
            let detail = msg.unwrap_or_else(|| {
                "Cảnh báo: đang còn tệp khôi phục Tab 1 (recovery_state.json) chưa xử lý xong."
                    .into()
            });
            remember_recovery_warning(&mut self.recovery_warning, detail);
            self.status_msg = "Chưa khôi phục xong — vẫn còn cảnh báo khôi phục".into();
        } else {
            self.recovery_warning = None;
            self.status_msg =
                msg.unwrap_or_else(|| "Đã hoàn tất khôi phục thiết bị & âm lượng".into());
            self.refresh_topology();
        }
    }

    fn stop_system_engine(&mut self) -> Option<String> {
        if let Some(mut eng) = self.engine.take() {
            let stop_warning = eng.stop();
            self.active_format_str = None;
            return stop_warning;
        }
        None
    }

    fn stop_direct_player(&mut self) {
        if let Some(mut player) = self.direct_player.take() {
            player.stop();
        }
        self.seek_drag_secs = None;
        self.seek_drag_track_idx = None;
        self.pending_d1_confirm = None;
    }

    fn toggle_optimizer(&mut self) {
        if self.chime.is_some() {
            self.status_msg = "Đang kiểm tra Exclusive, vui lòng đợi.".into();
            return;
        }
        if self.engine.is_some() {
            let stop_warning = self.stop_system_engine();
            if let Some(warn) = stop_warning {
                remember_recovery_warning(&mut self.recovery_warning, warn);
                self.error_msg = None;
                self.status_msg = "Đã dừng âm thanh — còn cảnh báo khôi phục".into();
            } else {
                if !has_pending_recovery_state() {
                    self.recovery_warning = None;
                }
                self.error_msg = None;
                self.status_msg = "Đã tắt — Khôi phục loa mặc định Windows".into();
            }
            self.refresh_topology();
            return;
        }

        // Validate Tab 1 preconditions BEFORE stopping active Tab 2 playback.
        self.refresh_topology();
        let Some(ref topo) = self.topology else {
            self.error_msg = Some("Không tìm thấy thiết bị âm thanh.".into());
            return;
        };

        let Some(cable_in) = topo.cable_input_id.clone() else {
            self.error_msg = Some(
                "Chưa cài VB-Cable để gom âm thanh toàn hệ thống. Bấm 'Cài VB-Cable' ở cột trái.".into(),
            );
            return;
        };

        let Some(hp_id) = self.selected_headphone().map(|d| d.id.clone()) else {
            self.error_msg = Some(
                "Không tìm thấy tai nghe dây (Realtek Headphones). Hãy cắm tai nghe vào cổng 3.5mm và quét lại.".into(),
            );
            return;
        };

        let cable_out = topo.cable_output_id.clone();
        let prev_default = topo.default_render_id.clone().filter(|id| id != &cable_in);

        // Never change endpoint volume under an active direct stream.
        // With no direct stream, start() can retry recovery as usual.
        if self.direct_player.is_some() && has_pending_recovery_state() {
            self.recovery_warning.get_or_insert_with(||
                "Còn phiên cần khôi phục. Hãy dừng phát trực tiếp trước khi thử lại Tab 1.".into()
            );
            return;
        }
        // Mutual exclusion: stop Tab 2 direct player only after preconditions pass.
        self.stop_direct_player();

        match PureAudioEngine::start(
            &cable_in,
            cable_out.as_deref(),
            &hp_id,
            prev_default,
            Arc::clone(&self.dsp_control),
        ) {
            Ok(eng) => {
                let rate_str = if eng.negotiated_format.sample_rate % 1000 == 0 {
                    format!("{} kHz", eng.negotiated_format.sample_rate / 1000)
                } else {
                    format!("{:.1} kHz", eng.negotiated_format.sample_rate as f32 / 1000.0)
                };
                let fmt_str = format!(
                    "{}-bit / {} Exclusive",
                    eng.negotiated_format.valid_bits, rate_str
                );
                self.active_format_str = Some(fmt_str);
                let vol_note = if eng.hw_vol_verified {
                    "HW Vol 100% đã xác minh"
                } else if eng.hw_vol_partial {
                    "HW Vol chỉnh một phần (có thiết bị mute/chưa xác minh)"
                } else {
                    "Giữ nguyên âm lượng/mute phần cứng"
                };
                self.status_msg = format!("Pure 64-bit DSP + WASAPI Exclusive ({vol_note})");
                self.engine = Some(eng);
                self.error_msg = None;
                self.recovery_warning = None;
            }
            Err(e) => {
                if has_pending_recovery_state() {
                    remember_recovery_warning(&mut self.recovery_warning, e);
                    self.error_msg = None;
                    self.status_msg = "Không thể bật Tab 1 — còn cảnh báo khôi phục".into();
                } else {
                    self.error_msg = Some(e);
                    self.status_msg = "Không thể bật Tab 1".into();
                }
            }
        }
    }

    fn sync_dsp_live(&mut self) {
        self.dsp_control.update_settings(self.config.dsp.clone());
        self.config_dirty = true;
        self.last_config_edit = Instant::now();
    }

    fn flush_config_if_dirty(&mut self, force: bool) {
        let delay = if self.config_error.is_some() { 2000 } else { 300 };
        if self.config_dirty
            && (force || self.last_config_edit.elapsed() >= Duration::from_millis(delay))
        {
            save_config(&self.config, &mut self.config_dirty, &mut self.config_error, &mut self.last_config_edit);
        }
    }

    fn add_audio_files(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("Âm thanh Hi-Res", SUPPORTED_AUDIO_EXTENSIONS)
            .pick_files()
        {
            let mut added = 0usize;
            let mut failed: Vec<String> = Vec::new();
            for path in paths {
                if self.playlist.iter().any(|t| t.path == path) {
                    continue;
                }
                match probe_track(&path) {
                    Ok(info) => {
                        self.playlist.push(info);
                        added += 1;
                    }
                    Err(e) => {
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("file");
                        failed.push(format!("{name}: {e}"));
                    }
                }
            }
            if failed.is_empty() {
                self.error_msg = None;
            } else {
                self.error_msg = Some(format!(
                    "Không đọc được {} file: {}",
                    failed.len(),
                    failed.join(" | ")
                ));
            }
            if added > 0 {
                self.status_msg = format!("Đã thêm {added} bài vào danh sách phát");
            }
        }
    }

    fn add_audio_folder(&mut self) {
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
            let found = scan_folder_tracks(&dir);
            let mut added = 0usize;
            for info in found {
                if !self.playlist.iter().any(|t| t.path == info.path) {
                    self.playlist.push(info);
                    added += 1;
                }
            }
            if added > 0 {
                self.error_msg = None;
                self.status_msg = format!(
                    "Đã quét và thêm {added} bài từ thư mục '{}'",
                    dir.file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                );
            } else {
                self.status_msg = "Không tìm thấy file nhạc mới trong thư mục đã chọn".into();
            }
        }
    }

    fn clear_playlist(&mut self) {
        self.stop_direct_player();
        self.playlist.clear();
        self.current_track_idx = None;
        self.seek_drag_secs = None;
        self.seek_drag_track_idx = None;
        self.pending_d1_confirm = None;
        self.status_msg = "Đã xóa danh sách phát".into();
    }

    fn play_track_at_with_options(&mut self, idx: usize, mut options: StartOptions) {
        if self.chime.is_some() {
            self.status_msg = "Đang kiểm tra Exclusive, vui lòng đợi.".into();
            return;
        }
        let Some(track_path) = self.playlist.get(idx).map(|t| t.path.clone()) else {
            return;
        };

        // Validate output device availability BEFORE stopping an active Tab 1 engine.
        // Note: D1 hardware volume safety probe still runs AFTER stop_system_engine()
        // so it reads the restored endpoint volume rather than Tab 1's 100%.
        if self.selected_headphone().is_none() {
            self.refresh_topology();
        }
        let Some((hp_id, hp_name)) = self
            .selected_headphone()
            .map(|d| (d.id.clone(), d.name.clone()))
        else {
            self.error_msg = Some(
                "Không tìm thấy thiết bị xuất Exclusive (tai nghe / DAC). Hãy cắm thiết bị và quét lại."
                    .into(),
            );
            return;
        };

        // Mutual exclusion: stop Tab 1 system-wide engine first.
        // Never jump into D1/Mode D if Tab 1 failed to restore hardware volume/default device
        // or if recovery_state.json is still pending on disk.
        let stop_warn = self.stop_system_engine();
        self.stop_direct_player();
        if let Some(warn) = stop_warn {
            remember_recovery_warning(&mut self.recovery_warning, warn);
            self.status_msg =
                "Đã dừng Tab 1 nhưng còn cảnh báo khôi phục — đã hủy mở Mode D".into();
            return;
        }
        if has_pending_recovery_state() {
            self.recovery_warning.get_or_insert_with(||
                "Đang còn trạng thái khôi phục Tab 1 chưa xử lý xong (recovery_state.json). Hãy khôi phục hoặc kiểm tra lại trước khi mở Mode D."
                    .into(),
            );
            self.status_msg = "Đã hủy mở Mode D do còn cảnh báo khôi phục Tab 1".into();
            return;
        }

        let mode = self.config.direct_mode;
        let prev_confirm = options.d1_confirmed_endpoint.clone();
        if mode == DirectPlayMode::BitPerfect {
            let needs_prompt = match prev_confirm {
                None => true,
                Some(ref conf) => conf.device_id != hp_id,
            };
            if needs_prompt {
                options.d1_confirmed_endpoint = None;
                if let Some(prompt) = probe_d1_volume_safety(&hp_id) {
                    self.current_track_idx = Some(idx);
                    self.pending_d1_confirm = Some(PendingD1Confirm {
                        track_idx: idx,
                        options,
                        device_id: prompt.device_id,
                        device_name: hp_name,
                        warning: prompt.warning,
                        confirmation: prompt.confirmation,
                    });
                    self.status_msg = "Chờ xác nhận an toàn âm lượng trước khi phát D1".into();
                    return;
                }
            }
        }

        self.pending_d1_confirm = None;
        match DirectPlayerEngine::start_track_with_options(
            &hp_id,
            &track_path,
            mode,
            Arc::clone(&self.dsp_control),
            options.clone(),
        ) {
            Ok(eng) => {
                self.current_track_idx = Some(idx);
                self.direct_player = Some(eng);
                let mode_str = match mode {
                    DirectPlayMode::BitPerfect => "D1 Bit-Perfect",
                    DirectPlayMode::DirectDsp => "D2 Direct Hi-Res DSP",
                };
                self.error_msg = None;
                self.status_msg = format!("Đang phát trực tiếp ({mode_str})");
            }
            Err(e) => {
                self.current_track_idx = Some(idx);
                if mode == DirectPlayMode::BitPerfect {
                    let e_lower = e.to_lowercase();
                    let is_safety_err = e_lower.contains("âm lượng")
                        || e_lower.contains("volume")
                        || e_lower.contains("an toàn")
                        || e_lower.contains("xác nhận");
                    if let Some(prompt) = probe_d1_volume_safety(&hp_id) {
                        let escalated = prev_confirm
                            .as_ref()
                            .is_none_or(|prev| !d1_confirmation_covers_prompt(prev, &prompt));
                        if is_safety_err || escalated {
                            let mut fresh_opts = options;
                            fresh_opts.d1_confirmed_endpoint = None;
                            self.pending_d1_confirm = Some(PendingD1Confirm {
                                track_idx: idx,
                                options: fresh_opts,
                                device_id: prompt.device_id,
                                device_name: hp_name,
                                warning: prompt.warning,
                                confirmation: prompt.confirmation,
                            });
                            self.error_msg = Some(e);
                            self.status_msg =
                                "Âm lượng/thiết bị đã thay đổi — cần xác nhận lại trước khi phát D1"
                                    .into();
                            return;
                        }
                    }
                }
                self.error_msg = Some(e);
                self.status_msg = "Không thể khởi chạy Mode D".into();
            }
        }
    }

    fn switch_direct_mode(&mut self, new_mode: DirectPlayMode) {
        if self.config.direct_mode == new_mode {
            return;
        }
        let restart_info = self.direct_player.as_ref().and_then(|p| {
            let snap = p.snapshot();
            if matches!(snap.status, PlaybackStatus::Playing | PlaybackStatus::Paused) {
                self.current_track_idx.map(|idx| {
                    (
                        idx,
                        StartOptions {
                            start_paused: snap.status == PlaybackStatus::Paused,
                            start_position_secs: snap.position_secs,
                            d1_confirmed_endpoint: None,
                        },
                    )
                })
            } else {
                None
            }
        });

        self.config.direct_mode = new_mode;
        save_config(&self.config, &mut self.config_dirty, &mut self.config_error, &mut self.last_config_edit);
        self.pending_d1_confirm = None;

        if let Some((idx, opts)) = restart_info {
            self.play_track_at_with_options(idx, opts);
        } else {
            self.error_msg = None;
            self.status_msg = match new_mode {
                DirectPlayMode::BitPerfect => "Đã chọn D1 (Bit-Perfect Native)".into(),
                DirectPlayMode::DirectDsp => "Đã chọn D2 (Direct Hi-Res DSP f64)".into(),
            };
        }
    }

    fn play_next_track(&mut self) {
        if self.playlist.is_empty() {
            return;
        }
        let next = match self.current_track_idx {
            Some(idx) if idx + 1 < self.playlist.len() => idx + 1,
            _ => {
                self.stop_direct_player();
                self.status_msg = "Đã đến cuối danh sách phát".into();
                return;
            }
        };
        self.play_track_at_with_options(next, StartOptions::default());
    }

    fn play_prev_track(&mut self) {
        if self.playlist.is_empty() {
            return;
        }
        if let Some(ref player) = self.direct_player {
            let snap = player.snapshot();
            if snap.position_secs > 3.0 {
                player.seek(0.0);
                self.seek_drag_secs = None;
                return;
            }
        }
        match self.current_track_idx {
            Some(idx) if idx > 0 => {
                self.play_track_at_with_options(idx - 1, StartOptions::default());
            }
            Some(0) => {
                if let Some(ref player) = self.direct_player {
                    player.seek(0.0);
                    self.seek_drag_secs = None;
                } else {
                    self.play_track_at_with_options(0, StartOptions::default());
                }
            }
            _ => self.play_track_at_with_options(0, StartOptions::default()),
        }
    }

    fn poll_direct_player_auto_advance(&mut self) {
        let Some((status, stream_err)) = self.direct_player.as_ref().map(|p| {
            let snap = p.snapshot();
            (snap.status, snap.error)
        }) else {
            return;
        };

        match decide_auto_advance(status, stream_err) {
            AutoAdvanceAction::None => {}
            AutoAdvanceAction::SurfaceErrorOnly { err } => {
                self.error_msg = Some(err);
            }
            AutoAdvanceAction::StopWithError { err, status_msg } => {
                self.error_msg = Some(err);
                self.stop_direct_player();
                self.status_msg = status_msg.into();
            }
            AutoAdvanceAction::StopSilently => {
                self.stop_direct_player();
            }
            AutoAdvanceAction::AdvanceOrFinish => {
                let next_idx = self.current_track_idx.map(|i| i + 1);
                self.stop_direct_player();
                if let Some(next) = next_idx {
                    if next < self.playlist.len() {
                        self.play_track_at_with_options(next, StartOptions::default());
                        return;
                    }
                }
                self.status_msg = "Đã phát hết danh sách nhạc".into();
            }
        }
    }

    fn format_rate_short(rate: u32) -> String {
        if rate == 0 {
            return "--".to_string();
        }
        if rate.is_multiple_of(1000) {
            format!("{}k", rate / 1000)
        } else {
            let s = format!("{:.1}", rate as f64 / 1000.0);
            format!("{}k", s.trim_end_matches(".0"))
        }
    }

    fn format_track_badge(track: &TrackInfo) -> String {
        if track.is_lossless && track.bits_per_sample > 0 && track.sample_rate > 0 {
            format!(
                "{}b/{} {}",
                track.bits_per_sample,
                Self::format_rate_short(track.sample_rate),
                track.codec
            )
        } else {
            track.codec.clone()
        }
    }

    fn format_mm_ss(secs: f64) -> String {
        if !secs.is_finite() || secs <= 0.0 {
            return "00:00".to_string();
        }
        let total = secs.floor() as u64;
        format!("{:02}:{:02}", total / 60, total % 60)
    }

    fn launch_vbcable_installer(&mut self) {
        let local_setup = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.join("VBCABLE_Setup_x64.exe")));
        let (target, ok_msg, err_prefix) = match local_setup {
            Some(ref path) if path.exists() => (
                path.to_string_lossy().into_owned(),
                "Đã mở bộ cài VBCABLE_Setup_x64.exe. Cài xong bấm 'Quét lại'.",
                "Không mở được VBCABLE_Setup_x64.exe",
            ),
            _ => (
                "https://vb-audio.com/Cable/".to_string(),
                "Đã mở trang tải VB-Cable (vb-audio.com/Cable). Cài xong bấm 'Quét lại'.",
                "Không mở được trình duyệt",
            ),
        };

        match Command::new("cmd")
            .args(["/C", "start", "", &target])
            .spawn()
        {
            Ok(_) => {
                self.error_msg = None;
                self.status_msg = ok_msg.into();
            }
            Err(e) => {
                self.error_msg = Some(format!("{err_prefix}: {e}"));
            }
        }
    }

    fn run_exclusive_chime_test(&mut self) {
        if self.chime.is_some() {
            self.status_msg = "Đang kiểm tra Exclusive, vui lòng đợi.".into();
            return;
        }
        let Some(hp_id) = self.selected_headphone().map(|d| d.id.clone()) else {
            self.error_msg = Some("Không tìm thấy tai nghe dây để test Exclusive.".into());
            return;
        };
        if self.engine.is_some() || self.direct_player.is_some() {
            self.error_msg = Some("Hãy tắt phát âm thanh trước khi test Exclusive trực tiếp.".into());
            return;
        }
        if has_pending_recovery_state() {
            self.recovery_warning.get_or_insert_with(|| "Cần hoàn tất khôi phục trước khi test.".into());
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("pureaudio-chime".into()).spawn(move || {
            let result = play_exclusive_test_chime(&hp_id).map(|fmt| fmt.description());
            let _ = tx.send(result);
        }) {
            Ok(_) => {
                self.chime = Some(rx);
                self.status_msg = "Đang kiểm tra WASAPI Exclusive…".into();
                self.error_msg = None;
            }
            Err(e) => self.error_msg = Some(format!("Không thể chạy kiểm tra: {e}")),
        }
    }

    fn poll_chime(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(rx) = &self.chime else { return };
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Luồng kiểm tra dừng bất thường".into()),
            Ok(result) => result,
        };
        self.chime = None;
        match result {
            Ok(fmt) => self.status_msg = format!("Test Exclusive OK: {fmt}"),
            Err(e) => {
                self.status_msg = "Test Exclusive thất bại".into();
                self.error_msg = Some(format!("Test Exclusive thất bại: {e}"));
            }
        }
    }

    fn import_autoeq_file(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("AutoEq ParametricEQ (.txt)", &["txt"])
            .pick_file()
        {
            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    let (preamp, bands) = parse_autoeq_txt(&content);
                    if bands.is_empty() {
                        self.error_msg = Some("File .txt không chứa bộ lọc AutoEq hợp lệ.".into());
                        return;
                    }
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("AutoEq")
                        .to_string();
                    self.config.dsp.preset = EqPreset::Custom;
                    self.config.dsp.preamp_db = preamp;
                    self.config.dsp.custom_bands = bands;
                    self.config.dsp.custom_profile_name = Some(name.clone());
                    self.config.dsp.use_autoeq = true;
                    self.config.dsp.fir_eq_enabled = true;
                    self.sync_dsp_live();
                    self.error_msg = None;
                    self.status_msg = format!(
                        "Đã nạp '{name}' ({} dải lọc, Preamp {preamp:.1} dB)",
                        self.config.dsp.custom_bands.len()
                    );
                }
                Err(e) => {
                    self.error_msg = Some(format!("Không đọc được file: {e}"));
                }
            }
        }
    }

    /// Custom-painted flat WinUI 5-Bar Wave emblem matching `assets/PureAudio.ico`.
    fn draw_brand_emblem(ui: &mut egui::Ui, is_active: bool) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::hover());
        let p = ui.painter();
        let side_col = if is_active {
            ACCENT
        } else {
            ACCENT.gamma_multiply(0.75)
        };

        p.rect_filled(rect, 6.5, egui::Color32::from_rgb(38, 38, 38));
        p.rect_stroke(
            rect,
            6.5,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(62, 62, 62)),
        );

        let heights = [6.0_f32, 12.0, 18.0, 12.0, 6.0];
        let bar_w = 2.4_f32;
        let gap = 1.9_f32;
        let total_w = (heights.len() as f32) * bar_w + ((heights.len() - 1) as f32) * gap;
        let start_x = rect.center().x - total_w * 0.5;
        let cy = rect.center().y;

        for (i, &h) in heights.iter().enumerate() {
            let x = start_x + (i as f32) * (bar_w + gap);
            let bar = egui::Rect::from_min_max(
                egui::pos2(x, cy - h * 0.5),
                egui::pos2(x + bar_w, cy + h * 0.5),
            );
            let col = if i == 2 { TEXT_PRIMARY } else { side_col };
            p.rect_filled(bar, bar_w * 0.5, col);
        }
    }

    /// Flat Windows 11 style circular 1-Click Power button (`92 x 92`, no glow).
    fn draw_power_orb(&mut self, ui: &mut egui::Ui, is_active: bool) -> bool {
        let size = egui::vec2(92.0, 92.0);
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        let center = rect.center();
        let p = ui.painter();
        let hovered = resp.hovered();

        let (fill, ring_color, ring_w, icon_color) = if is_active {
            (
                if hovered {
                    egui::Color32::from_rgb(35, 62, 76)
                } else {
                    ACCENT_SUBTLE_BG
                },
                if hovered { ACCENT_HOVER } else { ACCENT },
                2.0_f32,
                egui::Color32::WHITE,
            )
        } else {
            (
                if hovered {
                    egui::Color32::from_rgb(48, 48, 48)
                } else {
                    egui::Color32::from_rgb(37, 37, 37)
                },
                if hovered {
                    ACCENT
                } else {
                    egui::Color32::from_rgb(78, 78, 78)
                },
                1.5_f32,
                if hovered { ACCENT } else { TEXT_PRIMARY },
            )
        };

        p.circle_filled(center, 42.0, fill);
        p.circle_stroke(center, 42.0, egui::Stroke::new(ring_w, ring_color));

        // Vector Power Symbol (broken circle arc + top vertical stem)
        let arc_r = 14.5_f32;
        let gap_angle = 0.58_f32;
        let start_a = -PI * 0.5 + gap_angle;
        let end_a = 1.5 * PI - gap_angle;
        let steps = 28;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = (i as f32) / (steps as f32);
            let a = start_a + t * (end_a - start_a);
            pts.push(egui::pos2(
                center.x + arc_r * a.cos(),
                center.y + arc_r * a.sin(),
            ));
        }
        p.add(egui::Shape::line(pts, egui::Stroke::new(2.6_f32, icon_color)));
        p.line_segment(
            [
                egui::pos2(center.x, center.y - arc_r - 3.0),
                egui::pos2(center.x, center.y - 1.5),
            ],
            egui::Stroke::new(2.6_f32, icon_color),
        );

        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        resp.clicked()
    }

    /// Authentic Windows 11 ToggleSwitch (`40 x 20`).
    fn draw_toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> bool {
        let desired = egui::vec2(40.0, 20.0);
        let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
        if resp.clicked() {
            *on = !*on;
        }
        let how_on = ui.ctx().animate_bool_responsive(resp.id, *on);
        let p = ui.painter();

        let r = rect.height() * 0.5;
        if *on {
            let fill = if resp.hovered() { ACCENT_HOVER } else { ACCENT };
            p.rect_filled(rect, r, fill);
            let knob_x = egui::lerp((rect.left() + r)..=(rect.right() - r), how_on);
            p.circle_filled(egui::pos2(knob_x, rect.center().y), 6.5, PLOT_BG);
        } else {
            p.rect_filled(rect, r, CARD_BG);
            p.rect_stroke(
                rect,
                r,
                egui::Stroke::new(
                    1.5_f32,
                    if resp.hovered() {
                        TEXT_PRIMARY
                    } else {
                        egui::Color32::from_rgb(138, 138, 138)
                    },
                ),
            );
            let knob_x = egui::lerp((rect.left() + r)..=(rect.right() - r), how_on);
            p.circle_filled(
                egui::pos2(knob_x, rect.center().y),
                6.0,
                egui::Color32::from_rgb(207, 207, 207),
            );
        }

        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.clicked()
    }

    /// Custom-painted 20 Hz - 20 kHz logarithmic EQ frequency response graph
    /// layered over a flat understated 64-band FFT spectrum analyzer.
    fn draw_eq_response_graph(&self, ui: &mut egui::Ui, is_active: bool, show_eq_curve: bool) {
        let screen_h = ui.ctx().screen_rect().height();
        let graph_h = ((screen_h - 620.0) * 0.16 + 116.0).clamp(116.0, 168.0);
        let desired = egui::vec2(ui.available_width(), graph_h);
        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let p = ui.painter();

        p.rect_filled(rect, 6.0, PLOT_BG);
        p.rect_stroke(rect, 6.0, egui::Stroke::new(1.0_f32, DIVIDER));

        let plot = rect.shrink2(egui::vec2(10.0, 10.0));
        let db_range = 8.0_f64;

        // Horizontal dB gridlines (+4, 0, -4 dB)
        for &db in &[-4.0_f64, 0.0, 4.0] {
            let norm_y = 0.5 - (db / (2.0 * db_range));
            let y = plot.top() + (norm_y as f32) * plot.height();
            let col = if db == 0.0 {
                egui::Color32::from_rgb(66, 66, 66)
            } else {
                egui::Color32::from_rgb(40, 40, 40)
            };
            p.line_segment(
                [egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)],
                egui::Stroke::new(1.0_f32, col),
            );
        }

        // Vertical log-frequency gridlines
        let log_min = 20.0_f64.log10();
        let log_max = 20000.0_f64.log10();
        let freq_markers = [(100.0_f64, "100 Hz"), (1000.0, "1 kHz"), (10000.0, "10 kHz")];
        for &(freq, _) in &freq_markers {
            let t = ((freq.log10() - log_min) / (log_max - log_min)) as f32;
            let x = plot.left() + t * plot.width();
            p.line_segment(
                [egui::pos2(x, plot.top()), egui::pos2(x, plot.bottom())],
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(40, 40, 40)),
            );
        }

        // Flat blue-gray 64-band FFT spectrum bars behind the EQ curve
        if is_active {
            let spectrum = self.dsp_control.telemetry.spectrum_snapshot();
            let num_bins = spectrum.len();
            if num_bins > 0 {
                let gap = 1.5_f32;
                let total_gap = gap * ((num_bins - 1) as f32);
                let bar_w = ((plot.width() - total_gap) / (num_bins as f32)).max(1.0);
                let base_bar = egui::Color32::from_rgb(74, 114, 138);
                for (i, &val) in spectrum.iter().enumerate() {
                    let amp = val.clamp(0.0, 1.0);
                    if amp <= 0.005 {
                        continue;
                    }
                    let bar_h = (amp * plot.height()).max(1.5);
                    let x = plot.left() + (i as f32) * (bar_w + gap);
                    let bar_rect = egui::Rect::from_min_max(
                        egui::pos2(x, plot.bottom() - bar_h),
                        egui::pos2(x + bar_w, plot.bottom()),
                    );
                    let bar_col = if show_eq_curve && self.config.dsp.ab_bypass {
                        AMBER.gamma_multiply(0.28 + 0.22 * amp)
                    } else {
                        base_bar.gamma_multiply(0.45 + 0.35 * amp)
                    };
                    p.rect_filled(bar_rect, 1.0, bar_col);

                    let cap_rect = egui::Rect::from_min_size(
                        egui::pos2(x, bar_rect.top()),
                        egui::vec2(bar_w, 1.5_f32.min(bar_h)),
                    );
                    let cap_col = if show_eq_curve && self.config.dsp.ab_bypass {
                        AMBER.gamma_multiply(0.65)
                    } else {
                        ACCENT.gamma_multiply(0.55)
                    };
                    p.rect_filled(cap_rect, 0.5, cap_col);
                }
            }
        }

        if show_eq_curve {
            let num_pts = 72usize;
            let freqs: Vec<f64> = (0..num_pts)
                .map(|i| {
                    let t = (i as f64) / ((num_pts - 1) as f64);
                    10.0_f64.powf(log_min + t * (log_max - log_min))
                })
                .collect();

            let eq_flat = self.config.dsp.ab_bypass || !self.config.dsp.fir_eq_enabled;
            let curve_db = if !eq_flat {
                let bands = self.config.dsp.active_combined_bands();
                compute_eq_curve_db(&bands, 48000.0, &freqs)
            } else {
                vec![0.0; num_pts]
            };

            let mut line_pts = Vec::with_capacity(num_pts);
            for (i, &db) in curve_db.iter().enumerate() {
                let tx = (i as f32) / ((num_pts - 1) as f32);
                let x = plot.left() + tx * plot.width();
                let clamped = db.clamp(-db_range, db_range);
                let ty = (0.5 - clamped / (2.0 * db_range)) as f32;
                let y = plot.top() + ty * plot.height();
                line_pts.push(egui::pos2(x, y));
            }

            let curve_color = if eq_flat {
                TEXT_MUTED
            } else if is_active {
                ACCENT
            } else {
                egui::Color32::from_rgb(138, 180, 204)
            };

            if !eq_flat {
                let mut mesh = egui::Mesh::default();
                let top_fill = curve_color.gamma_multiply(0.10);
                let bot_fill = egui::Color32::TRANSPARENT;
                for pt in &line_pts {
                    mesh.colored_vertex(*pt, top_fill);
                    mesh.colored_vertex(egui::pos2(pt.x, plot.bottom()), bot_fill);
                }
                for i in 0..(line_pts.len() - 1) {
                    let idx = (i * 2) as u32;
                    mesh.add_triangle(idx, idx + 1, idx + 2);
                    mesh.add_triangle(idx + 1, idx + 3, idx + 2);
                }
                p.add(egui::Shape::mesh(mesh));
            }

            p.add(egui::Shape::line(
                line_pts,
                egui::Stroke::new(1.8_f32, curve_color),
            ));
        }

        // Frequency axis labels
        for &(freq, label) in &freq_markers {
            let t = ((freq.log10() - log_min) / (log_max - log_min)) as f32;
            let x = plot.left() + t * plot.width();
            p.text(
                egui::pos2(x + 3.0, plot.bottom() - 1.0),
                egui::Align2::LEFT_BOTTOM,
                label,
                egui::FontId::proportional(9.5),
                TEXT_MUTED,
            );
        }

        if show_eq_curve && self.config.dsp.ab_bypass {
            p.text(
                egui::pos2(plot.left() + 4.0, plot.top() + 1.0),
                egui::Align2::LEFT_TOP,
                "BYPASS · ÂM GỐC (BÙ ÂM LƯỢNG)",
                egui::FontId::proportional(9.5),
                AMBER,
            );
        } else if !show_eq_curve {
            p.text(
                egui::pos2(plot.left() + 4.0, plot.top() + 1.0),
                egui::Align2::LEFT_TOP,
                "D1 BIT-PERFECT · TẮT TOÀN BỘ EQ & DSP (CHỈ HIỂN THỊ)",
                egui::FontId::proportional(9.5),
                TEXT_MUTED,
            );
        }
    }

    /// Custom WinUI studio slider with tick marks, scale labels, optional center-zero fill,
    /// click/drag snapping, and double-click reset.
    #[allow(clippy::too_many_arguments)]
    fn draw_studio_slider(
        ui: &mut egui::Ui,
        value: &mut f32,
        min: f32,
        max: f32,
        step: f32,
        center_zero: bool,
        fill_color: egui::Color32,
        ticks: &[(f32, &str)],
        highlight_tick: Option<f32>,
        reset_val: Option<f32>,
    ) -> bool {
        let mut changed = false;
        let desired = egui::vec2(ui.available_width(), 32.0);
        let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click_and_drag());
        let pad_x = 7.0_f32;
        let track_left = rect.left() + pad_x;
        let track_right = rect.right() - pad_x;
        let track_w = (track_right - track_left).max(1.0);
        let track_y = rect.top() + 8.0;
        let range = (max - min).max(f32::EPSILON);

        if resp.double_clicked() {
            if let Some(rv) = reset_val {
                if (*value - rv).abs() > 1e-4 {
                    *value = rv;
                    changed = true;
                }
            }
        } else if resp.dragged() || resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let t = ((pos.x - track_left) / track_w).clamp(0.0, 1.0);
                let mut next = min + t * range;
                if step > 0.0 {
                    next = (next / step).round() * step;
                }
                next = next.clamp(min, max);
                if center_zero && next.abs() < 0.05 {
                    next = 0.0;
                }
                if (next - *value).abs() > 1e-4 {
                    *value = next;
                    changed = true;
                }
            }
        }

        let p = ui.painter();
        let norm = ((*value - min) / range).clamp(0.0, 1.0);
        let thumb_x = track_left + norm * track_w;

        // Track background
        let track_rect = egui::Rect::from_min_max(
            egui::pos2(track_left, track_y - 2.0),
            egui::pos2(track_right, track_y + 2.0),
        );
        p.rect_filled(track_rect, 2.0, egui::Color32::from_rgb(56, 56, 56));

        // Active fill (center-zero or left-to-thumb)
        if center_zero {
            let zero_t = ((0.0 - min) / range).clamp(0.0, 1.0);
            let zero_x = track_left + zero_t * track_w;
            let (fx0, fx1) = if thumb_x >= zero_x {
                (zero_x, thumb_x)
            } else {
                (thumb_x, zero_x)
            };
            if fx1 - fx0 > 0.5 {
                let fill_rect = egui::Rect::from_min_max(
                    egui::pos2(fx0, track_y - 2.0),
                    egui::pos2(fx1, track_y + 2.0),
                );
                p.rect_filled(fill_rect, 2.0, fill_color);
            }
        } else if thumb_x - track_left > 0.5 {
            let fill_rect = egui::Rect::from_min_max(
                egui::pos2(track_left, track_y - 2.0),
                egui::pos2(thumb_x, track_y + 2.0),
            );
            p.rect_filled(fill_rect, 2.0, fill_color);
        }

        // Tick marks & scale labels
        let font = egui::FontId::monospace(9.0);
        let last_idx = ticks.len().saturating_sub(1);
        for (i, &(tick_val, tick_lbl)) in ticks.iter().enumerate() {
            let tt = ((tick_val - min) / range).clamp(0.0, 1.0);
            let tx = track_left + tt * track_w;
            let is_hi = highlight_tick.is_some_and(|h| (h - tick_val).abs() < 0.01);
            let tick_h = if is_hi { 6.0 } else { 4.0 };
            let tick_col = if is_hi {
                egui::Color32::from_rgb(176, 176, 176)
            } else {
                egui::Color32::from_rgb(88, 88, 88)
            };
            p.line_segment(
                [
                    egui::pos2(tx, track_y + 6.5),
                    egui::pos2(tx, track_y + 6.5 + tick_h),
                ],
                egui::Stroke::new(if is_hi { 1.4_f32 } else { 1.0_f32 }, tick_col),
            );
            let align = if i == 0 {
                egui::Align2::LEFT_TOP
            } else if i == last_idx {
                egui::Align2::RIGHT_TOP
            } else {
                egui::Align2::CENTER_TOP
            };
            let label_col = if is_hi {
                egui::Color32::from_rgb(168, 168, 168)
            } else {
                egui::Color32::from_rgb(122, 122, 122)
            };
            p.text(
                egui::pos2(tx, track_y + 13.5),
                align,
                tick_lbl,
                font.clone(),
                label_col,
            );
        }

        // Crisp WinUI circular thumb
        let active = resp.hovered() || resp.dragged();
        let outer_r = if active { 7.5 } else { 6.8 };
        let inner_r = if resp.dragged() {
            3.2
        } else if resp.hovered() {
            4.5
        } else {
            3.8
        };
        let thumb_c = egui::pos2(thumb_x, track_y);
        p.circle_filled(thumb_c, outer_r, egui::Color32::from_rgb(66, 66, 66));
        p.circle_stroke(
            thumb_c,
            outer_r,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(98, 98, 98)),
        );
        p.circle_filled(thumb_c, inner_r, fill_color);

        if active {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        changed
    }

    fn draw_tone_slider(
        ui: &mut egui::Ui,
        label: &str,
        value: &mut f32,
        accent: egui::Color32,
    ) -> bool {
        let display_val = if value.abs() < 0.05 { 0.0_f32 } else { *value };
        let val_color = if display_val.abs() > 0.05 {
            TEXT_PRIMARY
        } else {
            TEXT_MUTED
        };

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(label).size(11.5).color(TEXT_PRIMARY));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let txt = if display_val == 0.0 {
                    "0.0 dB".to_string()
                } else {
                    format!("{display_val:+.1} dB")
                };
                ui.label(
                    egui::RichText::new(txt)
                        .monospace()
                        .size(11.5)
                        .color(val_color),
                );
            });
        });

        const TONE_TICKS: &[(f32, &str)] = &[
            (-6.0, "-6"),
            (-3.0, "-3"),
            (0.0, "0"),
            (3.0, "+3"),
            (6.0, "+6 dB"),
        ];
        Self::draw_studio_slider(
            ui,
            value,
            -6.0,
            6.0,
            0.5,
            true,
            accent,
            TONE_TICKS,
            Some(0.0),
            Some(0.0),
        )
    }

    /// Flat segmented 32-LED stereo VU meter bar.
    fn draw_led_meter(ui: &mut egui::Ui, label: &str, peak: f32, rms: f32) {
        let peak_db = if peak > 1e-6 { 20.0 * peak.log10() } else { -60.0 };
        let rms_db = if rms > 1e-6 { 20.0 * rms.log10() } else { -60.0 };
        let norm_peak = ((peak_db + 60.0) / 60.0).clamp(0.0, 1.0);
        let norm_rms = ((rms_db + 60.0) / 60.0).clamp(0.0, 1.0);

        ui.horizontal(|ui| {
            ui.add_sized(
                [16.0, 10.0],
                egui::Label::new(
                    egui::RichText::new(label)
                        .monospace()
                        .strong()
                        .size(11.0)
                        .color(TEXT_MUTED),
                ),
            );
            let bar_w = (ui.available_width() - 68.0).max(80.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, 10.0), egui::Sense::hover());
            let p = ui.painter();

            let segments = 32usize;
            let gap = 2.0_f32;
            let seg_w =
                ((rect.width() - gap * ((segments - 1) as f32)) / (segments as f32)).max(2.0);
            let peak_segs = (norm_peak * (segments as f32)).round() as usize;
            let rms_segs = (norm_rms * (segments as f32)).round() as usize;

            for i in 0..segments {
                let x = rect.left() + (i as f32) * (seg_w + gap);
                let seg_rect = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top()),
                    egui::vec2(seg_w, rect.height()),
                );
                let frac = (i as f32) / (segments as f32);
                let led_color = if frac > 0.88 {
                    RED_LED
                } else if frac > 0.70 {
                    AMBER
                } else {
                    STATUS_GREEN
                };

                let fill = if i < rms_segs {
                    led_color
                } else if i < peak_segs {
                    led_color.gamma_multiply(0.55)
                } else {
                    egui::Color32::from_rgb(38, 38, 38)
                };
                p.rect_filled(seg_rect, 1.5, fill);
            }

            ui.add_sized(
                [58.0, 10.0],
                egui::Label::new(
                    egui::RichText::new(format!("{peak_db:>5.1} dB"))
                        .monospace()
                        .size(10.5)
                        .color(TEXT_MUTED),
                ),
            );
        });
    }

    /// Flat inset signal telemetry strip showing live In -> DSP -> Out chain & resampler status.
    fn draw_signal_telemetry_strip(&self, ui: &mut egui::Ui) {
        let (chain_txt, chain_color, badge_txt, badge_bg, badge_stroke, badge_fg, dot_col) =
            if let Some(ref eng) = self.engine {
                let (b_txt, b_bg, b_stroke, b_fg, d_col) = if eng.is_resampling() {
                    (
                        "SRC: Active (FFT f64)",
                        AMBER_INFOBAR_BG,
                        AMBER_INFOBAR_BORDER,
                        AMBER_TEXT,
                        AMBER,
                    )
                } else {
                    (
                        "SRC: Bypassed",
                        ACCENT_SUBTLE_BG,
                        ACCENT.gamma_multiply(0.45),
                        TEXT_PRIMARY,
                        STATUS_GREEN,
                    )
                };
                (
                    eng.signal_chain_summary(),
                    TEXT_PRIMARY,
                    b_txt,
                    b_bg,
                    b_stroke,
                    b_fg,
                    d_col,
                )
            } else {
                (
                    "Capture -- -> DSP -- (f64) -> Out -- Exclusive".to_string(),
                    TEXT_MUTED,
                    "Chưa kích hoạt",
                    CARD_BG,
                    DIVIDER,
                    TEXT_MUTED,
                    egui::Color32::from_rgb(112, 112, 112),
                )
            };

        egui::Frame::none()
            .fill(PLOT_BG)
            .stroke(egui::Stroke::new(1.0_f32, DIVIDER))
            .rounding(4.0)
            .inner_margin(egui::Margin::symmetric(8.0, 5.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    Self::draw_pill_badge(ui, badge_txt, badge_bg, badge_stroke, badge_fg, dot_col);
                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(chain_txt)
                                    .size(10.2)
                                    .color(chain_color),
                            )
                            .truncate(),
                        );
                    });
                });
            });
    }

    fn draw_dsp_settings_row(
        ui: &mut egui::Ui,
        title: &str,
        subtitle: &str,
        enabled: &mut bool,
    ) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(egui::RichText::new(title).size(12.5).color(TEXT_PRIMARY));
                ui.label(egui::RichText::new(subtitle).size(11.0).color(TEXT_MUTED));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Self::draw_toggle_switch(ui, enabled) {
                    changed = true;
                }
            });
        });
        changed
    }

    fn draw_signal_path_card(&self, ui: &mut egui::Ui, is_active: bool, has_vb_cable: bool) {
        let hp_name = self
            .selected_headphone()
            .map(|d| d.name.as_str())
            .unwrap_or("Chưa chọn tai nghe / DAC");

        Self::studio_card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Đường truyền tín hiệu")
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(6.0);

            let stages = [
                ("Ứng dụng Windows", is_active, false),
                ("VB-Audio Virtual Cable", is_active && has_vb_cable, false),
                ("Lõi DSP 64-bit Float", is_active, true),
                ("WASAPI Exclusive", is_active, false),
                (hp_name, true, false),
            ];

            for (idx, (label, lit, highlight)) in stages.iter().enumerate() {
                ui.horizontal(|ui| {
                    let (bar_rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 18.0), egui::Sense::hover());
                    if *highlight && is_active {
                        let accent_bar = egui::Rect::from_center_size(
                            bar_rect.center(),
                            egui::vec2(3.0, 14.0),
                        );
                        ui.painter().rect_filled(accent_bar, 1.5, ACCENT);
                    } else {
                        let dot_col = if *lit {
                            if is_active {
                                STATUS_GREEN
                            } else {
                                TEXT_MUTED
                            }
                        } else {
                            egui::Color32::from_rgb(84, 84, 84)
                        };
                        ui.painter().circle_filled(bar_rect.center(), 2.8, dot_col);
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(*label)
                                .size(11.8)
                                .color(if *lit { TEXT_PRIMARY } else { TEXT_MUTED }),
                        )
                        .truncate(),
                    );
                });
                if idx + 1 < stages.len() {
                    ui.label(
                        egui::RichText::new("  ↓")
                            .size(10.0)
                            .color(egui::Color32::from_rgb(100, 100, 100)),
                    );
                }
            }
        });
    }

    /// Authentic WinUI 3 Pivot Tabs with thin bottom underline indicator.
    fn draw_tab_switcher(&mut self, ui: &mut egui::Ui, sys_active: bool, direct_active: bool) {
        let tabs = [
            (AppTab::SystemWide, "Toàn hệ thống (1 chạm)", sys_active),
            (
                AppTab::DirectPlayer,
                "Phát trực tiếp (Mode D)",
                direct_active,
            ),
        ];

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            for (tab, label, is_live) in tabs {
                let selected = self.active_tab == tab;
                let font = egui::FontId::proportional(13.0);
                let fg = if selected {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                };
                let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
                let dot_space = if is_live { 12.0 } else { 0.0 };
                let desired = egui::vec2(galley.size().x + dot_space + 4.0, 32.0);
                let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
                let p = ui.painter();

                let text_fg = if !selected && resp.hovered() {
                    TEXT_PRIMARY
                } else {
                    fg
                };
                let start_x = rect.left() + 2.0;
                if is_live {
                    let dot_col = if tab == AppTab::DirectPlayer
                        && self.config.direct_mode == DirectPlayMode::DirectDsp
                    {
                        ACCENT
                    } else {
                        STATUS_GREEN
                    };
                    p.circle_filled(
                        egui::pos2(start_x + 3.0, rect.center().y - 1.0),
                        3.0,
                        dot_col,
                    );
                }
                p.galley(
                    egui::pos2(
                        start_x + dot_space,
                        rect.center().y - galley.size().y * 0.5 - 1.0,
                    ),
                    galley,
                    text_fg,
                );

                if selected {
                    let underline = egui::Rect::from_min_max(
                        egui::pos2(rect.left(), rect.bottom() - 3.0),
                        egui::pos2(rect.right(), rect.bottom()),
                    );
                    p.rect_filled(underline, 1.5, ACCENT);
                }

                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    // Switching tabs does NOT stop active playback
                    self.active_tab = tab;
                }
            }
        });

        let (line_rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
        ui.painter().line_segment(
            [
                egui::pos2(line_rect.left(), line_rect.center().y),
                egui::pos2(line_rect.right(), line_rect.center().y),
            ],
            egui::Stroke::new(1.0_f32, DIVIDER),
        );
    }

    fn draw_ab_bypass_button(&mut self, ui: &mut egui::Ui, is_active: bool, full_width: bool) {
        let bypassing = self.config.dsp.ab_bypass;
        let (ab_text, ab_fill, ab_stroke, ab_fg) = if bypassing {
            ("A/B: Âm gốc (Bypass)", AMBER_INFOBAR_BG, AMBER, AMBER_TEXT)
        } else {
            (
                "A/B: Đã chỉnh DSP",
                if is_active {
                    ACCENT_SUBTLE_BG
                } else {
                    CARD_INNER_BG
                },
                if is_active {
                    ACCENT.gamma_multiply(0.65)
                } else {
                    egui::Color32::from_rgb(69, 69, 69)
                },
                if is_active {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                },
            )
        };

        ui.scope(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);
            let ab_btn = egui::Button::new(
                egui::RichText::new(ab_text).size(11.2).color(ab_fg),
            )
            .fill(ab_fill)
            .stroke(egui::Stroke::new(1.0_f32, ab_stroke))
            .rounding(4.0);
            let resp = if full_width {
                ui.add_sized([ui.available_width(), 30.0], ab_btn)
            } else {
                ui.add(ab_btn)
            };
            if resp
                .on_hover_text(
                    "So sánh nhanh giữa âm gốc và âm đã chỉnh DSP (tự bù âm lượng)",
                )
                .clicked()
            {
                self.config.dsp.ab_bypass = !self.config.dsp.ab_bypass;
                self.sync_dsp_live();
            }
        });
    }

    fn draw_dsp_volume_and_tone_card(&mut self, ui: &mut egui::Ui) {
        Self::studio_card().show(ui, |ui| {
            let mut changed = false;
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Âm lượng số 64-bit")
                        .size(12.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let db = if self.config.dsp.volume_percent <= 0.1 {
                        -60.0
                    } else {
                        -60.0 * (1.0 - self.config.dsp.volume_percent / 100.0)
                    };
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.0}% · {:.1} dB",
                            self.config.dsp.volume_percent, db
                        ))
                        .monospace()
                        .size(11.8)
                        .color(TEXT_PRIMARY),
                    );
                });
            });

            const VOL_TICKS: &[(f32, &str)] = &[
                (0.0, "0%"),
                (25.0, "25%"),
                (50.0, "50%"),
                (85.0, "85%"),
                (100.0, "100%"),
            ];
            if Self::draw_studio_slider(
                ui,
                &mut self.config.dsp.volume_percent,
                0.0,
                100.0,
                1.0,
                false,
                ACCENT,
                VOL_TICKS,
                Some(85.0),
                None,
            ) {
                changed = true;
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Kích âm lượng (Gain Boost)")
                        .size(12.0)
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.config.dsp.gain_boost_db > 0.05 && ui.small_button("0 dB").clicked() {
                        self.config.dsp.gain_boost_db = 0.0;
                        changed = true;
                    }
                    let boost_col = if self.config.dsp.gain_boost_db > 0.05 {
                        AMBER
                    } else {
                        TEXT_MUTED
                    };
                    ui.label(
                        egui::RichText::new(format!("+{:.1} dB", self.config.dsp.gain_boost_db))
                            .monospace()
                            .size(11.5)
                            .color(boost_col),
                    );
                });
            });

            const BOOST_TICKS: &[(f32, &str)] = &[
                (0.0, "0"),
                (3.0, "+3"),
                (6.0, "+6"),
                (9.0, "+9"),
                (12.0, "+12 dB"),
            ];
            let boost_fill = if self.config.dsp.gain_boost_db > 0.05 {
                AMBER
            } else {
                ACCENT
            };
            if Self::draw_studio_slider(
                ui,
                &mut self.config.dsp.gain_boost_db,
                0.0,
                12.0,
                0.5,
                false,
                boost_fill,
                BOOST_TICKS,
                Some(0.0),
                Some(0.0),
            ) {
                changed = true;
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Mastering 3-Band Tone")
                        .size(12.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Nạp AutoEq (.txt)").clicked() {
                        self.import_autoeq_file();
                    }
                    ui.add_space(4.0);
                    if ui.small_button("Reset 0 dB").clicked() {
                        self.config.dsp.bass_db = 0.0;
                        self.config.dsp.vocal_db = 0.0;
                        self.config.dsp.treble_db = 0.0;
                        changed = true;
                    }
                });
            });

            ui.add_space(2.0);
            if Self::draw_tone_slider(
                ui,
                "Bass · 85 Hz (Lực & sâu)",
                &mut self.config.dsp.bass_db,
                AMBER,
            ) {
                changed = true;
            }
            ui.add_space(3.0);
            if Self::draw_tone_slider(
                ui,
                "Vocal · 2.2 kHz (Rõ giọng)",
                &mut self.config.dsp.vocal_db,
                STATUS_GREEN,
            ) {
                changed = true;
            }
            ui.add_space(3.0);
            if Self::draw_tone_slider(
                ui,
                "Treble · 9.5 kHz (Thoáng & sáng)",
                &mut self.config.dsp.treble_db,
                ACCENT,
            ) {
                changed = true;
            }

            if !self.config.dsp.custom_bands.is_empty() {
                ui.add_space(6.0);
                let enabled = self.config.dsp.use_autoeq;
                let name = self
                    .config
                    .dsp
                    .custom_profile_name
                    .as_deref()
                    .unwrap_or("AutoEq");
                let count = self.config.dsp.custom_bands.len();
                let label = if enabled {
                    format!("AutoEq: {name} ({count} dải) · BẬT")
                } else {
                    format!("AutoEq: {name} ({count} dải) · TẮT")
                };
                let btn = egui::Button::new(
                    egui::RichText::new(label).size(11.2).color(if enabled {
                        TEXT_PRIMARY
                    } else {
                        TEXT_MUTED
                    }),
                )
                .fill(if enabled {
                    ACCENT_SUBTLE_BG
                } else {
                    CARD_INNER_BG
                })
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    if enabled { ACCENT } else { CARD_BORDER },
                ))
                .rounding(4.0);

                if ui
                    .add(btn)
                    .on_hover_text(
                        "Bấm để bật/tắt profile AutoEq đã nạp (kết hợp với 3-Band Mastering)",
                    )
                    .clicked()
                {
                    self.config.dsp.use_autoeq = !self.config.dsp.use_autoeq;
                    if self.config.dsp.use_autoeq {
                        self.config.dsp.fir_eq_enabled = true;
                    }
                    changed = true;
                }
            }

            if changed {
                self.sync_dsp_live();
            }
        });
    }

    /// Grouped Windows 11 SettingsCard for all 5 DSP modules.
    fn draw_dsp_switches_card(&mut self, ui: &mut egui::Ui) {
        egui::Frame::none()
            .fill(CARD_BG)
            .stroke(egui::Stroke::new(1.0_f32, CARD_BORDER))
            .rounding(8.0)
            .inner_margin(egui::Margin::symmetric(14.0, 10.0))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("Bộ xử lý DSP 64-bit")
                        .size(12.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                let mut changed = false;

                let draw_div = |ui: &mut egui::Ui| {
                    ui.add_space(4.0);
                    let (r, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 1.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().line_segment(
                        [egui::pos2(r.left(), r.center().y), egui::pos2(r.right(), r.center().y)],
                        egui::Stroke::new(1.0_f32, DIVIDER),
                    );
                    ui.add_space(4.0);
                };

                draw_div(ui);
                if ui.available_width() >= 760.0 {
                    ui.columns(2, |cols| {
                        if Self::draw_dsp_settings_row(
                            &mut cols[0],
                            "Linear-Phase FIR EQ",
                            "4096 taps · Không lệch pha · EQ & AutoEq",
                            &mut self.config.dsp.fir_eq_enabled,
                        ) {
                            changed = true;
                        }
                        draw_div(&mut cols[0]);
                        if Self::draw_dsp_settings_row(
                            &mut cols[0],
                            "Loudness thông minh (ISO 226)",
                            "Tự bù Bass/Treble khi nghe âm lượng nhỏ",
                            &mut self.config.dsp.loudness_enabled,
                        ) {
                            changed = true;
                        }
                        draw_div(&mut cols[0]);
                        if Self::draw_dsp_settings_row(
                            &mut cols[0],
                            "BS2B Crossfeed",
                            "700 Hz · Âm trường tai nghe tự nhiên",
                            &mut self.config.dsp.crossfeed_enabled,
                        ) {
                            changed = true;
                        }

                        if Self::draw_dsp_settings_row(
                            &mut cols[1],
                            "True-Peak Limiter (-0.3 dBTP)",
                            "8× oversampling · Chống vỡ tiếng",
                            &mut self.config.dsp.limiter_enabled,
                        ) {
                            changed = true;
                        }
                        draw_div(&mut cols[1]);
                        if Self::draw_dsp_settings_row(
                            &mut cols[1],
                            "TPDF 24-bit Dither",
                            "Khử nhiễu lượng tử hóa đầu ra",
                            &mut self.config.dsp.dither_enabled,
                        ) {
                            changed = true;
                        }
                    });
                } else {
                    if Self::draw_dsp_settings_row(
                        ui,
                        "Linear-Phase FIR EQ",
                        "4096 taps · Không lệch pha · EQ & AutoEq",
                        &mut self.config.dsp.fir_eq_enabled,
                    ) {
                        changed = true;
                    }

                    draw_div(ui);
                    if Self::draw_dsp_settings_row(
                        ui,
                        "Loudness thông minh (ISO 226)",
                        "Tự bù Bass/Treble khi nghe âm lượng nhỏ",
                        &mut self.config.dsp.loudness_enabled,
                    ) {
                        changed = true;
                    }

                    draw_div(ui);
                    if Self::draw_dsp_settings_row(
                        ui,
                        "BS2B Crossfeed",
                        "700 Hz · Âm trường tai nghe tự nhiên",
                        &mut self.config.dsp.crossfeed_enabled,
                    ) {
                        changed = true;
                    }

                    draw_div(ui);
                    if Self::draw_dsp_settings_row(
                        ui,
                        "True-Peak Limiter (-0.3 dBTP)",
                        "8× oversampling · Chống vỡ tiếng",
                        &mut self.config.dsp.limiter_enabled,
                    ) {
                        changed = true;
                    }

                    draw_div(ui);
                    if Self::draw_dsp_settings_row(
                        ui,
                        "TPDF 24-bit Dither",
                        "Khử nhiễu lượng tử hóa đầu ra",
                        &mut self.config.dsp.dither_enabled,
                    ) {
                        changed = true;
                    }
                }

                if changed {
                    self.sync_dsp_live();
                }
            });
    }

    fn draw_output_device_card(
        &mut self,
        ui: &mut egui::Ui,
        hp_info: Option<&AudioDeviceInfo>,
        locked: bool,
        combo_id: &str,
        show_test_btn: bool,
    ) {
        Self::studio_card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Thiết bị đầu ra")
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(4.0);

            let selected_name = hp_info
                .map(|d| d.name.as_str())
                .unwrap_or("Chưa chọn thiết bị");

            ui.add_enabled_ui(!locked, |ui| {
                egui::ComboBox::from_id_salt(combo_id)
                    .width(ui.available_width())
                    .selected_text(selected_name)
                    .show_ui(ui, |ui| {
                        if let Some(ref topo) = self.topology {
                            for dev in topo.render_devices.iter().filter(|d| !d.is_virtual_cable) {
                                let sel = Some(dev.id.clone());
                                if ui
                                    .selectable_value(
                                        &mut self.config.selected_headphone_id,
                                        sel,
                                        &dev.name,
                                    )
                                    .changed()
                                {
                                    if self
                                        .pending_d1_confirm
                                        .as_ref()
                                        .is_some_and(|p| p.device_id != dev.id)
                                    {
                                        self.pending_d1_confirm = None;
                                        self.status_msg =
                                            "Thiết bị xuất đã thay đổi — đã hủy xác nhận D1 cũ"
                                                .into();
                                    }
                                    save_config(
                                        &self.config,
                                        &mut self.config_dirty,
                                        &mut self.config_error,
                                        &mut self.last_config_edit,
                                    );
                                }
                            }
                        }
                    });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if show_test_btn {
                    let half = ((ui.available_width() - 8.0) * 0.5).max(80.0);
                    if ui
                        .add_sized([half, 28.0], egui::Button::new("Quét lại"))
                        .clicked()
                    {
                        self.refresh_topology();
                    }
                    ui.add_enabled_ui(!locked, |ui| {
                        if ui
                            .add_sized([half, 28.0], egui::Button::new("Thử âm"))
                            .on_hover_text("Phát âm thử qua WASAPI Exclusive")
                            .clicked()
                        {
                            self.run_exclusive_chime_test();
                        }
                    });
                } else if ui
                    .add_sized([ui.available_width(), 28.0], egui::Button::new("Quét lại thiết bị"))
                    .clicked()
                {
                    self.refresh_topology();
                }
            });
        });
    }

    fn draw_pill_badge(
        ui: &mut egui::Ui,
        text: &str,
        bg: egui::Color32,
        stroke: egui::Color32,
        fg: egui::Color32,
        dot: egui::Color32,
    ) {
        egui::Frame::none()
            .fill(bg)
            .stroke(egui::Stroke::new(1.0_f32, stroke))
            .rounding(4.0)
            .inner_margin(egui::Margin::symmetric(7.0, 2.5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let (dr, _) =
                        ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
                    ui.painter().circle_filled(dr.center(), 2.6, dot);
                    ui.label(egui::RichText::new(text).size(10.0).color(fg));
                });
            });
    }

    fn draw_direct_telemetry_strip(
        &self,
        ui: &mut egui::Ui,
        snap: Option<&PlayerSnapshot>,
        chain_summary: Option<&str>,
    ) {
        let chain_txt = chain_summary.unwrap_or("File -- -> Mode D -> Out -- Exclusive");
        let chain_color = if snap.is_some() {
            TEXT_PRIMARY
        } else {
            TEXT_MUTED
        };

        let (mode_txt, mode_bg, mode_stroke, mode_fg, mode_dot) = match snap {
            Some(s) if s.is_bit_perfect_verified && s.error.is_none() => (
                "Native PCM (Bit-Exact Stereo)",
                ACCENT_SUBTLE_BG,
                ACCENT.gamma_multiply(0.55),
                TEXT_PRIMARY,
                STATUS_GREEN,
            ),
            Some(s)
                if s.mode == DirectPlayMode::BitPerfect
                    && s.track.as_ref().is_some_and(|t| !t.is_lossless) =>
            {
                (
                    "Lossy -> PCM",
                    AMBER_INFOBAR_BG,
                    AMBER_INFOBAR_BORDER,
                    AMBER_TEXT,
                    AMBER,
                )
            }
            Some(s) if s.mode == DirectPlayMode::DirectDsp => (
                "Direct DSP f64",
                ACCENT_SUBTLE_BG,
                ACCENT.gamma_multiply(0.55),
                TEXT_PRIMARY,
                ACCENT,
            ),
            Some(_) => (
                "Not Bit-Perfect",
                AMBER_INFOBAR_BG,
                AMBER_INFOBAR_BORDER,
                AMBER_TEXT,
                AMBER,
            ),
            None => (
                "Chưa phát",
                CARD_BG,
                DIVIDER,
                TEXT_MUTED,
                egui::Color32::from_rgb(112, 112, 112),
            ),
        };

        let (src_txt, src_bg, src_stroke, src_fg, src_dot) = match snap {
            Some(s) if s.is_resampling => (
                "SRC: Active",
                AMBER_INFOBAR_BG,
                AMBER_INFOBAR_BORDER,
                AMBER_TEXT,
                AMBER,
            ),
            Some(_) => (
                "SRC: Bypassed",
                ACCENT_SUBTLE_BG,
                ACCENT.gamma_multiply(0.45),
                TEXT_PRIMARY,
                STATUS_GREEN,
            ),
            None => (
                "SRC: --",
                CARD_BG,
                DIVIDER,
                TEXT_MUTED,
                egui::Color32::from_rgb(112, 112, 112),
            ),
        };

        egui::Frame::none()
            .fill(PLOT_BG)
            .stroke(egui::Stroke::new(1.0_f32, DIVIDER))
            .rounding(4.0)
            .inner_margin(egui::Margin::symmetric(8.0, 6.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(chain_txt)
                            .size(10.2)
                            .color(chain_color),
                    )
                    .truncate(),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    Self::draw_pill_badge(ui, mode_txt, mode_bg, mode_stroke, mode_fg, mode_dot);
                    Self::draw_pill_badge(ui, src_txt, src_bg, src_stroke, src_fg, src_dot);
                });
            });
    }

    fn draw_radio_option(
        ui: &mut egui::Ui,
        selected: bool,
        title: &str,
        subtitle: &str,
    ) -> bool {
        let desired_w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(desired_w, 42.0), egui::Sense::click());
        let p = ui.painter();

        if resp.hovered() {
            p.rect_filled(rect, 4.0, CARD_INNER_BG);
        }

        let circle_c = egui::pos2(rect.left() + 12.0, rect.top() + 14.0);
        if selected {
            p.circle_stroke(circle_c, 8.0, egui::Stroke::new(2.0_f32, ACCENT));
            p.circle_filled(circle_c, 4.0, ACCENT);
        } else {
            p.circle_stroke(
                circle_c,
                8.0,
                egui::Stroke::new(
                    1.5_f32,
                    if resp.hovered() {
                        TEXT_PRIMARY
                    } else {
                        egui::Color32::from_rgb(138, 138, 138)
                    },
                ),
            );
        }

        let tx = rect.left() + 28.0;
        p.text(
            egui::pos2(tx, rect.top() + 6.0),
            egui::Align2::LEFT_TOP,
            title,
            egui::FontId::proportional(12.2),
            TEXT_PRIMARY,
        );
        p.text(
            egui::pos2(tx, rect.top() + 23.0),
            egui::Align2::LEFT_TOP,
            subtitle,
            egui::FontId::proportional(10.5),
            TEXT_MUTED,
        );

        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.clicked()
    }

    fn draw_transport_btn(
        ui: &mut egui::Ui,
        kind: &str,
        size: egui::Vec2,
        enabled: bool,
        primary: bool,
        tooltip: &str,
    ) -> bool {
        let sense = if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, resp) = ui.allocate_exact_size(size, sense);
        let p = ui.painter();
        let c = rect.center();

        if primary {
            let (fill, fg) = if !enabled {
                (
                    egui::Color32::from_rgb(74, 74, 74),
                    egui::Color32::from_rgb(36, 36, 36),
                )
            } else if resp.hovered() {
                (egui::Color32::WHITE, ACCENT_DARK_TEXT)
            } else {
                (TEXT_PRIMARY, ACCENT_DARK_TEXT)
            };
            p.circle_filled(c, rect.height() * 0.5, fill);

            match kind {
                "pause" => {
                    p.rect_filled(
                        egui::Rect::from_center_size(
                            egui::pos2(c.x - 3.6, c.y),
                            egui::vec2(3.0, 12.0),
                        ),
                        0.8,
                        fg,
                    );
                    p.rect_filled(
                        egui::Rect::from_center_size(
                            egui::pos2(c.x + 3.6, c.y),
                            egui::vec2(3.0, 12.0),
                        ),
                        0.8,
                        fg,
                    );
                }
                _ => {
                    p.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(c.x - 3.8, c.y - 6.4),
                            egui::pos2(c.x - 3.8, c.y + 6.4),
                            egui::pos2(c.x + 6.4, c.y),
                        ],
                        fg,
                        egui::Stroke::NONE,
                    ));
                }
            }
        } else {
            let fg = if !enabled {
                egui::Color32::from_rgb(96, 96, 96)
            } else if resp.hovered() {
                p.circle_filled(c, rect.height() * 0.48, egui::Color32::from_rgb(52, 52, 52));
                egui::Color32::WHITE
            } else {
                egui::Color32::from_rgb(194, 194, 194)
            };

            match kind {
                "prev" => {
                    p.rect_filled(
                        egui::Rect::from_center_size(
                            egui::pos2(c.x - 5.0, c.y),
                            egui::vec2(2.2, 11.0),
                        ),
                        0.6,
                        fg,
                    );
                    p.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(c.x + 5.2, c.y - 5.2),
                            egui::pos2(c.x + 5.2, c.y + 5.2),
                            egui::pos2(c.x - 2.6, c.y),
                        ],
                        fg,
                        egui::Stroke::NONE,
                    ));
                }
                "next" => {
                    p.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(c.x - 5.2, c.y - 5.2),
                            egui::pos2(c.x - 5.2, c.y + 5.2),
                            egui::pos2(c.x + 2.6, c.y),
                        ],
                        fg,
                        egui::Stroke::NONE,
                    ));
                    p.rect_filled(
                        egui::Rect::from_center_size(
                            egui::pos2(c.x + 5.0, c.y),
                            egui::vec2(2.2, 11.0),
                        ),
                        0.6,
                        fg,
                    );
                }
                _ => {
                    p.rect_filled(
                        egui::Rect::from_center_size(c, egui::vec2(9.5, 9.5)),
                        1.8,
                        fg,
                    );
                }
            }
        }

        if enabled && resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let resp = resp.on_hover_text(tooltip);
        enabled && resp.clicked()
    }

    fn draw_system_wide_tab(
        &mut self,
        ui: &mut egui::Ui,
        container_w: f32,
        has_vb_cable: bool,
        hp_info: Option<&AudioDeviceInfo>,
    ) {
        let is_active = self.engine.is_some();
        let any_active = is_active
            || self.direct_player.is_some()
            || self.chime.is_some()
            || has_pending_recovery_state();
        let left_w = (container_w * 0.28).clamp(296.0, 360.0);
        let right_w = (container_w - left_w - 14.0).max(340.0);

        ui.horizontal_top(|ui| {
            // --- LEFT COLUMN: FLAT POWER BUTTON + OUTPUT DEVICE + SIGNAL PATH ---
            ui.allocate_ui_with_layout(
                egui::vec2(left_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    Self::studio_card().show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(4.0);
                            if self.draw_power_orb(ui, is_active) {
                                self.toggle_optimizer();
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                let label = if is_active {
                                    "Đang kích hoạt"
                                } else {
                                    "Bật tối ưu 1 chạm"
                                };
                                let dot_col = if is_active {
                                    STATUS_GREEN
                                } else {
                                    egui::Color32::from_rgb(120, 120, 120)
                                };
                                let est_w = 130.0;
                                let pad = ((ui.available_width() - est_w) * 0.5).max(0.0);
                                if pad > 0.0 {
                                    ui.add_space(pad);
                                }
                                let (dr, _) = ui.allocate_exact_size(
                                    egui::vec2(8.0, 14.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(dr.center(), 3.2, dot_col);
                                ui.label(
                                    egui::RichText::new(label)
                                        .size(13.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                            });
                            ui.label(
                                egui::RichText::new(&self.status_msg)
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(6.0);
                        });
                        self.draw_ab_bypass_button(ui, is_active, true);
                    });

                    self.draw_output_device_card(
                        ui,
                        hp_info,
                        any_active,
                        "output_device_combo",
                        true,
                    );

                    self.draw_signal_path_card(ui, is_active, has_vb_cable);

                    if !has_vb_cable {
                        egui::Frame::none()
                            .fill(AMBER_INFOBAR_BG)
                            .stroke(egui::Stroke::new(1.0_f32, AMBER_INFOBAR_BORDER))
                            .rounding(8.0)
                            .inner_margin(12.0)
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("⚠ Thiếu VB-Cable (cài 1 lần)")
                                        .strong()
                                        .size(12.0)
                                        .color(AMBER_TEXT),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "Cần VB-Cable để bắt âm thanh từ mọi app vào lõi 64-bit.",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(4.0);
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 28.0],
                                        egui::Button::new("Cài VB-Cable"),
                                    )
                                    .clicked()
                                {
                                    self.launch_vbcable_installer();
                                }
                            });
                    }
                },
            );

            ui.add_space(4.0);

            // --- RIGHT COLUMN: GRAPH + VOLUME/TONE + GROUPED DSP SWITCHES ---
            ui.allocate_ui_with_layout(
                egui::vec2(right_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    Self::studio_card().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Phổ FFT & đáp tuyến EQ")
                                    .size(12.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let fmt_label = self
                                        .active_format_str
                                        .as_deref()
                                        .unwrap_or("24-bit Exclusive Ready");
                                    ui.label(
                                        egui::RichText::new(fmt_label).size(11.0).color(
                                            if is_active { ACCENT } else { TEXT_MUTED },
                                        ),
                                    );
                                },
                            );
                        });
                        ui.add_space(4.0);
                        self.draw_eq_response_graph(ui, is_active, true);
                        ui.add_space(6.0);

                        let (pl, pr, rl, rr, xruns) = if is_active {
                            self.dsp_control.telemetry.snapshot()
                        } else {
                            (0.0, 0.0, 0.0, 0.0, 0)
                        };
                        Self::draw_led_meter(ui, "L", pl, rl);
                        Self::draw_led_meter(ui, "R", pr, rr);
                        ui.add_space(4.0);
                        self.draw_signal_telemetry_strip(ui);
                        let (dropped_cap, silence_ins, drift_trim) = if is_active {
                            self.dsp_control.telemetry.health_snapshot()
                        } else {
                            (0, 0, 0)
                        };
                        if is_active
                            && (xruns > 0 || dropped_cap > 0 || silence_ins > 0 || drift_trim > 0)
                        {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Underruns: {xruns} · Dropped cap: {dropped_cap} fr · Silence: {silence_ins} fr · Drift trim: {drift_trim} fr"
                                ))
                                .size(10.5)
                                .color(AMBER),
                            );
                        }
                    });

                    self.draw_dsp_volume_and_tone_card(ui);
                    self.draw_dsp_switches_card(ui);
                },
            );
        });
    }

    fn draw_direct_player_tab(
        &mut self,
        ui: &mut egui::Ui,
        container_w: f32,
        any_active: bool,
        hp_info: Option<&AudioDeviceInfo>,
    ) {
        let snap = self.direct_player.as_ref().map(|p| p.snapshot());
        let chain_summary = self
            .direct_player
            .as_ref()
            .map(|p| p.signal_chain_summary());
        let d_active = self.direct_player.is_some();
        let is_d2 = self.config.direct_mode == DirectPlayMode::DirectDsp;

        let left_w = (container_w * 0.30).clamp(320.0, 390.0);
        let right_w = (container_w - left_w - 14.0).max(340.0);

        ui.horizontal_top(|ui| {
            // --- LEFT COLUMN: MODE D1/D2 RADIO + OUTPUT + PLAYLIST ---
            ui.allocate_ui_with_layout(
                egui::vec2(left_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    // Mode selector card (authentic WinUI RadioButtons)
                    Self::studio_card().show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("Chế độ phát")
                                .size(12.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        if Self::draw_radio_option(
                            ui,
                            self.config.direct_mode == DirectPlayMode::BitPerfect,
                            "D1 — Native Bit-Perfect",
                            "Khóa sample rate gốc · Tắt DSP & Mixer",
                        ) {
                            self.switch_direct_mode(DirectPlayMode::BitPerfect);
                        }
                        if Self::draw_radio_option(
                            ui,
                            self.config.direct_mode == DirectPlayMode::DirectDsp,
                            "D2 — Direct Hi-Res DSP",
                            "Decoder f64 · Dùng EQ, Loudness & Crossfeed",
                        ) {
                            self.switch_direct_mode(DirectPlayMode::DirectDsp);
                        }
                    });

                    // Output Device Selector (shared)
                    self.draw_output_device_card(
                        ui,
                        hp_info,
                        any_active,
                        "output_device_combo_direct",
                        false,
                    );

                    // WinUI Warning InfoBar for D1 hardware volume safety
                    if !is_d2 {
                        let warn_text = snap
                            .as_ref()
                            .and_then(|s| s.hw_vol_warning.as_deref())
                            .unwrap_or(
                                "D1 bỏ qua âm lượng số. Hãy giảm âm lượng trên DAC/ampli trước khi phát.",
                            );
                        egui::Frame::none()
                            .fill(AMBER_INFOBAR_BG)
                            .stroke(egui::Stroke::new(1.0_f32, AMBER_INFOBAR_BORDER))
                            .rounding(6.0)
                            .inner_margin(egui::Margin::symmetric(10.0, 8.0))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!("⚠ {warn_text}"))
                                        .size(11.0)
                                        .color(AMBER_TEXT),
                                );
                            });
                    }

                    // Playlist card
                    Self::studio_card().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Danh sách phát ({})",
                                    self.playlist.len()
                                ))
                                .size(12.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                            );
                        });
                        ui.add_space(4.0);
                        ui.scope(|ui| {
                            ui.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.horizontal(|ui| {
                                if ui
                                    .add(egui::Button::new(
                                        egui::RichText::new("+ File").size(11.0),
                                    ))
                                    .clicked()
                                {
                                    self.add_audio_files();
                                }
                                if ui
                                    .add(egui::Button::new(
                                        egui::RichText::new("+ Thư mục").size(11.0),
                                    ))
                                    .clicked()
                                {
                                    self.add_audio_folder();
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add_enabled(
                                                !self.playlist.is_empty(),
                                                egui::Button::new(
                                                    egui::RichText::new("Xóa").size(11.0),
                                                ),
                                            )
                                            .clicked()
                                        {
                                            self.clear_playlist();
                                        }
                                    },
                                );
                            });
                        });

                        ui.add_space(6.0);

                        if self.playlist.is_empty() {
                            egui::Frame::none()
                                .fill(PLOT_BG)
                                .stroke(egui::Stroke::new(1.0_f32, DIVIDER))
                                .rounding(6.0)
                                .inner_margin(egui::Margin::symmetric(12.0, 24.0))
                                .show(ui, |ui| {
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            egui::RichText::new("Chưa có bài nhạc nào")
                                                .size(12.0)
                                                .color(TEXT_PRIMARY),
                                        );
                                        ui.add_space(2.0);
                                        ui.label(
                                            egui::RichText::new(
                                                "Hỗ trợ FLAC, WAV, ALAC, AIFF, MP3, AAC, M4A, OGG",
                                            )
                                            .size(10.2)
                                            .color(TEXT_MUTED),
                                        );
                                    });
                                });
                        } else {
                            let mut clicked_idx: Option<usize> = None;
                            ui.scope(|ui| {
                                ui.visuals_mut().widgets.inactive.fg_stroke.color =
                                    egui::Color32::from_rgb(90, 90, 90);
                                ui.visuals_mut().widgets.inactive.bg_fill =
                                    egui::Color32::from_rgb(90, 90, 90);
                                let screen_h = ui.ctx().screen_rect().height();
                                let playlist_max_h = (screen_h - 460.0).clamp(300.0, 620.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("direct_playlist_scroll")
                                    .max_height(playlist_max_h)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.visuals_mut().widgets.inactive.fg_stroke.color =
                                            TEXT_PRIMARY;
                                        ui.visuals_mut().widgets.inactive.bg_fill = CARD_INNER_BG;
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        for (idx, track) in self.playlist.iter().enumerate() {
                                            let is_cur = self.current_track_idx == Some(idx);
                                            let row_w = ui.available_width();
                                            let (rect, resp) = ui.allocate_exact_size(
                                                egui::vec2(row_w, 42.0),
                                                egui::Sense::click(),
                                            );
                                            let p = ui.painter();
                                            let bg = if is_cur {
                                                CARD_INNER_BG
                                            } else if resp.hovered() {
                                                egui::Color32::from_rgb(46, 46, 46)
                                            } else {
                                                egui::Color32::TRANSPARENT
                                            };
                                            p.rect_filled(rect, 4.0, bg);

                                            // WinUI 3px left selection indicator bar
                                            if is_cur {
                                                let bar = egui::Rect::from_min_max(
                                                    egui::pos2(rect.left(), rect.top() + 8.0),
                                                    egui::pos2(
                                                        rect.left() + 3.0,
                                                        rect.bottom() - 8.0,
                                                    ),
                                                );
                                                p.rect_filled(bar, 1.5, ACCENT);
                                            }

                                            let badge = Self::format_track_badge(track);
                                            let dur = Self::format_mm_ss(track.duration_secs);

                                            let title_color = TEXT_PRIMARY;
                                            let dur_galley = p.layout_no_wrap(
                                                dur,
                                                egui::FontId::monospace(10.0),
                                                TEXT_MUTED,
                                            );
                                            let idx_str = if is_cur && d_active {
                                                "▶".to_string()
                                            } else {
                                                format!("{:02}", idx + 1)
                                            };
                                            let idx_color = if is_cur && d_active {
                                                ACCENT
                                            } else {
                                                TEXT_MUTED
                                            };
                                            let idx_galley = p.layout_no_wrap(
                                                idx_str,
                                                egui::FontId::monospace(10.0),
                                                idx_color,
                                            );

                                            let title_x = rect.left() + 10.0 + 20.0;
                                            let max_title_w = (rect.right()
                                                - 8.0
                                                - dur_galley.size().x
                                                - 8.0
                                                - title_x)
                                                .max(40.0);
                                            let mut job = egui::text::LayoutJob::simple_singleline(
                                                track.title.clone(),
                                                egui::FontId::proportional(11.5),
                                                title_color,
                                            );
                                            job.wrap = egui::text::TextWrapping {
                                                max_width: max_title_w,
                                                max_rows: 1,
                                                break_anywhere: true,
                                                overflow_character: Some('…'),
                                            };
                                            let title_galley = p.layout_job(job);

                                            p.galley(
                                                egui::pos2(rect.left() + 10.0, rect.top() + 7.0),
                                                idx_galley,
                                                idx_color,
                                            );
                                            p.galley(
                                                egui::pos2(title_x, rect.top() + 6.0),
                                                title_galley,
                                                title_color,
                                            );
                                            p.galley(
                                                egui::pos2(
                                                    rect.right() - 8.0 - dur_galley.size().x,
                                                    rect.top() + 7.0,
                                                ),
                                                dur_galley,
                                                TEXT_MUTED,
                                            );

                                            let badge_col = if track.is_lossless {
                                                TEXT_MUTED
                                            } else {
                                                AMBER
                                            };
                                            p.text(
                                                egui::pos2(title_x, rect.bottom() - 16.0),
                                                egui::Align2::LEFT_TOP,
                                                badge,
                                                egui::FontId::proportional(9.8),
                                                badge_col,
                                            );

                                            if resp.hovered() {
                                                ui.ctx().set_cursor_icon(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                            }
                                            if resp.clicked() {
                                                clicked_idx = Some(idx);
                                            }
                                        }
                                    });
                            });
                            if let Some(idx) = clicked_idx {
                                self.play_track_at_with_options(idx, StartOptions::default());
                            }
                        }
                    });
                },
            );

            ui.add_space(4.0);

            // --- RIGHT COLUMN: NOW PLAYING + TRANSPORT + BIT-PERFECT / DSP ---
            ui.allocate_ui_with_layout(
                egui::vec2(right_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    // Pre-start D1 hardware volume safety confirmation InfoBar
                    if let Some(pending) = self.pending_d1_confirm.clone() {
                        egui::Frame::none()
                            .fill(AMBER_INFOBAR_BG)
                            .stroke(egui::Stroke::new(1.0_f32, AMBER))
                            .rounding(8.0)
                            .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "⚠ Xác nhận an toàn âm lượng (D1 Bit-Perfect) · {}",
                                        pending.device_name
                                    ))
                                    .size(11.5)
                                    .strong()
                                    .color(AMBER_TEXT),
                                );
                                ui.add_space(3.0);
                                ui.label(
                                    egui::RichText::new(&pending.warning)
                                        .size(11.2)
                                        .color(AMBER_TEXT),
                                );
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("Tiếp tục phát Bit-Perfect")
                                                    .size(11.0)
                                                    .color(ACCENT_DARK_TEXT),
                                            )
                                            .fill(AMBER)
                                            .stroke(egui::Stroke::NONE),
                                        )
                                        .clicked()
                                    {
                                        let mut confirm_opts = pending.options.clone();
                                        confirm_opts.d1_confirmed_endpoint =
                                            Some(pending.confirmation.clone());
                                        self.play_track_at_with_options(
                                            pending.track_idx,
                                            confirm_opts,
                                        );
                                    }
                                    if ui
                                        .add(egui::Button::new(
                                            egui::RichText::new("Chuyển sang D2 (Có volume số)")
                                                .size(11.0),
                                        ))
                                        .clicked()
                                    {
                                        if self.chime.is_some() {
                                            self.status_msg =
                                                "Đang kiểm tra Exclusive, vui lòng đợi.".into();
                                        } else {
                                            self.config.direct_mode = DirectPlayMode::DirectDsp;
                                            save_config(
                                                &self.config,
                                                &mut self.config_dirty,
                                                &mut self.config_error,
                                                &mut self.last_config_edit,
                                            );
                                            self.pending_d1_confirm = None;
                                            let mut d2_opts = pending.options.clone();
                                            d2_opts.d1_confirmed_endpoint = None;
                                            self.play_track_at_with_options(
                                                pending.track_idx,
                                                d2_opts,
                                            );
                                        }
                                    }
                                    if ui
                                        .add(egui::Button::new(
                                            egui::RichText::new("Hủy").size(11.0),
                                        ))
                                        .clicked()
                                    {
                                        self.pending_d1_confirm = None;
                                        self.status_msg = "Đã hủy phát D1".into();
                                    }
                                });
                            });
                    }

                    // Card 1: Now Playing + Telemetry + FFT/VU + Seek + Transport
                    Self::studio_card().show(ui, |ui| {
                        let cur_track_info = snap
                            .as_ref()
                            .and_then(|s| s.track.as_ref())
                            .or_else(|| self.current_track_idx.and_then(|i| self.playlist.get(i)))
                            .map(|t| {
                                (
                                    t.title.clone(),
                                    Self::format_track_badge(t),
                                    t.is_lossless,
                                    t.duration_secs,
                                )
                            });
                        let is_playing = snap
                            .as_ref()
                            .is_some_and(|s| s.status == PlaybackStatus::Playing);
                        let is_paused = snap
                            .as_ref()
                            .is_some_and(|s| s.status == PlaybackStatus::Paused);

                        ui.horizontal(|ui| {
                            let eyebrow = if is_d2 {
                                "D2 · Direct Hi-Res DSP (f64)"
                            } else {
                                "D1 · Native Bit-Perfect"
                            };
                            ui.label(egui::RichText::new(eyebrow).size(11.0).color(TEXT_MUTED));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let fmt_txt = match &snap {
                                        Some(s) if s.negotiated_rate > 0 => format!(
                                            "{}-bit / {} Exclusive",
                                            s.negotiated_bits,
                                            Self::format_rate_short(s.negotiated_rate)
                                        ),
                                        _ => "Chưa mở luồng Exclusive".to_string(),
                                    };
                                    ui.label(
                                        egui::RichText::new(fmt_txt).size(10.8).color(
                                            if d_active { ACCENT } else { TEXT_MUTED },
                                        ),
                                    );
                                    if is_d2 {
                                        ui.add_space(6.0);
                                        self.draw_ab_bypass_button(ui, d_active, false);
                                    }
                                },
                            );
                        });

                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            let title = cur_track_info
                                .as_ref()
                                .map(|(title, _, _, _)| title.as_str())
                                .unwrap_or("Chọn một bài nhạc ở cột trái để phát");
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(title)
                                        .size(16.5)
                                        .strong()
                                        .color(if cur_track_info.is_some() {
                                            TEXT_PRIMARY
                                        } else {
                                            TEXT_MUTED
                                        }),
                                )
                                .truncate(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if let Some((_, badge, is_lossless, _)) = &cur_track_info {
                                        let col = if *is_lossless { TEXT_MUTED } else { AMBER };
                                        ui.label(egui::RichText::new(badge).size(10.5).color(col));
                                    }
                                },
                            );
                        });

                        ui.add_space(6.0);
                        self.draw_direct_telemetry_strip(
                            ui,
                            snap.as_ref(),
                            chain_summary.as_deref(),
                        );

                        ui.add_space(6.0);
                        self.draw_eq_response_graph(ui, d_active, is_d2);
                        ui.add_space(6.0);

                        let (pl, pr, rl, rr) = if d_active {
                            let (pl, pr, rl, rr, _) = self.dsp_control.telemetry.snapshot();
                            (pl, pr, rl, rr)
                        } else {
                            (0.0, 0.0, 0.0, 0.0)
                        };
                        Self::draw_led_meter(ui, "L", pl, rl);
                        Self::draw_led_meter(ui, "R", pr, rr);

                        if let Some(ref s) = snap {
                            let has_issue =
                                s.underruns > 0 || s.dropped_events > 0 || s.silence_frames > 0;
                            ui.label(
                                egui::RichText::new(format!(
                                    "Underruns: {} · Drop/Err: {} evt · Silence: {} fr",
                                    s.underruns, s.dropped_events, s.silence_frames
                                ))
                                .size(10.2)
                                .color(if has_issue { AMBER } else { TEXT_MUTED }),
                            );
                            if let Some(ref stream_err) = s.error {
                                ui.label(
                                    egui::RichText::new(format!("Lỗi luồng phát: {stream_err}"))
                                        .size(10.5)
                                        .color(RED_LED),
                                );
                            }
                        }

                        ui.add_space(8.0);

                        // Seek slider + mm:ss / mm:ss
                        let duration = snap
                            .as_ref()
                            .map(|s| s.duration_secs)
                            .or_else(|| cur_track_info.as_ref().map(|(_, _, _, dur)| *dur))
                            .unwrap_or(0.0);
                        let live_pos = snap.as_ref().map(|s| s.position_secs).unwrap_or(0.0);
                        if self.seek_drag_track_idx != self.current_track_idx {
                            self.seek_drag_secs = None;
                            self.seek_drag_track_idx = None;
                        }
                        let mut slider_pos = self
                            .seek_drag_secs
                            .unwrap_or(live_pos)
                            .clamp(0.0, duration.max(0.0));

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(Self::format_mm_ss(slider_pos))
                                    .monospace()
                                    .size(11.0)
                                    .color(TEXT_PRIMARY),
                            );
                            let slider_w = (ui.available_width() - 52.0).max(80.0);
                            let slider_resp = ui.push_id(self.current_track_idx, |ui| {
                                ui.spacing_mut().slider_width = slider_w;
                                ui.visuals_mut().selection.bg_fill = ACCENT;
                                ui.add_enabled(
                                    d_active && duration > 0.0,
                                    egui::Slider::new(&mut slider_pos, 0.0..=duration.max(1.0))
                                        .show_value(false),
                                )
                            });
                            let resp = slider_resp.inner;
                            if resp.dragged() {
                                self.seek_drag_secs = Some(slider_pos);
                                self.seek_drag_track_idx = self.current_track_idx;
                            } else if resp.drag_stopped() {
                                let target = resolve_seek_drag_commit(
                                    self.seek_drag_secs.take(),
                                    self.seek_drag_track_idx.take(),
                                    self.current_track_idx,
                                    slider_pos,
                                );
                                if let (Some(target), Some(ref player)) =
                                    (target, &self.direct_player)
                                {
                                    player.seek(target);
                                }
                            } else if resp.changed() {
                                self.seek_drag_secs = None;
                                self.seek_drag_track_idx = None;
                                if let Some(ref player) = self.direct_player {
                                    player.seek(slider_pos);
                                }
                            } else if !resp.is_pointer_button_down_on()
                                && self.seek_drag_secs.is_some()
                            {
                                self.seek_drag_secs = None;
                                self.seek_drag_track_idx = None;
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(Self::format_mm_ss(duration))
                                            .monospace()
                                            .size(11.0)
                                            .color(TEXT_MUTED),
                                    );
                                },
                            );
                        });

                        ui.add_space(6.0);

                        // Dead-center balanced Transport Controls (Play/Pause sits squarely at center)
                        ui.horizontal(|ui| {
                            let btn_s = 34.0_f32;
                            let play_s = 38.0_f32;
                            let gap = 16.0_f32;
                            let group_w = btn_s + gap + btn_s + gap + play_s + gap + btn_s + gap + btn_s;
                            let pad = ((ui.available_width() - group_w) * 0.5).max(0.0);
                            if pad > 0.0 {
                                ui.add_space(pad);
                            }
                            ui.spacing_mut().item_spacing.x = gap;

                            // Invisible left spacer matching Stop width so Play/Pause is dead-center
                            ui.allocate_exact_size(egui::vec2(btn_s, btn_s), egui::Sense::hover());

                            if Self::draw_transport_btn(
                                ui,
                                "prev",
                                egui::vec2(btn_s, btn_s),
                                !self.playlist.is_empty(),
                                false,
                                "Bài trước",
                            ) {
                                self.play_prev_track();
                            }

                            let play_kind = if is_playing { "pause" } else { "play" };
                            let play_tip = if is_playing {
                                "Tạm dừng"
                            } else if is_paused {
                                "Tiếp tục phát"
                            } else {
                                "Phát"
                            };
                            if Self::draw_transport_btn(
                                ui,
                                play_kind,
                                egui::vec2(play_s, play_s),
                                !self.playlist.is_empty(),
                                true,
                                play_tip,
                            ) {
                                if let Some(ref player) = self.direct_player {
                                    player.toggle_pause();
                                } else {
                                    let idx = self
                                        .current_track_idx
                                        .filter(|&i| i < self.playlist.len())
                                        .unwrap_or(0);
                                    self.play_track_at_with_options(
                                        idx,
                                        StartOptions::default(),
                                    );
                                }
                            }

                            if Self::draw_transport_btn(
                                ui,
                                "next",
                                egui::vec2(btn_s, btn_s),
                                !self.playlist.is_empty(),
                                false,
                                "Bài tiếp theo",
                            ) {
                                self.play_next_track();
                            }

                            if Self::draw_transport_btn(
                                ui,
                                "stop",
                                egui::vec2(btn_s, btn_s),
                                d_active,
                                false,
                                "Dừng phát",
                            ) {
                                self.stop_direct_player();
                                self.status_msg = "Đã dừng phát trực tiếp".into();
                            }
                        });
                    });

                    // Lower card: D1 2x2 Bit-Perfect Verification vs D2 live 64-bit DSP deck
                    if !is_d2 {
                        Self::studio_card().show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("Trạng thái Bit-Perfect")
                                    .size(12.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.add_space(6.0);

                            let (rate_txt, bits_txt, mixer_txt, dsp_txt) = match &snap {
                                Some(s) if s.negotiated_rate > 0 => {
                                    let rate_s = if s.is_resampling {
                                        format!(
                                            "{} (SRC đang bật)",
                                            Self::format_rate_short(s.negotiated_rate)
                                        )
                                    } else {
                                        format!(
                                            "{} (Khóa gốc)",
                                            Self::format_rate_short(s.negotiated_rate)
                                        )
                                    };
                                    let bits_s = if s.is_bit_perfect_verified && s.error.is_none() {
                                        format!("Nguyên bản ({}-bit)", s.negotiated_bits)
                                    } else {
                                        format!("{}-bit (Chưa xác minh)", s.negotiated_bits)
                                    };
                                    (rate_s, bits_s, "Đã bỏ qua", "Tắt (Bit-Exact)")
                                }
                                _ => (
                                    "Chờ phát".to_string(),
                                    "Chờ phát".to_string(),
                                    "Bỏ qua khi phát",
                                    "Tắt (Bit-Exact)",
                                ),
                            };

                            ui.columns(2, |cols| {
                                cols[0].label(
                                    egui::RichText::new("Sample Rate")
                                        .size(10.8)
                                        .color(TEXT_MUTED),
                                );
                                cols[0].label(
                                    egui::RichText::new(rate_txt)
                                        .size(12.2)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                cols[0].add_space(8.0);
                                cols[0].label(
                                    egui::RichText::new("Lõi DSP").size(10.8).color(TEXT_MUTED),
                                );
                                cols[0].label(
                                    egui::RichText::new(dsp_txt)
                                        .size(12.2)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );

                                cols[1].label(
                                    egui::RichText::new("Windows Mixer")
                                        .size(10.8)
                                        .color(TEXT_MUTED),
                                );
                                cols[1].label(
                                    egui::RichText::new(mixer_txt)
                                        .size(12.2)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                cols[1].add_space(8.0);
                                cols[1].label(
                                    egui::RichText::new("Độ sâu bit")
                                        .size(10.8)
                                        .color(TEXT_MUTED),
                                );
                                cols[1].label(
                                    egui::RichText::new(bits_txt)
                                        .size(12.2)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                            });

                            if snap
                                .as_ref()
                                .is_some_and(|s| s.track.as_ref().is_some_and(|t| !t.is_lossless))
                            {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(
                                        "Lưu ý: File hiện tại là định dạng nén (lossy). Đầu ra vẫn bỏ qua SRC/DSP nhưng không phải Bit-Perfect nguồn lossless.",
                                    )
                                    .size(10.8)
                                    .color(AMBER),
                                );
                            }

                            ui.add_space(8.0);
                            if ui
                                .add(egui::Button::new(
                                    egui::RichText::new(
                                        "Chuyển sang D2 (Hi-Res DSP f64) để chỉnh EQ / Âm lượng số",
                                    )
                                    .size(11.0),
                                ))
                                .clicked()
                            {
                                self.switch_direct_mode(DirectPlayMode::DirectDsp);
                            }
                        });
                    } else {
                        self.draw_dsp_volume_and_tone_card(ui);
                        self.draw_dsp_switches_card(ui);
                    }
                },
            );
        });
    }
}

impl eframe::App for PureAudioApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_chime();
        self.flush_config_if_dirty(false);

        if let Some(err) = self.engine.as_ref().and_then(|e| e.runtime_error()) {
            let stop_warn = self.stop_system_engine();
            self.error_msg = Some(err);
            if let Some(warn) = stop_warn {
                remember_recovery_warning(&mut self.recovery_warning, warn);
            }
            self.status_msg = "Đã dừng Tab 1 do thiết bị gặp lỗi / ngắt kết nối".into();
            self.refresh_topology();
        }

        self.poll_direct_player_auto_advance();

        if self.engine.is_some() || self.direct_player.is_some() || self.chime.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else {
            if self.config_dirty {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            if self.last_scan.elapsed() > Duration::from_secs(10) {
                self.refresh_topology();
            }
        }

        let sys_active = self.engine.is_some();
        let direct_active = self.direct_player.is_some();
        let any_active = sys_active || direct_active;
        let has_vb_cable = self.topology.as_ref().is_some_and(|t| t.has_vb_cable());
        let hp_info = self.selected_headphone().cloned();

        // Slim WinUI footer status bar
        egui::TopBottomPanel::bottom("winui_footer")
            .frame(
                egui::Frame::none()
                    .fill(FOOTER_BG)
                    .stroke(egui::Stroke::new(1.0_f32, DIVIDER))
                    .inner_margin(egui::Margin::symmetric(16.0, 6.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let left_txt = match self.active_tab {
                        AppTab::SystemWide => {
                            "64-bit f64  ·  Độ trễ khoảng 0.2 giây  ·  TPDF Dither"
                        }
                        AppTab::DirectPlayer => {
                            "Symphonia 0.5  ·  Không cần VB-CABLE  ·  WASAPI Exclusive"
                        }
                    };
                    ui.label(egui::RichText::new(left_txt).size(10.5).color(TEXT_MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let right_txt = if sys_active || direct_active {
                            concat!("Đang phát  ·  v", env!("CARGO_PKG_VERSION"))
                        } else {
                            concat!("Sẵn sàng  ·  v", env!("CARGO_PKG_VERSION"))
                        };
                        ui.label(egui::RichText::new(right_txt).size(10.0).color(TEXT_MUTED));
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(egui::Margin::symmetric(18.0, 14.0)),
            )
            .show(ctx, |ui| {
                ui.scope(|ui| {
                    ui.visuals_mut().widgets.inactive.fg_stroke.color =
                        egui::Color32::from_rgb(90, 90, 90);
                    ui.visuals_mut().widgets.inactive.bg_fill =
                        egui::Color32::from_rgb(90, 90, 90);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets.inactive.fg_stroke.color = TEXT_PRIMARY;
                            ui.visuals_mut().widgets.inactive.bg_fill = CARD_INNER_BG;
                            let avail_w = (ui.available_width() - 12.0).max(640.0);
                            let container_w = avail_w.min(1320.0);
                            let side_pad = ((ui.available_width() - container_w) * 0.5).max(0.0);

                        ui.horizontal(|ui| {
                            if side_pad > 0.0 {
                                ui.add_space(side_pad);
                            }
                            ui.allocate_ui_with_layout(
                                egui::vec2(container_w, ui.available_height()),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    // === HEADER BAR ===
                                    ui.horizontal(|ui| {
                                        Self::draw_brand_emblem(ui, any_active);
                                        ui.add_space(4.0);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 0.0;
                                            ui.label(
                                                egui::RichText::new("PureAudio")
                                                    .size(17.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                            let hw_text = match &hp_info {
                                                Some(hp) => match &hp.detected_apo {
                                                    Some(apo) => {
                                                        format!(
                                                            "{} · Phát hiện {} (Exclusive render)",
                                                            hp.name, apo
                                                        )
                                                    }
                                                    None => {
                                                        format!("{} · Exclusive render", hp.name)
                                                    }
                                                },
                                                None => "Chưa phát hiện thiết bị tai nghe / DAC"
                                                    .to_string(),
                                            };
                                            ui.label(
                                                egui::RichText::new(hw_text)
                                                    .size(11.0)
                                                    .color(TEXT_MUTED),
                                            );
                                        });

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let (status_txt, dot_col) = if sys_active {
                                                    let txt = self
                                                        .active_format_str
                                                        .as_deref()
                                                        .unwrap_or("64-bit DSP · WASAPI Exclusive");
                                                    (txt, STATUS_GREEN)
                                                } else if direct_active {
                                                    if self.config.direct_mode
                                                        == DirectPlayMode::BitPerfect
                                                    {
                                                        ("D1 · Bit-Perfect", STATUS_GREEN)
                                                    } else {
                                                        ("D2 · Direct Hi-Res DSP", ACCENT)
                                                    }
                                                } else {
                                                    (
                                                        "Chế độ chờ",
                                                        egui::Color32::from_rgb(120, 120, 120),
                                                    )
                                                };
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    let (dr, _) = ui.allocate_exact_size(
                                                        egui::vec2(8.0, 8.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    ui.painter()
                                                        .circle_filled(dr.center(), 3.2, dot_col);
                                                    ui.label(
                                                        egui::RichText::new(status_txt)
                                                            .size(11.5)
                                                            .color(TEXT_MUTED),
                                                    );
                                                });
                                            },
                                        );
                                    });

                                    ui.add_space(6.0);

                                    // === WINUI PIVOT TABS ===
                                    self.draw_tab_switcher(ui, sys_active, direct_active);

                                    ui.add_space(8.0);

                                    let mut dismiss_error_msg = false;
                                    let mut retry_recovery_clicked = false;
                                    let recovery_pending = has_pending_recovery_state();
                                    let device_controls_locked =
                                        any_active || self.chime.is_some() || recovery_pending;
                                    for (is_recovery, dismissible, err) in self
                                        .recovery_warning
                                        .iter()
                                        .map(|e| (true, false, e))
                                        .chain(self.error_msg.iter().map(|e| (false, true, e)))
                                        .chain(self.scan_error.iter().map(|e| (false, false, e)))
                                        .chain(self.config_error.iter().map(|e| (false, false, e)))
                                    {
                                        egui::Frame::none()
                                            .fill(RED_INFOBAR_BG)
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                RED_LED.gamma_multiply(0.55),
                                            ))
                                            .rounding(6.0)
                                            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if is_recovery {
                                                                if ui
                                                                    .add_enabled(
                                                                        !any_active
                                                                            && self.chime.is_none(),
                                                                        egui::Button::new(
                                                                            egui::RichText::new(
                                                                                "Thử khôi phục",
                                                                            )
                                                                            .size(11.0),
                                                                        ),
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    retry_recovery_clicked = true;
                                                                }
                                                            } else if dismissible {
                                                                let close_btn = egui::Button::new(
                                                                    egui::RichText::new("×")
                                                                        .size(13.0)
                                                                        .color(
                                                                            egui::Color32::from_rgb(
                                                                                254, 202, 202,
                                                                            ),
                                                                        ),
                                                                )
                                                                .fill(egui::Color32::TRANSPARENT)
                                                                .stroke(egui::Stroke::NONE)
                                                                .rounding(4.0);
                                                                if ui
                                                                    .add(close_btn)
                                                                    .on_hover_text("Đóng thông báo")
                                                                    .clicked()
                                                                {
                                                                    dismiss_error_msg = true;
                                                                }
                                                            }
                                                            ui.with_layout(
                                                                egui::Layout::left_to_right(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            egui::RichText::new(err)
                                                                                .size(11.5)
                                                                                .color(
                                                                                    egui::Color32::from_rgb(
                                                                                        254, 202, 202,
                                                                                    ),
                                                                                ),
                                                                        )
                                                                        .wrap(),
                                                                    );
                                                                },
                                                            );
                                                        },
                                                    );
                                                });
                                            });
                                        ui.add_space(4.0);
                                    }
                                    if retry_recovery_clicked {
                                        self.retry_recovery();
                                    }
                                    if dismiss_error_msg {
                                        self.error_msg = None;
                                    }

                                    // === ACTIVE TAB BODY ===
                                    match self.active_tab {
                                        AppTab::SystemWide => {
                                            self.draw_system_wide_tab(
                                                ui,
                                                container_w,
                                                has_vb_cable,
                                                hp_info.as_ref(),
                                            );
                                        }
                                        AppTab::DirectPlayer => {
                                            self.draw_direct_player_tab(
                                                ui,
                                                container_w,
                                                device_controls_locked,
                                                hp_info.as_ref(),
                                            );
                                        }
                                    }
                                },
                            );
                        });
                    });
                });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_system_engine();
        self.stop_direct_player();
        self.flush_config_if_dirty(true);
    }
}

fn resolve_seek_drag_commit(
    drag_secs: Option<f64>,
    drag_track_idx: Option<usize>,
    current_track_idx: Option<usize>,
    slider_pos: f64,
) -> Option<f64> {
    if drag_track_idx.is_some() && drag_track_idx == current_track_idx {
        Some(drag_secs.unwrap_or(slider_pos))
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AutoAdvanceAction {
    None,
    SurfaceErrorOnly { err: String },
    StopWithError { err: String, status_msg: &'static str },
    StopSilently,
    AdvanceOrFinish,
}

fn decide_auto_advance(status: PlaybackStatus, stream_err: Option<String>) -> AutoAdvanceAction {
    if let Some(err) = stream_err {
        return match status {
            PlaybackStatus::Stopped => AutoAdvanceAction::StopWithError {
                err,
                status_msg: "Luồng phát đã dừng do lỗi",
            },
            PlaybackStatus::Ended => AutoAdvanceAction::StopWithError {
                err,
                status_msg: "Bài hát kết thúc với cảnh báo lỗi giải mã",
            },
            _ => AutoAdvanceAction::SurfaceErrorOnly { err },
        };
    }
    match status {
        PlaybackStatus::Stopped => AutoAdvanceAction::StopSilently,
        PlaybackStatus::Ended => AutoAdvanceAction::AdvanceOrFinish,
        _ => AutoAdvanceAction::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_failure_keeps_dirty_and_recovery_details_survive_retries() {
        let (mut dirty, mut err, mut last) = (true, None, Instant::now());
        finish_config_save(Err("locked".into()), &mut dirty, &mut err, &mut last);
        assert!(dirty && err.as_ref().unwrap().contains("locked"));
        finish_config_save(Ok(()), &mut dirty, &mut err, &mut last);
        assert!(!dirty && err.is_none());
        let mut warning = Some("specific path".into());
        for _ in 0..2 {
            remember_recovery_warning(&mut warning, "retry".into());
        }
        assert_eq!(warning.as_deref(), Some("specific path\nretry"));
    }

    #[test]
    fn locked_config_preserves_original_then_retries_latest_change() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("pureaudio_cfg_retry_{}", std::process::id()));
        let path = dir.join("retry.json");
        let mut cfg = AppConfig::default();
        save_config_to(&path, &cfg).unwrap();
        let original = std::fs::read(&path).unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
        let (mut dirty, mut err, mut last) = (true, None, Instant::now());
        cfg.dsp.volume_percent = 41.0;
        finish_config_save(save_config_to(&path, &cfg), &mut dirty, &mut err, &mut last);
        assert!(dirty && err.is_some());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        drop(lock);
        cfg.dsp.volume_percent = 42.0;
        finish_config_save(save_config_to(&path, &cfg), &mut dirty, &mut err, &mut last);
        assert!(!dirty && err.is_none());
        let read: AppConfig = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(read.dsp.volume_percent, 42.0);
        std::fs::remove_file(path).unwrap();
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn rescan_only_clears_scan_errors() {
        let config = AppConfig::default();
        let mut app = PureAudioApp {
            dsp_control: SharedDspControl::new(config.dsp.clone()),
            config,
            topology: None,
            engine: None,
            active_tab: AppTab::DirectPlayer,
            direct_player: None,
            playlist: vec![],
            current_track_idx: None,
            seek_drag_secs: None,
            seek_drag_track_idx: None,
            pending_d1_confirm: None,
            status_msg: String::new(),
            error_msg: Some("restore failed".into()),
            recovery_warning: Some("Cảnh báo khôi phục chưa hoàn tất".into()),
            scan_error: None,
            config_dirty: false,
            config_error: None,
            chime: None,
            last_config_edit: Instant::now(),
            last_scan: Instant::now() - Duration::from_secs(12),
            active_format_str: None,
        };
        let previous = app.last_scan;
        app.apply_device_scan(Err("offline".into()));
        assert!(app.last_scan > previous);
        assert!(app.scan_error.is_some());
        assert_eq!(app.error_msg.as_deref(), Some("restore failed"));
        assert_eq!(
            app.recovery_warning.as_deref(),
            Some("Cảnh báo khôi phục chưa hoàn tất")
        );
        app.apply_device_scan(Ok(AudioTopology {
            render_devices: vec![],
            capture_devices: vec![],
            default_render_id: None,
            preferred_headphone_id: None,
            cable_input_id: None,
            cable_output_id: None,
        }));
        assert!(app.scan_error.is_none());
        assert_eq!(app.error_msg.as_deref(), Some("restore failed"));
        assert_eq!(
            app.recovery_warning.as_deref(),
            Some("Cảnh báo khôi phục chưa hoàn tất")
        );
    }

    #[test]
    fn broken_config_is_backed_up_before_the_next_save_overwrites_it() {
        let dir = std::env::temp_dir().join(format!("pureaudio_cfg_broken_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let backups = || -> Vec<Vec<u8>> {
            std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "bak"))
                .map(|p| std::fs::read(p).unwrap())
                .collect()
        };

        // No file yet: defaults, and nothing to warn about.
        assert!(load_config_from(&path, None).1.is_none());

        let mut cfg = AppConfig::default();
        cfg.dsp.volume_percent = 35.0;
        save_config_to(&path, &cfg).unwrap();
        let (loaded, warning) = load_config_from(&path, None);
        assert_eq!(loaded.dsp.volume_percent, 35.0);
        assert!(warning.is_none() && backups().is_empty());

        // A file cut off halfway must survive the next save, with one copy however often we start.
        let mut broken = std::fs::read(&path).unwrap();
        broken.truncate(broken.len() / 2);
        std::fs::write(&path, &broken).unwrap();
        for _ in 0..2 {
            let (loaded, warning) = load_config_from(&path, None);
            assert_eq!(
                loaded.dsp.volume_percent,
                AppConfig::default().dsp.volume_percent
            );
            assert!(warning.unwrap().contains(".bak"));
        }
        save_config_to(&path, &cfg).unwrap();
        assert_eq!(backups(), [broken]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_settings_are_only_taken_over_while_there_is_no_config() {
        let dir = std::env::temp_dir().join(format!("pureaudio_cfg_legacy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let legacy = dir.join("pure_audio_config.json");
        let mut old = AppConfig::default();
        old.dsp.volume_percent = 97.5;
        save_config_to(&legacy, &old).unwrap();

        // First start of a newer version: the old settings are taken over without a warning.
        let (loaded, warning) = load_config_from(&path, Some(legacy.clone()));
        assert_eq!(loaded.dsp.volume_percent, 97.5);
        assert!(warning.is_none());

        // A broken config must not bring the old, much louder volume back.
        std::fs::write(&path, b"{ broken").unwrap();
        let (loaded, warning) = load_config_from(&path, Some(legacy.clone()));
        let default_volume = AppConfig::default().dsp.volume_percent;
        assert_eq!(loaded.dsp.volume_percent, default_volume);
        assert!(warning.unwrap().contains(&format!("{default_volume:.0}%")));

        // The same when it cannot be read at all (here: a folder with that name).
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let (loaded, warning) = load_config_from(&path, Some(legacy));
        assert_eq!(loaded.dsp.volume_percent, default_volume);
        assert!(warning.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_save_config_to_atomic_overwrite_and_no_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!(
            "pure_audio_ui_cfg_test_{}_{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let path = dir.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.dsp.volume_percent = 42.0;
        save_config_to(&path, &cfg).expect("initial save");
        assert!(path.exists());
        assert!(!config_tmp_path(&path).exists());

        cfg.dsp.volume_percent = 77.5;
        cfg.direct_mode = DirectPlayMode::DirectDsp;
        save_config_to(&path, &cfg).expect("atomic overwrite");
        assert!(!config_tmp_path(&path).exists());

        let loaded: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!((loaded.dsp.volume_percent - 77.5).abs() < 1e-4);
        assert_eq!(loaded.direct_mode, DirectPlayMode::DirectDsp);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_seek_drag_track_idx_guard_blocks_stale_seek_after_track_change() {
        // Matching track commits seek target
        assert_eq!(
            resolve_seek_drag_commit(Some(42.5), Some(0), Some(0), 42.5),
            Some(42.5)
        );
        // Track auto-advanced mid-drag: must NOT seek the new track
        assert_eq!(
            resolve_seek_drag_commit(Some(180.0), Some(0), Some(1), 180.0),
            None
        );
        // Drag cleared or missing track index: must NOT seek
        assert_eq!(resolve_seek_drag_commit(None, None, Some(1), 10.0), None);
    }

    #[test]
    fn test_decide_auto_advance_ended_with_error_stops_without_advancing() {
        let action = decide_auto_advance(
            PlaybackStatus::Ended,
            Some("decode error at packet 42".into()),
        );
        assert_eq!(
            action,
            AutoAdvanceAction::StopWithError {
                err: "decode error at packet 42".into(),
                status_msg: "Bài hát kết thúc với cảnh báo lỗi giải mã",
            }
        );
    }

    #[test]
    fn test_decide_auto_advance_stopped_with_error_stops_without_advancing() {
        let action = decide_auto_advance(
            PlaybackStatus::Stopped,
            Some("WASAPI GetBuffer failed".into()),
        );
        assert_eq!(
            action,
            AutoAdvanceAction::StopWithError {
                err: "WASAPI GetBuffer failed".into(),
                status_msg: "Luồng phát đã dừng do lỗi",
            }
        );
    }

    #[test]
    fn test_decide_auto_advance_playing_with_error_keeps_playing() {
        let action = decide_auto_advance(
            PlaybackStatus::Playing,
            Some("recoverable frame error".into()),
        );
        assert_eq!(
            action,
            AutoAdvanceAction::SurfaceErrorOnly {
                err: "recoverable frame error".into(),
            }
        );
    }

    #[test]
    fn test_decide_auto_advance_ended_clean_advances() {
        assert_eq!(
            decide_auto_advance(PlaybackStatus::Ended, None),
            AutoAdvanceAction::AdvanceOrFinish
        );
        assert_eq!(
            decide_auto_advance(PlaybackStatus::Stopped, None),
            AutoAdvanceAction::StopSilently
        );
        assert_eq!(
            decide_auto_advance(PlaybackStatus::Playing, None),
            AutoAdvanceAction::None
        );
    }
}
