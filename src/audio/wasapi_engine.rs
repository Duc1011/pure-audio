use crate::audio::devices::{
    clear_recovery_state, create_device_enumerator, get_default_render_roles, get_endpoint_volume,
    has_pending_recovery_state, recover_from_previous_crash, recover_state_with,
    restore_volume_entry_with, save_recovery_state, set_default_playback_device,
    set_default_playback_device_for_role, set_endpoint_mute, set_endpoint_volume_scalar, ComScope,
    RecoveryState, SavedVolumeEntry, RECOVERY_SCHEMA_VERSION,
};
use crate::dsp::{DspPipeline, DspSettings, SampleQuantization, SharedDspControl};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForSingleObject,
};

const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const SPEAKER_FRONT_LEFT_RIGHT: u32 = 0x3;

#[derive(Debug, Clone)]
pub struct NegotiatedFormat {
    pub sample_rate: u32,
    pub bits_per_container: u16,
    pub valid_bits: u16,
    pub quant: SampleQuantization,
    pub buffer_frames: u32,
}

impl NegotiatedFormat {
    pub fn description(&self) -> String {
        format!(
            "{}-bit / {} Hz Exclusive ({} frames)",
            self.valid_bits, self.sample_rate, self.buffer_frames
        )
    }
}

fn build_pcm_extensible(
    sample_rate: u32,
    bits_per_container: u16,
    valid_bits: u16,
) -> WAVEFORMATEXTENSIBLE {
    let channels = 2u16;
    let block_align = channels * (bits_per_container / 8);
    let avg_bytes_per_sec = sample_rate * (block_align as u32);
    let subformat: GUID = KSDATAFORMAT_SUBTYPE_PCM;

    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: bits_per_container,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: SPEAKER_FRONT_LEFT_RIGHT,
        SubFormat: subformat,
    }
}

fn build_pcm_legacy16(sample_rate: u32) -> WAVEFORMATEXTENSIBLE {
    let channels = 2u16;
    let block_align = channels * 2;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * (block_align as u32),
            nBlockAlign: block_align,
            wBitsPerSample: 16,
            cbSize: 0,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 16,
        },
        dwChannelMask: 0,
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    }
}

struct ProAudioGuard(HANDLE);
impl Drop for ProAudioGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.0);
            }
        }
    }
}

fn elevate_pro_audio() -> Option<ProAudioGuard> {
    unsafe {
        let mut task_idx = 0u32;
        let name = HSTRING::from("Pro Audio");
        AvSetMmThreadCharacteristicsW(PCWSTR(name.as_ptr()), &mut task_idx)
            .ok()
            .map(ProAudioGuard)
    }
}

fn open_device_by_id(device_id: &str) -> Result<IMMDevice, String> {
    let enumerator = create_device_enumerator()?;
    let id_h = HSTRING::from(device_id);
    unsafe {
        enumerator
            .GetDevice(PCWSTR(id_h.as_ptr()))
            .map_err(|e| format!("GetDevice failed: {e}"))
    }
}

fn format_rate_khz(rate: u32) -> String {
    if rate.is_multiple_of(1000) {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f32 / 1000.0)
    }
}

/// Probes and initializes WASAPI Exclusive Mode on `device`, prioritizing 24-bit integer PCM
/// and matching `preferred_rate` first, while properly handling `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`.
pub fn init_exclusive_render(
    device: &IMMDevice,
    preferred_rate: u32,
    use_event_callback: bool,
) -> Result<(IAudioClient, NegotiatedFormat, Option<HANDLE>), String> {
    let mut candidate_rates = vec![preferred_rate];
    for &r in &[192000u32, 176400, 96000, 88200, 48000, 44100] {
        if !candidate_rates.contains(&r) {
            candidate_rates.push(r);
        }
    }

    let bit_candidates = [
        (32u16, 24u16, SampleQuantization::Pcm24In32, false),
        (24u16, 24u16, SampleQuantization::Pcm24Packed, false),
        (32u16, 32u16, SampleQuantization::Pcm32, false),
        (16u16, 16u16, SampleQuantization::Pcm16, false),
        (16u16, 16u16, SampleQuantization::Pcm16, true),
    ];

    unsafe {
        let probe_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient failed: {e}"))?;

        let mut selected: Option<(WAVEFORMATEXTENSIBLE, NegotiatedFormat)> = None;
        'outer: for &rate in &candidate_rates {
            for &(container, valid, quant, legacy16) in &bit_candidates {
                let wf = if legacy16 {
                    build_pcm_legacy16(rate)
                } else {
                    build_pcm_extensible(rate, container, valid)
                };
                let hr = probe_client.IsFormatSupported(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    &wf.Format,
                    None,
                );
                if hr.is_ok() {
                    selected = Some((
                        wf,
                        NegotiatedFormat {
                            sample_rate: rate,
                            bits_per_container: container,
                            valid_bits: valid,
                            quant,
                            buffer_frames: 0,
                        },
                    ));
                    break 'outer;
                }
            }
        }

        let (wf, mut fmt) = selected.ok_or_else(|| {
            "Thiết bị không hỗ trợ WASAPI Exclusive Mode (kiểm tra mục 'Allow applications to take exclusive control' trong Sound Settings).".to_string()
        })?;

        let mut default_period = 0i64;
        let mut min_period = 0i64;
        let _ = probe_client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period));
        // Target ~20ms buffer (200_000 * 100ns), or at least device default period, for glitch-free DSP
        let mut hns_duration = default_period.max(200_000);

        let stream_flags = if use_event_callback {
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        } else {
            0
        };

        let mut client = probe_client;
        let mut hr = client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            stream_flags,
            hns_duration,
            hns_duration,
            &wf.Format,
            None,
        );

        if let Err(ref e) = hr {
            if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                let aligned_frames = client
                    .GetBufferSize()
                    .map_err(|e| format!("GetBufferSize after unaligned error failed: {e}"))?;
                hns_duration = ((10_000_000.0 * (aligned_frames as f64)
                    / (fmt.sample_rate as f64))
                    + 0.5) as i64;
                client = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("Re-activate IAudioClient failed: {e}"))?;
                hr = client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    stream_flags,
                    hns_duration,
                    hns_duration,
                    &wf.Format,
                    None,
                );
            }
        }

        hr.map_err(|e| format!("IAudioClient::Initialize Exclusive failed: {e}"))?;

        fmt.buffer_frames = client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize failed: {e}"))?;

        let event_handle = if use_event_callback {
            let ev = CreateEventW(None, false, false, None)
                .map_err(|e| format!("CreateEventW failed: {e}"))?;
            client
                .SetEventHandle(ev)
                .map_err(|e| format!("SetEventHandle failed: {e}"))?;
            Some(ev)
        } else {
            None
        };

        Ok((client, fmt, event_handle))
    }
}

/// Probes WASAPI Exclusive capabilities on `device_id` without playing audio (used by `--probe` & UI status).
pub fn probe_exclusive_capabilities(device_id: &str) -> Result<NegotiatedFormat, String> {
    let _com = ComScope::new()?;
    let device = open_device_by_id(device_id)?;
    let (client, fmt, ev) = init_exclusive_render(&device, 48000, false)?;
    drop(client);
    if let Some(h) = ev {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
    Ok(fmt)
}

/// Plays a clean ~1.2s stereo audiophile chime directly through WASAPI Exclusive Mode
/// on the target wired headphone so the user can verify bit-clean Exclusive output immediately.
pub fn play_exclusive_test_chime(device_id: &str) -> Result<NegotiatedFormat, String> {
    let _com = ComScope::new()?;
    let device = open_device_by_id(device_id)?;
    let (client, fmt, ev_opt) = init_exclusive_render(&device, 48000, true)?;
    let ev = ev_opt.ok_or_else(|| "Missing event handle".to_string())?;

    let result = unsafe {
        let render_client: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;

        let sr = fmt.sample_rate as f64;
        let total_frames = (sr * 1.25) as usize;
        let mut cursor = 0usize;

        // Pre-fill initial buffer with silence
        let data_ptr = render_client
            .GetBuffer(fmt.buffer_frames)
            .map_err(|e| format!("Initial GetBuffer failed: {e}"))?;
        let byte_len = (fmt.buffer_frames as usize) * 2 * ((fmt.bits_per_container / 8) as usize);
        std::ptr::write_bytes(data_ptr, 0, byte_len);
        render_client
            .ReleaseBuffer(fmt.buffer_frames, 0)
            .map_err(|e| format!("Initial ReleaseBuffer failed: {e}"))?;

        client
            .Start()
            .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;

        let mut dsp = DspPipeline::new(
            fmt.sample_rate,
            fmt.sample_rate,
            &DspSettings {
                fir_eq_enabled: false,
                crossfeed_enabled: false,
                limiter_enabled: true,
                dither_enabled: true,
                volume_percent: 70.0,
                ..Default::default()
            },
        );
        let mut l_buf = vec![0.0_f64; fmt.buffer_frames as usize];
        let mut r_buf = vec![0.0_f64; fmt.buffer_frames as usize];

        while cursor < total_frames {
            let wait = WaitForSingleObject(ev, 500);
            if wait != WAIT_OBJECT_0 {
                break;
            }
            let buf_ptr = match render_client.GetBuffer(fmt.buffer_frames) {
                Ok(p) => p,
                Err(_) => break,
            };

            let n = fmt.buffer_frames as usize;
            for i in 0..n {
                let idx = cursor + i;
                if idx >= total_frames {
                    l_buf[i] = 0.0;
                    r_buf[i] = 0.0;
                    continue;
                }
                let t = (idx as f64) / sr;
                // Gentle stereo harmonic triad: Left (0..0.4s), Right (0.35..0.75s), Both (0.7..1.25s)
                let env_l = if t < 0.45 {
                    let u = t / 0.45;
                    (PI * u).sin().powi(2) * 0.16
                } else if t >= 0.70 {
                    let u = ((t - 0.70) / 0.55).clamp(0.0, 1.0);
                    (PI * u).sin() * (1.0 - u * 0.35) * 0.14
                } else {
                    0.0
                };
                let env_r = if (0.35..0.80).contains(&t) {
                    let u = (t - 0.35) / 0.45;
                    (PI * u).sin().powi(2) * 0.16
                } else if t >= 0.70 {
                    let u = ((t - 0.70) / 0.55).clamp(0.0, 1.0);
                    (PI * u).sin() * (1.0 - u * 0.35) * 0.14
                } else {
                    0.0
                };
                let tone_l = (2.0 * PI * 523.25 * t).sin() + 0.35 * (2.0 * PI * 1046.5 * t).sin();
                let tone_r = (2.0 * PI * 659.25 * t).sin() + 0.35 * (2.0 * PI * 1318.5 * t).sin();
                l_buf[i] = tone_l * env_l;
                r_buf[i] = tone_r * env_r;
            }

            let out_bytes = std::slice::from_raw_parts_mut(
                buf_ptr,
                n * 2 * ((fmt.bits_per_container / 8) as usize),
            );
            dsp.write_pcm_bytes(&l_buf[..n], &r_buf[..n], fmt.quant, out_bytes);
            let _ = render_client.ReleaseBuffer(fmt.buffer_frames, 0);
            cursor += n;
        }

        let _ = client.Stop();
        Ok(fmt)
    };

    unsafe {
        let _ = CloseHandle(ev);
    }
    result
}

pub struct PureAudioEngine {
    stop_flag: Arc<AtomicBool>,
    cable_input_id: String,
    previous_console_id: Option<String>,
    previous_multimedia_id: Option<String>,
    saved_volumes: Vec<SavedVolumeEntry>,
    capture_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
    recovery_active: bool,
    pub negotiated_format: NegotiatedFormat,
    pub capture_rate: u32,
    pub capture_bits: u16,
    pub hw_vol_verified: bool,
    pub hw_vol_partial: bool,
}

fn restore_saved_volumes(saved: &[SavedVolumeEntry]) -> Vec<SavedVolumeEntry> {
    let mut failed = Vec::new();
    for entry in saved {
        let out = restore_volume_entry_with(
            entry,
            &get_endpoint_volume,
            &mut set_endpoint_volume_scalar,
            &mut set_endpoint_mute,
        );
        if let Some(rem) = out.remaining {
            failed.push(rem);
        }
    }
    failed
}

fn persist_or_clear_recovery(
    cable_input_id: &str,
    failed_console: Option<String>,
    failed_multimedia: Option<String>,
    failed_volumes: Vec<SavedVolumeEntry>,
) {
    if failed_console.is_some() || failed_multimedia.is_some() || !failed_volumes.is_empty() {
        if let Err(e) = save_recovery_state(&RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: failed_console,
            multimedia_id: failed_multimedia,
            saved_volumes: failed_volumes,
            cable_input_id: cable_input_id.to_string(),
        }) {
            eprintln!("PureAudio recovery save failed: {e}");
        }
    } else if let Err(e) = clear_recovery_state() {
        eprintln!("PureAudio recovery cleanup error: {e}");
    }
}

impl PureAudioEngine {
    /// Starts the full-system 64-bit DSP + WASAPI Exclusive pipeline:
    /// 1. Saves current Windows Default Playback Device.
    /// 2. Initializes WASAPI Exclusive on `target_headphone_id`.
    /// 3. Opens capture on `cable_output_id` (or loopback on `cable_input_id`).
    /// 4. Switches Windows Default Playback Device to `cable_input_id`.
    pub fn start(
        cable_input_id: &str,
        cable_output_id: Option<&str>,
        target_headphone_id: &str,
        _previous_default_id: Option<String>,
        dsp_control: Arc<SharedDspControl>,
    ) -> Result<Self, String> {
        let _com = ComScope::new()?;
        if has_pending_recovery_state() {
            let detail = recover_from_previous_crash();
            if has_pending_recovery_state() {
                return Err(match detail {
                    Some(msg) => format!("Không thể bắt đầu phiên mới: {msg}"),
                    None => "Còn trạng thái khôi phục từ phiên trước chưa hoàn tất; không thể bắt đầu phiên mới."
                        .to_string(),
                });
            }
        }
        dsp_control.telemetry.reset();

        // 1. Inspect capture format from VB-Cable (prefer CABLE Output capture; fallback loopback on CABLE Input)
        let (capture_dev_id, use_loopback) = if let Some(out_id) = cable_output_id {
            (out_id.to_string(), false)
        } else {
            (cable_input_id.to_string(), true)
        };

        let (capture_rate, capture_bits) = probe_shared_mix_format(&capture_dev_id)?;

        // 2. Verify/pre-probe Exclusive Mode on target wired headphone before switching Windows default device!
        let probed_fmt = {
            let dev = open_device_by_id(target_headphone_id)?;
            let (client, fmt, ev) = init_exclusive_render(&dev, capture_rate, false)?;
            drop(client);
            if let Some(h) = ev {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
            fmt
        };

        // Capture separate eConsole & eMultimedia default roles for faithful restoration.
        // Never silently ignore role query errors or substitute eConsole into eMultimedia.
        let (raw_console, raw_multi) = get_default_render_roles();
        let raw_console =
            raw_console.map_err(|e| format!("Không đọc được thiết bị mặc định Windows: {e}"))?;
        let raw_multi =
            raw_multi.map_err(|e| format!("Không đọc được thiết bị mặc định Windows: {e}"))?;
        let previous_console_id = raw_console.filter(|id| id != cable_input_id);
        let previous_multimedia_id = raw_multi.filter(|id| id != cable_input_id);

        // 3. Save endpoint volumes & persist recovery state BEFORE modifying any endpoint.
        // Never forcefully unmute an endpoint that the user had muted!
        let mut saved_volumes = Vec::new();
        let mut vol_targets = vec![target_headphone_id, cable_input_id];
        if let Some(out_id) = cable_output_id {
            vol_targets.push(out_id);
        }
        for ep_id in &vol_targets {
            if let Ok((prev_vol, prev_mute)) = get_endpoint_volume(ep_id) {
                let applied_vol = if prev_mute { None } else { Some(1.0) };
                saved_volumes.push(SavedVolumeEntry {
                    endpoint_id: (*ep_id).to_string(),
                    before_vol: prev_vol,
                    before_mute: prev_mute,
                    applied_vol,
                    applied_mute: None,
                });
            }
        }
        save_recovery_state(&RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: previous_console_id.clone(),
            multimedia_id: previous_multimedia_id.clone(),
            saved_volumes: saved_volumes.clone(),
            cable_input_id: cable_input_id.to_string(),
        })?;

        let mut target_hp_verified = false;
        let mut all_targets_verified = !vol_targets.is_empty();
        let mut any_endpoint_changed = false;
        let mut state_dirty = false;

        for ep_id in &vol_targets {
            let Some(entry) = saved_volumes.iter_mut().find(|e| e.endpoint_id == *ep_id) else {
                all_targets_verified = false;
                continue;
            };
            if entry.before_mute {
                // Respect user's muted state; do not blast audio unexpectedly
                all_targets_verified = false;
                continue;
            }
            if set_endpoint_volume_scalar(ep_id, 1.0).is_err() {
                all_targets_verified = false;
                match get_endpoint_volume(ep_id) {
                    Ok((cur_vol, _)) if (cur_vol - entry.before_vol).abs() <= 0.005 => {
                        entry.applied_vol = None;
                        state_dirty = true;
                    }
                    Ok((cur_vol, _)) => {
                        entry.applied_vol = Some(cur_vol);
                        state_dirty = true;
                    }
                    Err(_) => {
                        // Keep applied_vol = Some(1.0) so stop()/recovery still attempts restore.
                    }
                }
                continue;
            }
            match get_endpoint_volume(ep_id) {
                Ok((actual_vol, actual_mute)) => {
                    entry.applied_vol = Some(actual_vol);
                    state_dirty = true;
                    if actual_vol >= 0.99 && !actual_mute {
                        any_endpoint_changed = true;
                        if *ep_id == target_headphone_id {
                            target_hp_verified = true;
                        }
                    } else {
                        all_targets_verified = false;
                    }
                }
                Err(_) => {
                    all_targets_verified = false;
                }
            }
        }

        if state_dirty {
            if let Err(e) = save_recovery_state(&RecoveryState {
                schema_version: RECOVERY_SCHEMA_VERSION,
                console_id: previous_console_id.clone(),
                multimedia_id: previous_multimedia_id.clone(),
                saved_volumes: saved_volumes.clone(),
                cable_input_id: cable_input_id.to_string(),
            }) {
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err(format!("Không cập nhật được trạng thái khôi phục: {e}"));
            }
        }

        let hw_vol_verified = target_hp_verified && all_targets_verified;
        let hw_vol_partial = !hw_vol_verified && any_endpoint_changed;

        // Ring buffer holds ~400ms of interleaved f32 stereo samples
        let rb_capacity = ((capture_rate.max(probed_fmt.sample_rate) as usize) * 2) / 2;
        let rb = HeapRb::<f32>::new(rb_capacity.max(32768));
        let (mut prod, mut cons) = rb.split();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (cap_ready_tx, cap_ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let (ren_ready_tx, ren_ready_rx) = std::sync::mpsc::channel::<Result<NegotiatedFormat, String>>();

        // 4. Spawn Render Thread (WASAPI Exclusive + 64-bit DSP)
        let stop_ren = Arc::clone(&stop_flag);
        let hp_id = target_headphone_id.to_string();
        let dsp_ren = Arc::clone(&dsp_control);
        let render_spawn = thread::Builder::new()
            .name("pureaudio-render".into())
            .spawn(move || {
                let _com = match ComScope::new() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };
                let _mmcss = elevate_pro_audio();
                let dev = match open_device_by_id(&hp_id) {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };
                let (client, fmt, ev_opt) = match init_exclusive_render(&dev, capture_rate, true) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };
                let Some(ev) = ev_opt else {
                    let _ = ren_ready_tx.send(Err("Missing exclusive event handle".into()));
                    return;
                };

                let render_client: IAudioRenderClient = match unsafe { client.GetService() } {
                    Ok(rc) => rc,
                    Err(e) => {
                        unsafe {
                            let _ = CloseHandle(ev);
                        }
                        let _ = ren_ready_tx.send(Err(format!("GetService failed: {e}")));
                        return;
                    }
                };

                let (initial_settings, mut last_dsp_ver) = dsp_ren.snapshot_blocking();
                let mut dsp = DspPipeline::new_fixed_latency(
                    capture_rate,
                    fmt.sample_rate,
                    &initial_settings,
                );

                // Pre-fill silence & start Exclusive device
                unsafe {
                    if let Ok(ptr) = render_client.GetBuffer(fmt.buffer_frames) {
                        let bytes = (fmt.buffer_frames as usize)
                            * 2
                            * ((fmt.bits_per_container / 8) as usize);
                        std::ptr::write_bytes(ptr, 0, bytes);
                        let _ = render_client.ReleaseBuffer(fmt.buffer_frames, 0);
                    }
                    if let Err(e) = client.Start() {
                        let _ = CloseHandle(ev);
                        let _ = ren_ready_tx.send(Err(format!("Exclusive Start failed: {e}")));
                        return;
                    }
                }

                let _ = ren_ready_tx.send(Ok(fmt.clone()));

                let block_frames = fmt.buffer_frames as usize;
                let bytes_per_frame = 2 * ((fmt.bits_per_container / 8) as usize);
                // Estimate capture frames needed per output block
                let ratio = (capture_rate as f64) / (fmt.sample_rate as f64);
                let mut in_scratch = vec![0.0_f32; block_frames * 4];
                let mut out_q_l: Vec<f64> = Vec::with_capacity(block_frames * 4);
                let mut out_q_r: Vec<f64> = Vec::with_capacity(block_frames * 4);

                // Pre-buffer slightly (~25ms) before pulling audio to absorb jitter
                let prebuffer_samples = ((capture_rate as usize) * 2) / 40;
                // Clock-drift high-water mark (~120ms) and trim target (~30ms) in interleaved samples
                let high_water_samples = ((capture_rate as usize) * 2) * 12 / 100;
                let target_samples = ((capture_rate as usize) * 2) * 3 / 100;
                let mut primed = false;

                while !stop_ren.load(Ordering::Acquire) {
                    let wait = unsafe { WaitForSingleObject(ev, 200) };
                    if wait != WAIT_OBJECT_0 {
                        continue;
                    }
                    if stop_ren.load(Ordering::Acquire) {
                        break;
                    }

                    if let Some(cfg) = dsp_ren.snapshot_if_changed(&mut last_dsp_ver) {
                        dsp.apply_settings(&cfg, false);
                    }

                    if !primed && cons.occupied_len() >= prebuffer_samples {
                        primed = true;
                    }

                    // Pull from ringbuf until out_q has at least block_frames
                    if primed {
                        let occupied = cons.occupied_len();
                        if occupied > high_water_samples {
                            let discard = (occupied - target_samples) & !1;
                            if discard > 0 {
                                let skipped = cons.skip(discard);
                                dsp_ren
                                    .telemetry
                                    .add_drift_trim_frames((skipped / 2) as u32);
                            }
                        }

                        let mut guard_iters = 0;
                        while out_q_l.len() < block_frames && guard_iters < 16 {
                            guard_iters += 1;
                            let deficit_out = block_frames - out_q_l.len();
                            let need_in_frames =
                                (((deficit_out as f64) * ratio).ceil() as usize).max(16);
                            let want_samples = (need_in_frames * 2).min(in_scratch.len());
                            let avail = cons.occupied_len();
                            if avail < 2 {
                                break;
                            }
                            let take = avail.min(want_samples) & !1;
                            if take == 0 {
                                break;
                            }
                            let popped = cons.pop_slice(&mut in_scratch[..take]);
                            let (pl, pr) =
                                dsp.process_frames(&in_scratch[..popped], &dsp_ren.telemetry);
                            out_q_l.extend_from_slice(pl);
                            out_q_r.extend_from_slice(pr);
                        }
                    }

                    unsafe {
                        let Ok(ptr) = render_client.GetBuffer(fmt.buffer_frames) else {
                            continue;
                        };
                        let dst_bytes =
                            std::slice::from_raw_parts_mut(ptr, block_frames * bytes_per_frame);

                        if out_q_l.len() >= block_frames {
                            dsp.write_pcm_bytes(
                                &out_q_l[..block_frames],
                                &out_q_r[..block_frames],
                                fmt.quant,
                                dst_bytes,
                            );
                            out_q_l.drain(..block_frames);
                            out_q_r.drain(..block_frames);
                        } else {
                            if primed {
                                dsp_ren.telemetry.inc_xrun();
                                dsp_ren
                                    .telemetry
                                    .add_inserted_silence_frames(block_frames as u32);
                            }
                            // Write silence cleanly while waiting for ringbuf to refill
                            dst_bytes.fill(0);
                            dsp_ren.telemetry.update(0.0, 0.0, 0.0, 0.0);
                        }

                        let _ = render_client.ReleaseBuffer(fmt.buffer_frames, 0);
                    }
                }

                unsafe {
                    let _ = client.Stop();
                    let _ = CloseHandle(ev);
                }
            });

        let render_thread = match render_spawn {
            Ok(h) => h,
            Err(e) => {
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err(format!("Failed to spawn render thread: {e}"));
            }
        };

        let negotiated_format = match ren_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(fmt)) => fmt,
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = render_thread.join();
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err(e);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = render_thread.join();
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err("Timeout starting WASAPI Exclusive render thread".into());
            }
        };

        // 5. Spawn Capture Thread (VB-Cable Shared Capture)
        let stop_cap = Arc::clone(&stop_flag);
        let cap_id = capture_dev_id;
        let dsp_cap = Arc::clone(&dsp_control);
        let capture_spawn = thread::Builder::new()
            .name("pureaudio-capture".into())
            .spawn(move || {
                let _com = match ComScope::new() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = cap_ready_tx.send(Err(e));
                        return;
                    }
                };
                let _mmcss = elevate_pro_audio();
                if let Err(e) = run_capture_loop(
                    &cap_id,
                    use_loopback,
                    &stop_cap,
                    &mut prod,
                    &dsp_cap,
                    &cap_ready_tx,
                ) {
                    let _ = cap_ready_tx.send(Err(e));
                }
            });

        let capture_thread = match capture_spawn {
            Ok(h) => h,
            Err(e) => {
                stop_flag.store(true, Ordering::Release);
                let _ = render_thread.join();
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err(format!("Failed to spawn capture thread: {e}"));
            }
        };

        match cap_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = capture_thread.join();
                let _ = render_thread.join();
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err(e);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = capture_thread.join();
                let _ = render_thread.join();
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, failed_volumes);
                return Err("Timeout starting VB-Cable capture thread".into());
            }
        }

        // 6. Switch Windows Default Playback Device to VB-Cable Input
        if let Err(e) = set_default_playback_device(cable_input_id) {
            stop_flag.store(true, Ordering::Release);
            let _ = capture_thread.join();
            let _ = render_thread.join();
            let rollback_state = RecoveryState {
                schema_version: RECOVERY_SCHEMA_VERSION,
                console_id: previous_console_id,
                multimedia_id: previous_multimedia_id,
                saved_volumes,
                cable_input_id: cable_input_id.to_string(),
            };
            let outcome = recover_state_with(
                &rollback_state,
                get_default_render_roles,
                set_default_playback_device_for_role,
                get_endpoint_volume,
                set_endpoint_volume_scalar,
                set_endpoint_mute,
            );
            if let Some(rem) = outcome.remaining {
                if let Err(save_err) = save_recovery_state(&rem) {
                    eprintln!("PureAudio recovery save failed on rollback: {save_err}");
                }
            } else if let Err(clr_err) = clear_recovery_state() {
                eprintln!("PureAudio recovery cleanup error on rollback: {clr_err}");
            }
            return Err(format!("Không thể chuyển loa mặc định sang VB-Cable: {e}"));
        }

        Ok(Self {
            stop_flag,
            cable_input_id: cable_input_id.to_string(),
            previous_console_id,
            previous_multimedia_id,
            saved_volumes,
            capture_thread: Some(capture_thread),
            render_thread: Some(render_thread),
            recovery_active: true,
            negotiated_format,
            capture_rate,
            capture_bits,
            hw_vol_verified,
            hw_vol_partial,
        })
    }

    pub fn is_resampling(&self) -> bool {
        self.capture_rate != self.negotiated_format.sample_rate
    }

    pub fn signal_chain_summary(&self) -> String {
        let in_khz = format_rate_khz(self.capture_rate);
        let out_khz = format_rate_khz(self.negotiated_format.sample_rate);
        format!(
            "Capture {in_khz}/{}-bit -> DSP {out_khz} (f64) -> Out {}-bit/{out_khz} Exclusive",
            self.capture_bits, self.negotiated_format.valid_bits
        )
    }

    pub fn stop(&mut self) -> Option<String> {
        self.stop_flag.store(true, Ordering::Release);

        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.render_thread.take() {
            let _ = h.join();
        }

        let has_pending = self.recovery_active
            || !self.saved_volumes.is_empty()
            || self.previous_console_id.is_some()
            || self.previous_multimedia_id.is_some();
        if !has_pending {
            return None;
        }

        let state = RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: self.previous_console_id.take(),
            multimedia_id: self.previous_multimedia_id.take(),
            saved_volumes: std::mem::take(&mut self.saved_volumes),
            cable_input_id: self.cable_input_id.clone(),
        };
        let outcome = recover_state_with(
            &state,
            get_default_render_roles,
            set_default_playback_device_for_role,
            get_endpoint_volume,
            set_endpoint_volume_scalar,
            set_endpoint_mute,
        );
        self.recovery_active = false;

        if let Some(rem) = outcome.remaining {
            if let Err(e) = save_recovery_state(&rem) {
                eprintln!("PureAudio recovery save failed on stop: {e}");
                Some(format!(
                    "Đã dừng âm thanh, nhưng chưa khôi phục hết và không lưu được trạng thái khôi phục ({e})."
                ))
            } else {
                Some(
                    "Đã dừng âm thanh, nhưng chưa khôi phục hết thiết bị/âm lượng; sẽ thử lại ở lần mở sau."
                        .to_string(),
                )
            }
        } else if let Err(e) = clear_recovery_state() {
            eprintln!("PureAudio recovery cleanup error on stop: {e}");
            Some(format!(
                "Đã dừng âm thanh & khôi phục thiết bị, nhưng chưa xóa được tệp khôi phục ({e})."
            ))
        } else {
            None
        }
    }
}

impl Drop for PureAudioEngine {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn probe_shared_mix_format(device_id: &str) -> Result<(u32, u16), String> {
    unsafe {
        let dev = open_device_by_id(device_id)?;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate capture probe failed: {e}"))?;
        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat failed: {e}"))?;
        let rate = (*mix_ptr).nSamplesPerSec;
        let bits = (*mix_ptr).wBitsPerSample;
        CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
        Ok((rate, bits))
    }
}

fn run_capture_loop(
    device_id: &str,
    use_loopback: bool,
    stop_flag: &AtomicBool,
    prod: &mut ringbuf::HeapProd<f32>,
    dsp_ctrl: &SharedDspControl,
    ready_tx: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    unsafe {
        let dev = open_device_by_id(device_id)?;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Capture Activate failed: {e}"))?;
        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("Capture GetMixFormat failed: {e}"))?;

        let channels = (*mix_ptr).nChannels as usize;
        let bits = (*mix_ptr).wBitsPerSample;
        let format_tag = (*mix_ptr).wFormatTag;
        let (is_float, is_pcm_int) = if format_tag == 3 {
            (true, false)
        } else if format_tag == (WAVE_FORMAT_PCM as u16) {
            (false, true)
        } else if format_tag == WAVE_FORMAT_EXTENSIBLE_TAG && (*mix_ptr).cbSize >= 22 {
            let ext_ptr = mix_ptr as *const WAVEFORMATEXTENSIBLE;
            let subformat = std::ptr::addr_of!((*ext_ptr).SubFormat).read_unaligned();
            (
                subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                subformat == KSDATAFORMAT_SUBTYPE_PCM,
            )
        } else {
            (false, false)
        };

        let flags = if use_loopback {
            AUDCLNT_STREAMFLAGS_LOOPBACK
        } else {
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        };

        let init_hr = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            400_000, // 40ms shared buffer
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
        init_hr.map_err(|e| format!("Capture Initialize failed: {e}"))?;

        let ev_opt = if !use_loopback {
            let ev = CreateEventW(None, false, false, None)
                .map_err(|e| format!("Capture CreateEventW failed: {e}"))?;
            client
                .SetEventHandle(ev)
                .map_err(|e| format!("Capture SetEventHandle failed: {e}"))?;
            Some(ev)
        } else {
            None
        };

        let cap_client: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;

        client
            .Start()
            .map_err(|e| format!("Capture Start failed: {e}"))?;
        let _ = ready_tx.send(Ok(()));

        let mut temp_stereo: Vec<f32> = Vec::with_capacity(8192);

        while !stop_flag.load(Ordering::Acquire) {
            if let Some(ev) = ev_opt {
                let _ = WaitForSingleObject(ev, 50);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
            if stop_flag.load(Ordering::Acquire) {
                break;
            }

            loop {
                match cap_client.GetNextPacketSize() {
                    Ok(n) if n > 0 => {}
                    _ => break,
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut pkt_flags = 0u32;

                if cap_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut pkt_flags, None, None)
                    .is_err()
                {
                    break;
                }

                temp_stereo.clear();
                let nf = num_frames as usize;
                let downmix_scale = if channels > 2 {
                    1.0_f32 / ((channels as f32) * 0.5).sqrt()
                } else {
                    1.0_f32
                };
                if (pkt_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    temp_stereo.resize(nf * 2, 0.0);
                } else if bits == 32 && is_float {
                    let samples = std::slice::from_raw_parts(data_ptr as *const f32, nf * channels);
                    for f in 0..nf {
                        let base = f * channels;
                        let mut l = samples[base];
                        let mut r = if channels >= 2 { samples[base + 1] } else { l };
                        for ch in 2..channels {
                            let v = samples[base + ch];
                            if ch % 2 == 0 {
                                l += v;
                            } else {
                                r += v;
                            }
                        }
                        temp_stereo.push(l * downmix_scale);
                        temp_stereo.push(r * downmix_scale);
                    }
                } else if bits == 32 && is_pcm_int {
                    let samples = std::slice::from_raw_parts(data_ptr as *const i32, nf * channels);
                    for f in 0..nf {
                        let base = f * channels;
                        let mut l = (samples[base] as f32) / 2_147_483_648.0;
                        let mut r = if channels >= 2 {
                            (samples[base + 1] as f32) / 2_147_483_648.0
                        } else {
                            l
                        };
                        for ch in 2..channels {
                            let v = (samples[base + ch] as f32) / 2_147_483_648.0;
                            if ch % 2 == 0 {
                                l += v;
                            } else {
                                r += v;
                            }
                        }
                        temp_stereo.push(l * downmix_scale);
                        temp_stereo.push(r * downmix_scale);
                    }
                } else if bits == 24 && is_pcm_int {
                    let bytes = std::slice::from_raw_parts(data_ptr, nf * channels * 3);
                    let decode_24 = |idx: usize| -> f32 {
                        let b0 = bytes[idx] as u32;
                        let b1 = bytes[idx + 1] as u32;
                        let b2 = bytes[idx + 2] as u32;
                        let raw = ((b2 << 24) | (b1 << 16) | (b0 << 8)) as i32 >> 8;
                        (raw as f32) / 8_388_608.0
                    };
                    for f in 0..nf {
                        let base = f * channels * 3;
                        let mut l = decode_24(base);
                        let mut r = if channels >= 2 {
                            decode_24(base + 3)
                        } else {
                            l
                        };
                        for ch in 2..channels {
                            let v = decode_24(base + ch * 3);
                            if ch % 2 == 0 {
                                l += v;
                            } else {
                                r += v;
                            }
                        }
                        temp_stereo.push(l * downmix_scale);
                        temp_stereo.push(r * downmix_scale);
                    }
                } else if bits == 16 && is_pcm_int {
                    let samples = std::slice::from_raw_parts(data_ptr as *const i16, nf * channels);
                    for f in 0..nf {
                        let base = f * channels;
                        let mut l = (samples[base] as f32) / 32_768.0;
                        let mut r = if channels >= 2 {
                            (samples[base + 1] as f32) / 32_768.0
                        } else {
                            l
                        };
                        for ch in 2..channels {
                            let v = (samples[base + ch] as f32) / 32_768.0;
                            if ch % 2 == 0 {
                                l += v;
                            } else {
                                r += v;
                            }
                        }
                        temp_stereo.push(l * downmix_scale);
                        temp_stereo.push(r * downmix_scale);
                    }
                } else {
                    dsp_ctrl.telemetry.add_dropped_capture_frames(nf as u32);
                    temp_stereo.resize(nf * 2, 0.0);
                }

                let pushed = prod.push_slice(&temp_stereo);
                if pushed < temp_stereo.len() {
                    let dropped = (temp_stereo.len() - pushed) / 2;
                    dsp_ctrl.telemetry.add_dropped_capture_frames(dropped as u32);
                }
                let _ = cap_client.ReleaseBuffer(num_frames);
            }
        }

        let _ = client.Stop();
        if let Some(ev) = ev_opt {
            let _ = SetEvent(ev);
            let _ = CloseHandle(ev);
        }
        Ok(())
    }
}
