use crate::audio::devices::{
    create_device_enumerator, get_endpoint_volume, set_default_playback_device,
    set_endpoint_volume, ComScope,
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
    if rate % 1000 == 0 {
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
    previous_default_id: Option<String>,
    saved_volumes: Vec<(String, f32, bool)>,
    capture_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
    pub negotiated_format: NegotiatedFormat,
    pub capture_rate: u32,
}

fn restore_saved_volumes(saved: &[(String, f32, bool)]) {
    for (id, vol, mute) in saved {
        let _ = set_endpoint_volume(id, *vol, *mute);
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
        previous_default_id: Option<String>,
        dsp_control: Arc<SharedDspControl>,
    ) -> Result<Self, String> {
        let _com = ComScope::new()?;
        dsp_control.telemetry.reset();

        // 1. Inspect capture format from VB-Cable (prefer CABLE Output capture; fallback loopback on CABLE Input)
        let (capture_dev_id, use_loopback) = if let Some(out_id) = cable_output_id {
            (out_id.to_string(), false)
        } else {
            (cable_input_id.to_string(), true)
        };

        let capture_rate = probe_shared_mix_rate(&capture_dev_id)?;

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

        // 3. Maximize hardware & VB-Cable endpoint volumes to 100% before starting Exclusive render
        // (saving previous levels for restore on error or stop)
        let mut saved_volumes = Vec::new();
        let mut vol_targets = vec![target_headphone_id, cable_input_id];
        if let Some(out_id) = cable_output_id {
            vol_targets.push(out_id);
        }
        for ep_id in vol_targets {
            if let Ok((prev_vol, prev_mute)) = get_endpoint_volume(ep_id) {
                saved_volumes.push((ep_id.to_string(), prev_vol, prev_mute));
                let _ = set_endpoint_volume(ep_id, 1.0, false);
            }
        }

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

                let initial_settings = dsp_ren.settings.lock().clone();
                dsp_ren.dirty.store(false, Ordering::Release);
                let mut dsp = DspPipeline::new(capture_rate, fmt.sample_rate, &initial_settings);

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

                    if dsp_ren.dirty.swap(false, Ordering::AcqRel) {
                        let cfg = dsp_ren.settings.lock().clone();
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
                                let _ = cons.skip(discard);
                            }
                        }

                        let mut guard_iters = 0;
                        while out_q_l.len() < block_frames && guard_iters < 6 {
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
                            if primed && !out_q_l.is_empty() {
                                dsp_ren.telemetry.inc_xrun();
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
                restore_saved_volumes(&saved_volumes);
                return Err(format!("Failed to spawn render thread: {e}"));
            }
        };

        let negotiated_format = match ren_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(fmt)) => fmt,
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = render_thread.join();
                restore_saved_volumes(&saved_volumes);
                return Err(e);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = render_thread.join();
                restore_saved_volumes(&saved_volumes);
                return Err("Timeout starting WASAPI Exclusive render thread".into());
            }
        };

        // 5. Spawn Capture Thread (VB-Cable Shared Capture)
        let stop_cap = Arc::clone(&stop_flag);
        let cap_id = capture_dev_id;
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
                if let Err(e) =
                    run_capture_loop(&cap_id, use_loopback, &stop_cap, &mut prod, &cap_ready_tx)
                {
                    let _ = cap_ready_tx.send(Err(e));
                }
            });

        let capture_thread = match capture_spawn {
            Ok(h) => h,
            Err(e) => {
                stop_flag.store(true, Ordering::Release);
                let _ = render_thread.join();
                restore_saved_volumes(&saved_volumes);
                return Err(format!("Failed to spawn capture thread: {e}"));
            }
        };

        match cap_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = capture_thread.join();
                let _ = render_thread.join();
                restore_saved_volumes(&saved_volumes);
                return Err(e);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = capture_thread.join();
                let _ = render_thread.join();
                restore_saved_volumes(&saved_volumes);
                return Err("Timeout starting VB-Cable capture thread".into());
            }
        }

        // 6. Switch Windows Default Playback Device to VB-Cable Input
        if let Err(e) = set_default_playback_device(cable_input_id) {
            stop_flag.store(true, Ordering::Release);
            let _ = capture_thread.join();
            let _ = render_thread.join();
            restore_saved_volumes(&saved_volumes);
            if let Some(ref prev) = previous_default_id {
                let _ = set_default_playback_device(prev);
            }
            return Err(format!("Không thể chuyển loa mặc định sang VB-Cable: {e}"));
        }

        Ok(Self {
            stop_flag,
            previous_default_id,
            saved_volumes,
            capture_thread: Some(capture_thread),
            render_thread: Some(render_thread),
            negotiated_format,
            capture_rate,
        })
    }

    pub fn is_resampling(&self) -> bool {
        self.capture_rate != self.negotiated_format.sample_rate
    }

    pub fn signal_chain_summary(&self) -> String {
        let in_khz = format_rate_khz(self.capture_rate);
        let out_khz = format_rate_khz(self.negotiated_format.sample_rate);
        format!(
            "In {in_khz} (f32) -> DSP {out_khz} (f64) -> Out {}-bit/{out_khz} Exclusive",
            self.negotiated_format.valid_bits
        )
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);

        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.render_thread.take() {
            let _ = h.join();
        }
        restore_saved_volumes(&self.saved_volumes);
        self.saved_volumes.clear();
        if let Some(ref prev_id) = self.previous_default_id {
            let _ = set_default_playback_device(prev_id);
        }
    }
}

impl Drop for PureAudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn probe_shared_mix_rate(device_id: &str) -> Result<u32, String> {
    unsafe {
        let dev = open_device_by_id(device_id)?;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate capture probe failed: {e}"))?;
        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat failed: {e}"))?;
        let rate = (*mix_ptr).nSamplesPerSec;
        CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
        Ok(rate)
    }
}

fn run_capture_loop(
    device_id: &str,
    use_loopback: bool,
    stop_flag: &AtomicBool,
    prod: &mut ringbuf::HeapProd<f32>,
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
                if (pkt_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    temp_stereo.resize(nf * 2, 0.0);
                } else if bits == 32 && is_float {
                    let samples = std::slice::from_raw_parts(data_ptr as *const f32, nf * channels);
                    for f in 0..nf {
                        let l = samples[f * channels];
                        let r = if channels >= 2 { samples[f * channels + 1] } else { l };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
                    }
                } else if bits == 32 && is_pcm_int {
                    let samples = std::slice::from_raw_parts(data_ptr as *const i32, nf * channels);
                    for f in 0..nf {
                        let l = (samples[f * channels] as f32) / 2147483648.0;
                        let r = if channels >= 2 {
                            (samples[f * channels + 1] as f32) / 2147483648.0
                        } else {
                            l
                        };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
                    }
                } else if bits == 16 && is_pcm_int {
                    let samples = std::slice::from_raw_parts(data_ptr as *const i16, nf * channels);
                    for f in 0..nf {
                        let l = (samples[f * channels] as f32) / 32768.0;
                        let r = if channels >= 2 {
                            (samples[f * channels + 1] as f32) / 32768.0
                        } else {
                            l
                        };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
                    }
                } else {
                    temp_stereo.resize(nf * 2, 0.0);
                }

                let _ = prod.push_slice(&temp_stereo);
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
