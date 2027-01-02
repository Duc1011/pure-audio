#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod dsp;
mod player;
mod ui;

use audio::devices::scan_audio_topology;
use audio::wasapi_engine::probe_exclusive_capabilities;
use eframe::egui;
use ui::PureAudioApp;

fn run_probe() -> i32 {
    #[cfg(not(debug_assertions))]
    unsafe {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    println!("=== PureAudio Hardware Probe ===");
    match scan_audio_topology() {
        Ok(topo) => {
            println!("Render devices ({}):", topo.render_devices.len());
            for dev in &topo.render_devices {
                println!(
                    "  - [{}] {} | default={} | wired_hp={} | vb_cable={} | apo={:?}",
                    dev.id,
                    dev.name,
                    dev.is_default,
                    dev.is_wired_headphone,
                    dev.is_virtual_cable,
                    dev.detected_apo
                );
            }
            println!("Capture devices ({}):", topo.capture_devices.len());
            for dev in &topo.capture_devices {
                println!(
                    "  - [{}] {} | vb_cable={}",
                    dev.id, dev.name, dev.is_virtual_cable
                );
            }
            println!("VB-Cable detected: {}", topo.has_vb_cable());
            if let Some(ref hp_id) = topo.preferred_headphone_id {
                println!("Preferred wired headphone ID: {hp_id}");
                match probe_exclusive_capabilities(hp_id) {
                    Ok(fmt) => {
                        println!("WASAPI Exclusive OK: {}", fmt.description());
                        0
                    }
                    Err(e) => {
                        eprintln!("WASAPI Exclusive probe failed: {e}");
                        2
                    }
                }
            } else {
                println!("No wired headphone device detected right now (maybe unplugged).");
                0
            }
        }
        Err(e) => {
            eprintln!("Audio topology scan failed: {e}");
            1
        }
    }
}

fn sd_rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let dx = px.abs() - half_w + radius;
    let dy = py.abs() - half_h + radius;
    let out_x = dx.max(0.0);
    let out_y = dy.max(0.0);
    (out_x * out_x + out_y * out_y).sqrt() + dx.max(dy).min(0.0) - radius
}

fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Builds a crisp 64x64 RGBA window/taskbar icon matching `assets/PureAudio.ico`
/// (WinUI 5-Bar Wave: matte #262626 tile, #3E3E3E rim, #60CDFF & #F3F3F3 bars).
fn build_app_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);

    let tile_bg = [38.0_f32, 38.0, 38.0]; // #262626
    let border_col = [62.0_f32, 62.0, 62.0]; // #3E3E3E
    let accent = [96.0_f32, 205.0, 255.0]; // #60CDFF
    let white = [243.0_f32, 243.0, 243.0]; // #F3F3F3

    let bars: [(f32, f32, [f32; 3]); 5] = [
        (13.0, 6.0, accent),
        (22.5, 12.3, accent),
        (32.0, 18.6, white),
        (41.5, 12.3, accent),
        (51.0, 6.0, accent),
    ];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let cx = fx - 32.0;
            let cy = fy - 32.0;

            let box_dist = sd_rounded_box(cx, cy, 30.0, 30.0, 12.6);
            let outer_alpha = (0.5 - box_dist).clamp(0.0, 1.0);

            if outer_alpha <= 0.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            let mut rgb = tile_bg;

            let border_dist = (box_dist + 0.8).abs();
            let border_cov = (0.95 - border_dist).clamp(0.0, 1.0);
            if border_cov > 0.0 {
                rgb = lerp_rgb(rgb, border_col, border_cov);
            }

            for &(bx, half_h, bar_col) in &bars {
                let d_bar = sd_rounded_box(fx - bx, cy, 2.65, half_h, 2.65);
                let bar_cov = (0.5 - d_bar).clamp(0.0, 1.0);
                if bar_cov > 0.0 {
                    rgb = lerp_rgb(rgb, bar_col, bar_cov);
                }
            }

            rgba.push(rgb[0].round().clamp(0.0, 255.0) as u8);
            rgba.push(rgb[1].round().clamp(0.0, 255.0) as u8);
            rgba.push(rgb[2].round().clamp(0.0, 255.0) as u8);
            rgba.push((outer_alpha * 255.0).round().clamp(0.0, 255.0) as u8);
        }
    }

    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}

/// When Windows shuts down or the user signs out, it ends the app without closing its window. With
/// Tab 1 on, the PC would then start without sound the next time: everything would still be played
/// into VB-Cable.
fn restore_devices_when_windows_ends(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::WM_ENDSESSION;

    unsafe extern "system" fn on_message(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        // Zero means that another program has stopped the shutdown.
        if message == WM_ENDSESSION && wparam.0 != 0 {
            if let Some(result) = audio::devices::recover_from_previous_crash() {
                eprintln!("PureAudio at the end of the Windows session: {result}");
            }
        }
        DefSubclassProc(window, message, wparam, lparam)
    }

    if let Ok(RawWindowHandle::Win32(window)) = cc.window_handle().map(|w| w.as_raw()) {
        let window = HWND(window.hwnd.get() as *mut std::ffi::c_void);
        if !unsafe { SetWindowSubclass(window, Some(on_message), 1, 0) }.as_bool() {
            eprintln!("PureAudio cannot notice the end of the Windows session");
        }
    }
}

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--probe") {
        let code = run_probe();
        std::process::exit(code);
    }

    let _instance_guard = match audio::devices::acquire_instance_lock() {
        Ok(guard) => guard,
        Err(audio::devices::InstanceLockError::AlreadyRunning) => return Ok(()),
        Err(audio::devices::InstanceLockError::Io(msg)) => {
            eprintln!("PureAudio instance lock error: {msg}");
            std::process::exit(3);
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([860.0, 620.0])
            .with_min_inner_size([740.0, 560.0])
            .with_title("PureAudio — 1-Click 64-bit Exclusive Optimizer")
            .with_icon(build_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "PureAudio",
        options,
        Box::new(|cc| {
            restore_devices_when_windows_ends(cc);
            Ok(Box::new(PureAudioApp::new(cc)))
        }),
    )
}
