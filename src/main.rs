#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod dsp;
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

/// Builds a crisp 64x64 RGBA window/taskbar icon matching `assets/PureAudio.ico`.
fn build_app_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);

    let emerald = [16.0_f32, 185.0, 129.0];
    let emerald_bright = [52.0_f32, 211.0, 153.0];
    let cyan = [34.0_f32, 211.0, 238.0];
    let bg_top = [10.0_f32, 15.0, 28.0];
    let bg_bottom = [13.0_f32, 25.0, 36.0];

    let bars: [(f32, f32, [f32; 3]); 5] = [
        (16.0, 7.0, cyan),
        (24.0, 13.0, emerald),
        (32.0, 19.0, emerald_bright),
        (40.0, 12.0, emerald),
        (48.0, 8.0, cyan),
    ];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let cx = fx - 32.0;
            let cy = fy - 32.0;

            let box_dist = sd_rounded_box(cx, cy, 30.0, 30.0, 14.0);
            let outer_alpha = (0.5 - box_dist).clamp(0.0, 1.0);

            if outer_alpha <= 0.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            let grad_t = ((fy - 2.0) / 60.0).clamp(0.0, 1.0);
            let mut rgb = lerp_rgb(bg_top, bg_bottom, grad_t);
            let radial = (1.0 - ((cx * cx + cy * cy).sqrt() / 34.0)).clamp(0.0, 1.0);
            rgb = lerp_rgb(rgb, [14.0, 44.0, 46.0], radial * radial * 0.55);

            let border_dist = (box_dist + 0.85).abs();
            let border_cov = (1.15 - border_dist).clamp(0.0, 1.0);
            if border_cov > 0.0 {
                let border_t = ((fx + fy) / 128.0).clamp(0.0, 1.0);
                let border_col = lerp_rgb(emerald_bright, cyan, border_t);
                rgb = lerp_rgb(rgb, border_col, border_cov * 0.88);
            }

            for &(bx, half_h, bar_col) in &bars {
                let d_bar = sd_rounded_box(fx - bx, cy, 2.2, half_h, 2.2);
                if d_bar > 0.0 {
                    let glow = (-d_bar * 0.45).exp() * 0.28;
                    rgb = lerp_rgb(rgb, bar_col, glow);
                }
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
        Box::new(|cc| Ok(Box::new(PureAudioApp::new(cc)))),
    )
}
