use crate::audio::devices::{
    recover_from_previous_crash, scan_audio_topology, AudioDeviceInfo, AudioTopology,
};
use crate::audio::wasapi_engine::{play_exclusive_test_chime, PureAudioEngine};
use crate::dsp::fir_eq::{compute_eq_curve_db, parse_autoeq_txt, EqPreset};
use crate::dsp::{DspSettings, SharedDspControl};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Studio Obsidian & Emerald/Cyan Palette
const BG_OBSIDIAN: egui::Color32 = egui::Color32::from_rgb(9, 12, 18);
const CARD_BG: egui::Color32 = egui::Color32::from_rgb(17, 22, 34);
const CARD_INNER_BG: egui::Color32 = egui::Color32::from_rgb(22, 29, 44);
const CARD_BORDER: egui::Color32 = egui::Color32::from_rgb(31, 41, 55);
const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(241, 245, 249);
const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(148, 163, 184);
const EMERALD: egui::Color32 = egui::Color32::from_rgb(16, 185, 129);
const EMERALD_BRIGHT: egui::Color32 = egui::Color32::from_rgb(52, 211, 153);
const CYAN: egui::Color32 = egui::Color32::from_rgb(34, 211, 238);
const AMBER: egui::Color32 = egui::Color32::from_rgb(245, 158, 11);
const RED_LED: egui::Color32 = egui::Color32::from_rgb(239, 68, 68);
const VIOLET: egui::Color32 = egui::Color32::from_rgb(139, 92, 246);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    pub dsp: DspSettings,
    pub selected_headphone_id: Option<String>,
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

fn load_config() -> AppConfig {
    let path = config_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(cfg) = serde_json::from_str::<AppConfig>(&text) {
            return cfg;
        }
    }
    if let Some(legacy) = legacy_config_path() {
        if legacy != path {
            if let Ok(text) = std::fs::read_to_string(&legacy) {
                if let Ok(cfg) = serde_json::from_str::<AppConfig>(&text) {
                    return cfg;
                }
            }
        }
    }
    AppConfig::default()
}

fn save_config(cfg: &AppConfig) {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(path, json);
    }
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

pub struct PureAudioApp {
    config: AppConfig,
    topology: Option<AudioTopology>,
    dsp_control: Arc<SharedDspControl>,
    engine: Option<PureAudioEngine>,
    status_msg: String,
    error_msg: Option<String>,
    last_scan: Instant,
    active_format_str: Option<String>,
}

impl PureAudioApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_vietnamese_fonts(&cc.egui_ctx);
        Self::apply_studio_theme(&cc.egui_ctx);

        let recovered_msg = recover_from_previous_crash();
        let mut config = load_config();
        let topology = scan_audio_topology().ok();
        if config.selected_headphone_id.is_none() {
            config.selected_headphone_id = topology
                .as_ref()
                .and_then(|t| t.preferred_headphone_id.clone());
        }

        let dsp_control = SharedDspControl::new(config.dsp.clone());

        Self {
            config,
            topology,
            dsp_control,
            engine: None,
            status_msg: recovered_msg
                .unwrap_or_else(|| "Sẵn sàng kích hoạt đường truyền 64-bit Exclusive".into()),
            error_msg: None,
            last_scan: Instant::now(),
            active_format_str: None,
        }
    }

    fn apply_studio_theme(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(12.0, 7.0);
        style.visuals = egui::Visuals::dark();
        style.visuals.window_fill = BG_OBSIDIAN;
        style.visuals.panel_fill = BG_OBSIDIAN;
        style.visuals.extreme_bg_color = egui::Color32::from_rgb(13, 17, 26);
        style.visuals.widgets.noninteractive.bg_fill = CARD_BG;
        style.visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT_MUTED);
        style.visuals.widgets.inactive.bg_fill = CARD_INNER_BG;
        style.visuals.widgets.inactive.weak_bg_fill = CARD_INNER_BG;
        style.visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT_PRIMARY);
        style.visuals.widgets.inactive.rounding = egui::Rounding::same(8.0);
        style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(31, 41, 59);
        style.visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(31, 41, 59);
        style.visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
        style.visuals.widgets.hovered.rounding = egui::Rounding::same(8.0);
        style.visuals.widgets.active.bg_fill = EMERALD;
        style.visuals.widgets.active.weak_bg_fill = EMERALD;
        style.visuals.widgets.active.rounding = egui::Rounding::same(8.0);
        style.visuals.selection.bg_fill = EMERALD;
        style.visuals.selection.stroke = egui::Stroke::new(1.0_f32, EMERALD_BRIGHT);
        ctx.set_style(style);
    }

    fn studio_card() -> egui::Frame {
        egui::Frame::none()
            .fill(CARD_BG)
            .stroke(egui::Stroke::new(1.0_f32, CARD_BORDER))
            .rounding(12.0)
            .inner_margin(egui::Margin::same(14.0))
    }

    fn refresh_topology(&mut self) {
        match scan_audio_topology() {
            Ok(topo) => {
                if self.config.selected_headphone_id.is_none() {
                    self.config.selected_headphone_id = topo.preferred_headphone_id.clone();
                }
                self.topology = Some(topo);
                self.last_scan = Instant::now();
                self.error_msg = None;
            }
            Err(e) => {
                self.error_msg = Some(format!("Không quét được thiết bị âm thanh: {e}"));
            }
        }
    }

    fn selected_headphone(&self) -> Option<&AudioDeviceInfo> {
        let topo = self.topology.as_ref()?;
        if let Some(ref sel) = self.config.selected_headphone_id {
            if let Some(dev) = topo.render_devices.iter().find(|d| &d.id == sel) {
                return Some(dev);
            }
        }
        topo.preferred_headphone_id
            .as_ref()
            .and_then(|id| topo.render_devices.iter().find(|d| &d.id == id))
    }

    fn toggle_optimizer(&mut self) {
        if let Some(mut eng) = self.engine.take() {
            let stop_warning = eng.stop();
            self.active_format_str = None;
            if let Some(warn) = stop_warning {
                self.error_msg = Some(warn);
                self.status_msg = "Đã dừng âm thanh — còn cảnh báo khôi phục".into();
            } else {
                self.error_msg = None;
                self.status_msg = "Đã tắt — Khôi phục loa mặc định Windows".into();
            }
            self.refresh_topology();
            return;
        }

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

        let prev_default = topo.default_render_id.clone().filter(|id| id != &cable_in);

        match PureAudioEngine::start(
            &cable_in,
            topo.cable_output_id.as_deref(),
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
            }
            Err(e) => {
                self.error_msg = Some(e);
            }
        }
    }

    fn sync_dsp_live(&self) {
        self.dsp_control.update_settings(self.config.dsp.clone());
        save_config(&self.config);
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
        let Some(hp_id) = self.selected_headphone().map(|d| d.id.clone()) else {
            self.error_msg = Some("Không tìm thấy tai nghe dây để test Exclusive.".into());
            return;
        };
        if self.engine.is_some() {
            self.error_msg = Some("Hãy tắt tối ưu trước khi phát âm thanh test trực tiếp.".into());
            return;
        }
        match play_exclusive_test_chime(&hp_id) {
            Ok(fmt) => {
                self.error_msg = None;
                self.status_msg = format!("Test Exclusive OK: {}", fmt.description());
            }
            Err(e) => {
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

    /// Custom-painted sound-wave emblem in the header.
    fn draw_brand_emblem(ui: &mut egui::Ui, is_active: bool) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
        let p = ui.painter();
        let accent = if is_active { EMERALD } else { CYAN };

        p.rect_filled(rect, 10.0, accent.gamma_multiply(0.14));
        p.rect_stroke(
            rect,
            10.0,
            egui::Stroke::new(1.0_f32, accent.gamma_multiply(0.45)),
        );

        let heights = [8.0_f32, 16.0, 22.0, 14.0, 9.0];
        let bar_w = 2.6_f32;
        let gap = 2.4_f32;
        let total_w = (heights.len() as f32) * bar_w + ((heights.len() - 1) as f32) * gap;
        let start_x = rect.center().x - total_w * 0.5;
        let cy = rect.center().y;

        for (i, &h) in heights.iter().enumerate() {
            let x = start_x + (i as f32) * (bar_w + gap);
            let bar = egui::Rect::from_min_max(
                egui::pos2(x, cy - h * 0.5),
                egui::pos2(x + bar_w, cy + h * 0.5),
            );
            p.rect_filled(bar, 1.5, accent);
        }
    }

    /// Custom-painted circular glowing 1-Click Power Orb (`156 x 156`).
    fn draw_power_orb(&mut self, ui: &mut egui::Ui, is_active: bool, time: f64) -> bool {
        let size = egui::vec2(156.0, 156.0);
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        let center = rect.center();
        let p = ui.painter();

        let hovered = resp.hovered();
        let pulse = if is_active {
            0.5 + 0.5 * ((time * 2.6).sin() as f32)
        } else {
            0.0
        };

        let accent = if is_active { EMERALD_BRIGHT } else { CYAN };

        // Outer halo rings
        if is_active {
            let halo_r = 69.0 + pulse * 6.0;
            p.circle_filled(center, halo_r, EMERALD.gamma_multiply(0.10 + 0.08 * pulse));
            p.circle_stroke(
                center,
                halo_r,
                egui::Stroke::new(1.5_f32, EMERALD.gamma_multiply(0.32 + 0.25 * pulse)),
            );
        } else if hovered {
            p.circle_filled(center, 70.0, CYAN.gamma_multiply(0.08));
        }

        // Metallic outer bezel
        p.circle_filled(center, 60.0, egui::Color32::from_rgb(15, 20, 31));
        let ring_color = if is_active {
            EMERALD
        } else if hovered {
            CYAN.gamma_multiply(0.85)
        } else {
            egui::Color32::from_rgb(51, 65, 85)
        };
        p.circle_stroke(center, 60.0, egui::Stroke::new(2.5_f32, ring_color));

        // Inner recessed disc
        let inner_bg = if is_active {
            egui::Color32::from_rgb(12, 42, 34)
        } else if hovered {
            egui::Color32::from_rgb(22, 31, 48)
        } else {
            egui::Color32::from_rgb(19, 25, 38)
        };
        p.circle_filled(center, 50.0, inner_bg);
        p.circle_stroke(
            center,
            50.0,
            egui::Stroke::new(1.0_f32, accent.gamma_multiply(if is_active { 0.45 } else { 0.2 })),
        );

        // Vector Power Symbol (broken circle arc + top vertical stem)
        let icon_color = if is_active {
            egui::Color32::WHITE
        } else if hovered {
            CYAN
        } else {
            TEXT_PRIMARY
        };
        let arc_r = 18.0_f32;
        let gap_angle = 0.58_f32; // radians from top (-PI/2)
        let start_a = -PI * 0.5 + gap_angle;
        let end_a = 1.5 * PI - gap_angle;
        let steps = 28;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = (i as f32) / (steps as f32);
            let a = start_a + t * (end_a - start_a);
            pts.push(egui::pos2(center.x + arc_r * a.cos(), center.y + arc_r * a.sin()));
        }
        p.add(egui::Shape::line(pts, egui::Stroke::new(3.2_f32, icon_color)));
        p.line_segment(
            [
                egui::pos2(center.x, center.y - arc_r - 3.5),
                egui::pos2(center.x, center.y - 2.0),
            ],
            egui::Stroke::new(3.2_f32, icon_color),
        );

        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        resp.clicked()
    }

    /// Custom-painted iOS/studio pill toggle switch.
    fn draw_toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> bool {
        let desired = egui::vec2(38.0, 20.0);
        let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
        if resp.clicked() {
            *on = !*on;
        }
        let how_on = ui.ctx().animate_bool_responsive(resp.id, *on);
        let p = ui.painter();

        let track_color = if *on {
            EMERALD.gamma_multiply(0.88)
        } else {
            egui::Color32::from_rgb(44, 54, 72)
        };
        let r = rect.height() * 0.5;
        p.rect_filled(rect, r, track_color);
        p.rect_stroke(
            rect,
            r,
            egui::Stroke::new(
                1.0_f32,
                if *on {
                    EMERALD_BRIGHT.gamma_multiply(0.6)
                } else {
                    egui::Color32::from_rgb(65, 78, 100)
                },
            ),
        );

        let knob_x = egui::lerp((rect.left() + r)..=(rect.right() - r), how_on);
        p.circle_filled(egui::pos2(knob_x, rect.center().y), r - 2.8, egui::Color32::WHITE);

        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.clicked()
    }

    /// Custom-painted 20 Hz - 20 kHz logarithmic EQ frequency response graph
    /// layered over a live 64-band translucent FFT spectrum analyzer.
    fn draw_eq_response_graph(&self, ui: &mut egui::Ui, is_active: bool) {
        let desired = egui::vec2(ui.available_width(), 108.0);
        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let p = ui.painter();

        p.rect_filled(rect, 8.0, egui::Color32::from_rgb(12, 16, 25));
        p.rect_stroke(rect, 8.0, egui::Stroke::new(1.0_f32, CARD_BORDER));

        let plot = rect.shrink2(egui::vec2(8.0, 8.0));
        let db_range = 8.0_f64; // +/- 8 dB display range

        // Horizontal dB gridlines (+4, 0, -4 dB)
        for &db in &[-4.0_f64, 0.0, 4.0] {
            let norm_y = 0.5 - (db / (2.0 * db_range));
            let y = plot.top() + (norm_y as f32) * plot.height();
            let col = if db == 0.0 {
                egui::Color32::from_rgb(55, 68, 90)
            } else {
                egui::Color32::from_rgb(28, 35, 48)
            };
            p.line_segment(
                [egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)],
                egui::Stroke::new(1.0_f32, col),
            );
        }

        // Vertical log-frequency gridlines (100Hz, 1kHz, 10kHz)
        let log_min = 20.0_f64.log10();
        let log_max = 20000.0_f64.log10();
        let freq_markers = [(100.0_f64, "100Hz"), (1000.0, "1kHz"), (10000.0, "10kHz")];
        for &(freq, _) in &freq_markers {
            let t = ((freq.log10() - log_min) / (log_max - log_min)) as f32;
            let x = plot.left() + t * plot.width();
            p.line_segment(
                [egui::pos2(x, plot.top()), egui::pos2(x, plot.bottom())],
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(28, 35, 48)),
            );
        }

        // Live 64-band translucent FFT spectrum bars behind the EQ curve
        let spectrum = self.dsp_control.telemetry.spectrum_snapshot();
        let num_bins = spectrum.len();
        if num_bins > 0 {
            let gap = 1.5_f32;
            let total_gap = gap * ((num_bins - 1) as f32);
            let bar_w = ((plot.width() - total_gap) / (num_bins as f32)).max(1.0);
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
                let bar_col = if self.config.dsp.ab_bypass {
                    AMBER.gamma_multiply(0.14 + 0.16 * amp)
                } else if is_active {
                    CYAN.gamma_multiply(0.16 + 0.22 * amp)
                } else {
                    egui::Color32::from_rgb(100, 116, 139).gamma_multiply(0.12)
                };
                p.rect_filled(bar_rect, 1.5, bar_col);

                let cap_rect = egui::Rect::from_min_size(
                    egui::pos2(x, bar_rect.top()),
                    egui::vec2(bar_w, 1.5_f32.min(bar_h)),
                );
                let cap_col = if self.config.dsp.ab_bypass {
                    AMBER.gamma_multiply(0.42)
                } else if is_active {
                    EMERALD_BRIGHT.gamma_multiply(0.38 + 0.24 * amp)
                } else {
                    egui::Color32::from_rgb(148, 163, 184).gamma_multiply(0.22)
                };
                p.rect_filled(cap_rect, 0.5, cap_col);
            }
        }

        // Compute EQ curve points from combined mastering + loudness + AutoEq bands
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
            egui::Color32::from_rgb(100, 116, 139)
        } else if is_active {
            EMERALD_BRIGHT
        } else {
            CYAN
        };

        // Translucent gradient mesh under the curve
        if !eq_flat {
            let mut mesh = egui::Mesh::default();
            let top_fill = curve_color.gamma_multiply(0.22);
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
            egui::Stroke::new(2.0_f32, curve_color),
        ));

        // Draw frequency axis labels on top for crisp legibility
        for &(freq, label) in &freq_markers {
            let t = ((freq.log10() - log_min) / (log_max - log_min)) as f32;
            let x = plot.left() + t * plot.width();
            p.text(
                egui::pos2(x + 3.0, plot.bottom() - 2.0),
                egui::Align2::LEFT_BOTTOM,
                label,
                egui::FontId::proportional(9.5),
                egui::Color32::from_rgb(148, 163, 184),
            );
        }

        if self.config.dsp.ab_bypass {
            p.text(
                egui::pos2(plot.left() + 4.0, plot.top() + 2.0),
                egui::Align2::LEFT_TOP,
                "BYPASS · ÂM GỐC (BÙ ÂM LƯỢNG)",
                egui::FontId::proportional(9.5),
                AMBER.gamma_multiply(0.9),
            );
        }
    }

    fn draw_tone_slider(
        ui: &mut egui::Ui,
        label: &str,
        value: &mut f32,
        accent: egui::Color32,
    ) -> bool {
        let mut changed = false;
        let display_val = if value.abs() < 0.05 { 0.0_f32 } else { *value };
        let val_color = if display_val.abs() > 0.05 {
            accent
        } else {
            TEXT_MUTED
        };

        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(label)
                    .size(11.5)
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let txt = if display_val == 0.0 {
                    "0.0 dB".to_string()
                } else {
                    format!("{display_val:+.1} dB")
                };
                ui.label(
                    egui::RichText::new(txt)
                        .monospace()
                        .strong()
                        .size(11.5)
                        .color(val_color),
                );
            });
        });

        ui.scope(|ui| {
            ui.spacing_mut().slider_width = ui.available_width();
            ui.visuals_mut().selection.bg_fill = accent;
            ui.visuals_mut().selection.stroke = egui::Stroke::new(1.0_f32, accent);
            if ui
                .add(
                    egui::Slider::new(value, -6.0_f32..=6.0_f32)
                        .step_by(0.5)
                        .show_value(false),
                )
                .changed()
            {
                if value.abs() < 0.05 {
                    *value = 0.0;
                }
                changed = true;
            }
        });

        changed
    }

    /// Segmented 32-LED stereo VU meter bar.
    fn draw_led_meter(ui: &mut egui::Ui, label: &str, peak: f32, rms: f32) {
        let peak_db = if peak > 1e-6 { 20.0 * peak.log10() } else { -60.0 };
        let rms_db = if rms > 1e-6 { 20.0 * rms.log10() } else { -60.0 };
        let norm_peak = ((peak_db + 60.0) / 60.0).clamp(0.0, 1.0);
        let norm_rms = ((rms_db + 60.0) / 60.0).clamp(0.0, 1.0);

        ui.horizontal(|ui| {
            ui.add_sized(
                [16.0, 12.0],
                egui::Label::new(
                    egui::RichText::new(label)
                        .monospace()
                        .strong()
                        .size(11.5)
                        .color(TEXT_MUTED),
                ),
            );
            let bar_w = (ui.available_width() - 68.0).max(80.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, 12.0), egui::Sense::hover());
            let p = ui.painter();

            let segments = 32usize;
            let gap = 2.0_f32;
            let seg_w = ((rect.width() - gap * ((segments - 1) as f32)) / (segments as f32)).max(2.0);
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
                    EMERALD
                };

                let fill = if i < rms_segs {
                    led_color
                } else if i < peak_segs {
                    led_color.gamma_multiply(0.55)
                } else {
                    egui::Color32::from_rgb(24, 31, 46)
                };
                p.rect_filled(seg_rect, 2.0, fill);
            }

            ui.add_sized(
                [58.0, 12.0],
                egui::Label::new(
                    egui::RichText::new(format!("{peak_db:>5.1} dB"))
                        .monospace()
                        .size(11.0)
                        .color(TEXT_MUTED),
                ),
            );
        });
    }

    /// Compact 1-line signal telemetry strip showing live In -> DSP -> Out chain & resampler status.
    fn draw_signal_telemetry_strip(&self, ui: &mut egui::Ui) {
        let (chain_txt, chain_color, badge_txt, badge_bg, badge_stroke, badge_fg, dot_col) =
            if let Some(ref eng) = self.engine {
                let (b_txt, b_bg, b_stroke, b_fg, d_col) = if eng.is_resampling() {
                    (
                        "Internal SRC: Active (FFT f64)",
                        AMBER.gamma_multiply(0.20),
                        AMBER.gamma_multiply(0.75),
                        egui::Color32::from_rgb(254, 243, 199),
                        AMBER,
                    )
                } else {
                    (
                        "Internal SRC: Bypassed",
                        egui::Color32::from_rgb(13, 51, 40),
                        EMERALD.gamma_multiply(0.65),
                        EMERALD_BRIGHT,
                        EMERALD_BRIGHT,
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
                    "Sẵn sàng · Chưa kích hoạt",
                    CARD_BG,
                    CARD_BORDER,
                    TEXT_MUTED,
                    egui::Color32::from_rgb(100, 116, 139),
                )
            };

        egui::Frame::none()
            .fill(CARD_INNER_BG)
            .stroke(egui::Stroke::new(1.0_f32, CARD_BORDER))
            .rounding(7.0)
            .inner_margin(egui::Margin::symmetric(8.0, 5.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::Frame::none()
                        .fill(badge_bg)
                        .stroke(egui::Stroke::new(1.0_f32, badge_stroke))
                        .rounding(10.0)
                        .inner_margin(egui::Margin::symmetric(7.0, 2.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let (dr, _) = ui.allocate_exact_size(
                                    egui::vec2(6.0, 6.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(dr.center(), 2.8, dot_col);
                                ui.label(
                                    egui::RichText::new(badge_txt)
                                        .size(9.8)
                                        .strong()
                                        .color(badge_fg),
                                );
                            });
                        });

                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(chain_txt)
                                    .size(10.0)
                                    .color(chain_color),
                            )
                            .truncate(),
                        );
                    });
                });
            });
    }

    fn draw_dsp_toggle_card(
        ui: &mut egui::Ui,
        title: &str,
        subtitle: &str,
        enabled: &mut bool,
    ) -> bool {
        let mut changed = false;
        let border = if *enabled {
            EMERALD.gamma_multiply(0.45)
        } else {
            CARD_BORDER
        };
        let fill = if *enabled {
            egui::Color32::from_rgb(16, 28, 34)
        } else {
            CARD_INNER_BG
        };

        egui::Frame::none()
            .fill(fill)
            .stroke(egui::Stroke::new(1.0_f32, border))
            .rounding(10.0)
            .inner_margin(egui::Margin::symmetric(10.0, 8.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .size(12.0)
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new(subtitle)
                                .size(10.5)
                                .color(TEXT_MUTED),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if Self::draw_toggle_switch(ui, enabled) {
                            changed = true;
                        }
                    });
                });
            });
        changed
    }

    fn draw_signal_path_card(&self, ui: &mut egui::Ui, is_active: bool, has_vb_cable: bool) {
        let hp_name = self
            .selected_headphone()
            .map(|d| d.name.as_str())
            .unwrap_or("Chưa cắm tai nghe dây");

        Self::studio_card().show(ui, |ui| {
            ui.label(
                egui::RichText::new("ĐƯỜNG TRUYỀN TÍN HIỆU")
                    .size(10.5)
                    .strong()
                    .color(TEXT_MUTED),
            );
            ui.add_space(4.0);

            let stages = [
                ("Windows Apps (Chrome, Spotify...)", is_active),
                ("VB-Audio Virtual Cable", is_active && has_vb_cable),
                ("PureAudio 64-bit Float DSP", is_active),
                ("WASAPI Exclusive 24-bit", is_active),
                (hp_name, true),
            ];

            for (idx, (label, lit)) in stages.iter().enumerate() {
                ui.horizontal(|ui| {
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 14.0), egui::Sense::hover());
                    let dot_col = if *lit {
                        if is_active {
                            EMERALD_BRIGHT
                        } else {
                            CYAN
                        }
                    } else {
                        egui::Color32::from_rgb(65, 76, 95)
                    };
                    ui.painter().circle_filled(dot_rect.center(), 4.0, dot_col);
                    ui.label(
                        egui::RichText::new(*label)
                            .size(11.5)
                            .color(if *lit { TEXT_PRIMARY } else { TEXT_MUTED }),
                    );
                });
                if idx + 1 < stages.len() {
                    let (line_rect, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 6.0), egui::Sense::hover());
                    ui.painter().line_segment(
                        [
                            egui::pos2(line_rect.center().x, line_rect.top()),
                            egui::pos2(line_rect.center().x, line_rect.bottom()),
                        ],
                        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(45, 55, 72)),
                    );
                }
            }
        });
    }
}

impl eframe::App for PureAudioApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.engine.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else if self.last_scan.elapsed() > Duration::from_secs(10) {
            self.refresh_topology();
        }

        let is_active = self.engine.is_some();
        let has_vb_cable = self.topology.as_ref().is_some_and(|t| t.has_vb_cable());
        let hp_info = self.selected_headphone().cloned();
        let time = ctx.input(|i| i.time);

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_OBSIDIAN).inner_margin(egui::Margin::same(16.0)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // Centered max-width container so full-screen / maximized window stays balanced
                    let avail_w = ui.available_width();
                    let container_w = avail_w.min(960.0);
                    let side_pad = ((avail_w - container_w) * 0.5).max(0.0);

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
                                    Self::draw_brand_emblem(ui, is_active);
                                    ui.add_space(4.0);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("PUREAUDIO")
                                                .size(19.0)
                                                .strong()
                                                .color(egui::Color32::WHITE),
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
                                            None => "Chưa phát hiện thiết bị tai nghe / DAC".to_string(),
                                        };
                                        ui.label(
                                            egui::RichText::new(hw_text)
                                                .size(11.5)
                                                .color(TEXT_MUTED),
                                        );
                                    });

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let (badge_txt, badge_bg, dot_col) = if is_active {
                                                (
                                                    "PURE 64-BIT EXCLUSIVE",
                                                    egui::Color32::from_rgb(13, 51, 40),
                                                    EMERALD_BRIGHT,
                                                )
                                            } else {
                                                (
                                                    "CHẾ ĐỘ CHỜ",
                                                    CARD_INNER_BG,
                                                    egui::Color32::from_rgb(100, 116, 139),
                                                )
                                            };
                                            egui::Frame::none()
                                                .fill(badge_bg)
                                                .stroke(egui::Stroke::new(1.0_f32, dot_col.gamma_multiply(0.5)))
                                                .rounding(16.0)
                                                .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        let (dr, _) = ui.allocate_exact_size(
                                                            egui::vec2(8.0, 8.0),
                                                            egui::Sense::hover(),
                                                        );
                                                        ui.painter().circle_filled(dr.center(), 3.5, dot_col);
                                                        ui.label(
                                                            egui::RichText::new(badge_txt)
                                                                .size(11.0)
                                                                .strong()
                                                                .color(egui::Color32::WHITE),
                                                        );
                                                    });
                                                });
                                        },
                                    );
                                });

                                ui.add_space(6.0);

                                if let Some(ref err) = self.error_msg {
                                    egui::Frame::none()
                                        .fill(egui::Color32::from_rgb(63, 15, 22))
                                        .stroke(egui::Stroke::new(1.0_f32, RED_LED.gamma_multiply(0.7)))
                                        .rounding(10.0)
                                        .inner_margin(10.0)
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(err)
                                                    .size(12.0)
                                                    .color(egui::Color32::from_rgb(254, 202, 202)),
                                            );
                                        });
                                    ui.add_space(4.0);
                                }

                                // === 2-COLUMN STUDIO DASHBOARD ===
                                let left_w = 300.0_f32;
                                let right_w = (container_w - left_w - 14.0).max(340.0);

                                ui.horizontal_top(|ui| {
                                    // --- LEFT COLUMN: POWER CORE + SIGNAL PATH + VB-CABLE ---
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(left_w, 0.0),
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            Self::studio_card().show(ui, |ui| {
                                                ui.vertical_centered(|ui| {
                                                    ui.add_space(6.0);
                                                    if self.draw_power_orb(ui, is_active, time) {
                                                        self.toggle_optimizer();
                                                    }
                                                    ui.add_space(8.0);
                                                    let title = if is_active {
                                                        "ĐANG TỐI ƯU ÂM THANH"
                                                    } else {
                                                        "BẬT TỐI ƯU 1 CHẠM"
                                                    };
                                                    ui.label(
                                                        egui::RichText::new(title)
                                                            .size(14.5)
                                                            .strong()
                                                            .color(if is_active {
                                                                EMERALD_BRIGHT
                                                            } else {
                                                                TEXT_PRIMARY
                                                            }),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(&self.status_msg)
                                                            .size(11.5)
                                                            .color(TEXT_MUTED),
                                                    );
                                                    ui.add_space(4.0);
                                                });
                                            });

                                            self.draw_signal_path_card(ui, is_active, has_vb_cable);

                                            if !has_vb_cable {
                                                egui::Frame::none()
                                                    .fill(egui::Color32::from_rgb(24, 21, 42))
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        VIOLET.gamma_multiply(0.65),
                                                    ))
                                                    .rounding(12.0)
                                                    .inner_margin(12.0)
                                                    .show(ui, |ui| {
                                                        ui.label(
                                                            egui::RichText::new("Thiếu VB-Cable (cài 1 lần)")
                                                                .strong()
                                                                .size(12.5)
                                                                .color(egui::Color32::from_rgb(221, 214, 254)),
                                                        );
                                                        ui.label(
                                                            egui::RichText::new(
                                                                "Cần VB-Cable để bắt âm thanh từ mọi App vào lõi 64-bit.",
                                                            )
                                                            .size(11.0)
                                                            .color(TEXT_MUTED),
                                                        );
                                                        ui.add_space(4.0);
                                                        if ui
                                                            .add_sized(
                                                                [ui.available_width(), 30.0],
                                                                egui::Button::new("Cài VB-Cable")
                                                                    .fill(VIOLET.gamma_multiply(0.35)),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.launch_vbcable_installer();
                                                        }
                                                        ui.horizontal(|ui| {
                                                            let half = (ui.available_width() - 8.0) * 0.5;
                                                            if ui
                                                                .add_sized(
                                                                    [half, 28.0],
                                                                    egui::Button::new("Test Exclusive"),
                                                                )
                                                                .clicked()
                                                            {
                                                                self.run_exclusive_chime_test();
                                                            }
                                                            if ui
                                                                .add_sized(
                                                                    [half, 28.0],
                                                                    egui::Button::new("Quét lại"),
                                                                )
                                                                .clicked()
                                                            {
                                                                self.refresh_topology();
                                                            }
                                                        });
                                                    });
                                            }
                                        },
                                    );

                                    ui.add_space(4.0);

                                    // --- RIGHT COLUMN: STUDIO DSP DECK ---
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(right_w, 0.0),
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            // Card 1: EQ Curve + Live Spectrum + LED VU Meters
                                            Self::studio_card().show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new("FIR EQ & PHỔ NHẠC")
                                                            .size(11.0)
                                                            .strong()
                                                            .color(TEXT_MUTED),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            let fmt_label = self
                                                                .active_format_str
                                                                .as_deref()
                                                                .unwrap_or("24-bit Exclusive Ready");
                                                            ui.label(
                                                                egui::RichText::new(fmt_label)
                                                                    .size(10.5)
                                                                    .color(if is_active {
                                                                        EMERALD_BRIGHT
                                                                    } else {
                                                                        CYAN
                                                                    }),
                                                            );

                                                            ui.add_space(6.0);

                                                            let bypassing = self.config.dsp.ab_bypass;
                                                            let (ab_text, ab_fill, ab_stroke, ab_fg) =
                                                                if bypassing {
                                                                    (
                                                                        "A/B: ÂM GỐC",
                                                                        AMBER.gamma_multiply(0.24),
                                                                        AMBER,
                                                                        egui::Color32::from_rgb(
                                                                            254, 243, 199,
                                                                        ),
                                                                    )
                                                                } else {
                                                                    (
                                                                        "A/B: ĐÃ CHỈNH",
                                                                        if is_active {
                                                                            EMERALD
                                                                                .gamma_multiply(0.20)
                                                                        } else {
                                                                            CARD_INNER_BG
                                                                        },
                                                                        if is_active {
                                                                            EMERALD
                                                                                .gamma_multiply(0.75)
                                                                        } else {
                                                                            egui::Color32::from_rgb(
                                                                                51, 65, 85,
                                                                            )
                                                                        },
                                                                        if is_active {
                                                                            EMERALD_BRIGHT
                                                                        } else {
                                                                            TEXT_PRIMARY
                                                                        },
                                                                    )
                                                                };

                                                            ui.scope(|ui| {
                                                                ui.spacing_mut().button_padding =
                                                                    egui::vec2(9.0, 2.5);
                                                                let ab_btn = egui::Button::new(
                                                                    egui::RichText::new(ab_text)
                                                                        .size(10.5)
                                                                        .strong()
                                                                        .color(ab_fg),
                                                                )
                                                                .fill(ab_fill)
                                                                .stroke(egui::Stroke::new(
                                                                    1.0_f32, ab_stroke,
                                                                ))
                                                                .rounding(12.0);
                                                                if ui
                                                                    .add(ab_btn)
                                                                    .on_hover_text(
                                                                        "A/B SO SÁNH nhanh giữa âm gốc và âm đã chỉnh DSP (tự bù âm lượng)",
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    self.config.dsp.ab_bypass =
                                                                        !self.config.dsp.ab_bypass;
                                                                    self.sync_dsp_live();
                                                                }
                                                            });
                                                        },
                                                    );
                                                });
                                                ui.add_space(4.0);
                                                self.draw_eq_response_graph(ui, is_active);
                                                ui.add_space(6.0);

                                                let (pl, pr, rl, rr, xruns) =
                                                    self.dsp_control.telemetry.snapshot();
                                                Self::draw_led_meter(ui, "L", pl, rl);
                                                Self::draw_led_meter(ui, "R", pr, rr);
                                                ui.add_space(4.0);
                                                self.draw_signal_telemetry_strip(ui);
                                                let (dropped_cap, silence_ins, drift_trim) =
                                                    self.dsp_control.telemetry.health_snapshot();
                                                if xruns > 0 || dropped_cap > 0 || silence_ins > 0 || drift_trim > 0 {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "Underruns: {xruns} · Dropped cap: {dropped_cap} fr · Silence: {silence_ins} fr · Drift trim: {drift_trim} fr"
                                                        ))
                                                        .size(10.5)
                                                        .color(AMBER),
                                                    );
                                                }
                                            });

                                            // Card 2: Volume + Preset Pills
                                            Self::studio_card().show(ui, |ui| {
                                                let mut changed = false;
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new("ÂM LƯỢNG SỐ 64-BIT")
                                                            .size(11.0)
                                                            .strong()
                                                            .color(TEXT_MUTED),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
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
                                                                .strong()
                                                                .size(12.0)
                                                                .color(EMERALD_BRIGHT),
                                                            );
                                                        },
                                                    );
                                                });

                                                ui.scope(|ui| {
                                                    ui.spacing_mut().slider_width = ui.available_width();
                                                    if ui
                                                        .add(
                                                            egui::Slider::new(
                                                                &mut self.config.dsp.volume_percent,
                                                                0.0..=100.0,
                                                            )
                                                            .show_value(false),
                                                        )
                                                        .changed()
                                                    {
                                                        changed = true;
                                                    }
                                                });

                                                ui.add_space(6.0);
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new("KÍCH ÂM LƯỢNG (GAIN BOOST)")
                                                            .size(11.0)
                                                            .strong()
                                                            .color(TEXT_MUTED),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            if self.config.dsp.gain_boost_db > 0.05
                                                                && ui.small_button("0 dB").clicked()
                                                            {
                                                                self.config.dsp.gain_boost_db = 0.0;
                                                                changed = true;
                                                            }
                                                            let boost_col = if self.config.dsp.gain_boost_db > 0.05 {
                                                                AMBER
                                                            } else {
                                                                CYAN
                                                            };
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "+{:.1} dB",
                                                                    self.config.dsp.gain_boost_db
                                                                ))
                                                                .monospace()
                                                                .strong()
                                                                .size(12.0)
                                                                .color(boost_col),
                                                            );
                                                        },
                                                    );
                                                });

                                                ui.scope(|ui| {
                                                    ui.spacing_mut().slider_width = ui.available_width();
                                                    if ui
                                                        .add(
                                                            egui::Slider::new(
                                                                &mut self.config.dsp.gain_boost_db,
                                                                0.0..=12.0,
                                                            )
                                                            .step_by(0.5)
                                                            .show_value(false),
                                                        )
                                                        .changed()
                                                    {
                                                        changed = true;
                                                    }
                                                });

                                                ui.add_space(6.0);
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(
                                                            "CHỈNH CHẤT ÂM (3-BAND MASTERING)",
                                                        )
                                                        .size(11.0)
                                                        .strong()
                                                        .color(TEXT_MUTED),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if ui
                                                                .small_button("Nạp AutoEq (.txt)")
                                                                .clicked()
                                                            {
                                                                self.import_autoeq_file();
                                                            }
                                                            ui.add_space(4.0);
                                                            if ui
                                                                .small_button("Reset 0 dB")
                                                                .clicked()
                                                            {
                                                                self.config.dsp.bass_db = 0.0;
                                                                self.config.dsp.vocal_db = 0.0;
                                                                self.config.dsp.treble_db = 0.0;
                                                                changed = true;
                                                            }
                                                        },
                                                    );
                                                });

                                                ui.add_space(2.0);
                                                if Self::draw_tone_slider(
                                                    ui,
                                                    "BASS (85 Hz · Lực & Sâu)",
                                                    &mut self.config.dsp.bass_db,
                                                    AMBER,
                                                ) {
                                                    changed = true;
                                                }
                                                ui.add_space(3.0);
                                                if Self::draw_tone_slider(
                                                    ui,
                                                    "VOCAL (2.2 kHz · Rõ giọng)",
                                                    &mut self.config.dsp.vocal_db,
                                                    EMERALD_BRIGHT,
                                                ) {
                                                    changed = true;
                                                }
                                                ui.add_space(3.0);
                                                if Self::draw_tone_slider(
                                                    ui,
                                                    "TREBLE (9.5 kHz · Thoáng & Sáng)",
                                                    &mut self.config.dsp.treble_db,
                                                    CYAN,
                                                ) {
                                                    changed = true;
                                                }

                                                if !self.config.dsp.custom_bands.is_empty() {
                                                    ui.add_space(5.0);
                                                    let enabled = self.config.dsp.use_autoeq;
                                                    let name = self
                                                        .config
                                                        .dsp
                                                        .custom_profile_name
                                                        .as_deref()
                                                        .unwrap_or("AutoEq");
                                                    let count = self.config.dsp.custom_bands.len();
                                                    let label = if enabled {
                                                        format!(
                                                            "AutoEq: {name} ({count} dải) · BẬT"
                                                        )
                                                    } else {
                                                        format!(
                                                            "AutoEq: {name} ({count} dải) · TẮT"
                                                        )
                                                    };
                                                    let btn = egui::Button::new(
                                                        egui::RichText::new(label)
                                                            .size(11.5)
                                                            .strong()
                                                            .color(if enabled {
                                                                egui::Color32::WHITE
                                                            } else {
                                                                TEXT_MUTED
                                                            }),
                                                    )
                                                    .fill(if enabled {
                                                        CYAN.gamma_multiply(0.28)
                                                    } else {
                                                        CARD_INNER_BG
                                                    })
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        if enabled { CYAN } else { CARD_BORDER },
                                                    ))
                                                    .rounding(16.0);

                                                    if ui
                                                        .add(btn)
                                                        .on_hover_text(
                                                            "Bấm để bật/tắt profile AutoEq đã nạp (kết hợp với 3-Band Mastering)",
                                                        )
                                                        .clicked()
                                                    {
                                                        self.config.dsp.use_autoeq =
                                                            !self.config.dsp.use_autoeq;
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

                                            // Card 3: 2x2 DSP Module Switches
                                            Self::studio_card().show(ui, |ui| {
                                                ui.label(
                                                    egui::RichText::new("BỘ XỬ LÝ DSP 64-BIT")
                                                        .size(11.0)
                                                        .strong()
                                                        .color(TEXT_MUTED),
                                                );
                                                ui.add_space(2.0);
                                                let mut changed = false;
                                                if Self::draw_dsp_toggle_card(
                                                    ui,
                                                    "Loudness thông minh (ISO 226)",
                                                    "Tự bù Bass/Treble khi nghe âm lượng nhỏ",
                                                    &mut self.config.dsp.loudness_enabled,
                                                ) {
                                                    changed = true;
                                                }
                                                ui.add_space(6.0);
                                                ui.columns(2, |cols| {
                                                    if Self::draw_dsp_toggle_card(
                                                        &mut cols[0],
                                                        "Linear-Phase FIR EQ",
                                                        "4096 taps · Không lệch pha",
                                                        &mut self.config.dsp.fir_eq_enabled,
                                                    ) {
                                                        changed = true;
                                                    }
                                                    cols[0].add_space(6.0);
                                                    if Self::draw_dsp_toggle_card(
                                                        &mut cols[0],
                                                        "BS2B Crossfeed",
                                                        "700 Hz · Âm trường tự nhiên",
                                                        &mut self.config.dsp.crossfeed_enabled,
                                                    ) {
                                                        changed = true;
                                                    }
                                                    if Self::draw_dsp_toggle_card(
                                                        &mut cols[1],
                                                        "True-Peak Limiter",
                                                        "8x OS · Trần -0.3 dBTP",
                                                        &mut self.config.dsp.limiter_enabled,
                                                    ) {
                                                        changed = true;
                                                    }
                                                    cols[1].add_space(6.0);
                                                    if Self::draw_dsp_toggle_card(
                                                        &mut cols[1],
                                                        "TPDF 24-bit Dither",
                                                        "Khử nhiễu lượng tử hóa",
                                                        &mut self.config.dsp.dither_enabled,
                                                    ) {
                                                        changed = true;
                                                    }
                                                });
                                                if changed {
                                                    self.sync_dsp_live();
                                                }
                                            });

                                            // Card 4: Output Device Bar
                                            Self::studio_card().show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new("THIẾT BỊ XUẤT EXCLUSIVE:")
                                                            .size(11.0)
                                                            .strong()
                                                            .color(TEXT_MUTED),
                                                    );
                                                    let selected_name = hp_info
                                                        .as_ref()
                                                        .map(|d| d.name.as_str())
                                                        .unwrap_or("Chưa chọn thiết bị");

                                                    let combo_w = (ui.available_width() - 84.0).max(120.0);
                                                    ui.add_enabled_ui(!is_active, |ui| {
                                                        egui::ComboBox::from_id_salt("output_device_combo")
                                                            .width(combo_w)
                                                            .selected_text(selected_name)
                                                            .show_ui(ui, |ui| {
                                                                if let Some(ref topo) = self.topology {
                                                                    for dev in topo
                                                                        .render_devices
                                                                        .iter()
                                                                        .filter(|d| !d.is_virtual_cable)
                                                                    {
                                                                        let sel = Some(dev.id.clone());
                                                                        if ui
                                                                            .selectable_value(
                                                                                &mut self.config.selected_headphone_id,
                                                                                sel,
                                                                                &dev.name,
                                                                            )
                                                                            .changed()
                                                                        {
                                                                            save_config(&self.config);
                                                                        }
                                                                    }
                                                                }
                                                            });
                                                    });

                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            if ui.small_button("Quét lại").clicked() {
                                                                self.refresh_topology();
                                                            }
                                                        },
                                                    );
                                                });
                                            });
                                        },
                                    );
                                });
                            },
                        );
                    });
                });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(mut eng) = self.engine.take() {
            eng.stop();
        }
        save_config(&self.config);
    }
}
