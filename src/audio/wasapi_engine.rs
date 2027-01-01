use crate::audio::devices::{
    clear_recovery_state, create_device_enumerator, get_default_render_roles, get_endpoint_volume,
    has_pending_recovery_state, recover_from_previous_crash, recover_state_with,
    restore_volume_entry_with, save_recovery_state, set_default_playback_device,
    set_default_playback_device_for_role, set_endpoint_mute, set_endpoint_volume_scalar, ComScope,
    RecoveryState, SavedVolumeEntry, RECOVERY_SCHEMA_VERSION,
};
use crate::dsp::{DspPipeline, DspSettings, SampleQuantization, SharedDspControl};
use parking_lot::Mutex;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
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

struct OwnedHandle(Option<HANDLE>);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(Some(handle))
    }

    fn raw(&self) -> HANDLE {
        self.0.unwrap_or_default()
    }

    fn disarm(&mut self) -> HANDLE {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            if !h.is_invalid() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

const TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS: u32 = 10;
const TAB1_MAX_CONSECUTIVE_OP_ERRORS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab1WaitOutcome {
    Ready,
    Continue,
    FatalTimeout,
    FatalWaitError,
}

fn handle_tab1_wait_result(
    wait_code: u32,
    consecutive_timeouts: &mut u32,
    max_timeouts: u32,
) -> Tab1WaitOutcome {
    if wait_code == WAIT_OBJECT_0.0 {
        *consecutive_timeouts = 0;
        Tab1WaitOutcome::Ready
    } else if wait_code == windows::Win32::Foundation::WAIT_TIMEOUT.0 {
        *consecutive_timeouts = consecutive_timeouts.saturating_add(1);
        if *consecutive_timeouts >= max_timeouts {
            Tab1WaitOutcome::FatalTimeout
        } else {
            Tab1WaitOutcome::Continue
        }
    } else {
        Tab1WaitOutcome::FatalWaitError
    }
}

#[derive(Debug, Default)]
struct WasapiOpErrors {
    next_packet: u32,
    get_buffer: u32,
    release_buffer: u32,
}

impl WasapiOpErrors {
    fn reset_next_packet(&mut self) {
        self.next_packet = 0;
    }
    fn reset_get_buffer(&mut self) {
        self.get_buffer = 0;
    }
    fn reset_release_buffer(&mut self) {
        self.release_buffer = 0;
    }
    fn fail_next_packet(&mut self) -> bool {
        self.next_packet = self.next_packet.saturating_add(1);
        self.next_packet >= TAB1_MAX_CONSECUTIVE_OP_ERRORS
    }
    fn fail_get_buffer(&mut self) -> bool {
        self.get_buffer = self.get_buffer.saturating_add(1);
        self.get_buffer >= TAB1_MAX_CONSECUTIVE_OP_ERRORS
    }
    fn fail_release_buffer(&mut self) -> bool {
        self.release_buffer = self.release_buffer.saturating_add(1);
        self.release_buffer >= TAB1_MAX_CONSECUTIVE_OP_ERRORS
    }
}

fn is_fatal_wasapi_error(err: &windows::core::Error) -> bool {
    let code = err.code();
    code == AUDCLNT_E_DEVICE_INVALIDATED
        || code == AUDCLNT_E_SERVICE_NOT_RUNNING
        || code == AUDCLNT_E_RESOURCES_INVALIDATED
}

fn format_wasapi_runtime_error(stage: &str, err: &windows::core::Error) -> String {
    let code = err.code();
    eprintln!("PureAudio WASAPI error [{stage}] (0x{:08X}): {err}", code.0 as u32);
    if code == AUDCLNT_E_DEVICE_INVALIDATED {
        "Thiết bị âm thanh đã bị ngắt kết nối hoặc thay đổi. Hãy kiểm tra lại tai nghe/DAC rồi bấm nút nguồn để bật lại."
            .to_string()
    } else if code == AUDCLNT_E_SERVICE_NOT_RUNNING {
        "Dịch vụ âm thanh Windows đang tạm dừng. Hãy bật lại Windows Audio hoặc tắt và mở lại ứng dụng."
            .to_string()
    } else if code == AUDCLNT_E_RESOURCES_INVALIDATED {
        "Phiên âm thanh Exclusive đã bị hệ thống hoặc ứng dụng khác tạm ngắt. Hãy bấm nút nguồn để bật lại."
            .to_string()
    } else {
        "Luồng âm thanh gặp gián đoạn ngoài ý muốn. Hãy bấm nút nguồn để bật lại hoặc tắt mở lại ứng dụng."
            .to_string()
    }
}

fn record_runtime_error(
    slot: &Arc<Mutex<Option<String>>>,
    stop_flag: &AtomicBool,
    msg: String,
) {
    {
        let mut guard = slot.lock();
        if guard.is_none() {
            *guard = Some(msg);
        }
    }
    stop_flag.store(true, Ordering::Release);
}

const SPEAKER_FRONT_LEFT: u32 = 0x1;
const SPEAKER_FRONT_RIGHT: u32 = 0x2;
const SPEAKER_FRONT_CENTER: u32 = 0x4;
const SPEAKER_LOW_FREQUENCY: u32 = 0x8;
const SPEAKER_BACK_LEFT: u32 = 0x10;
const SPEAKER_BACK_RIGHT: u32 = 0x20;
const SPEAKER_FRONT_LEFT_OF_CENTER: u32 = 0x40;
const SPEAKER_FRONT_RIGHT_OF_CENTER: u32 = 0x80;
const SPEAKER_BACK_CENTER: u32 = 0x100;
const SPEAKER_SIDE_LEFT: u32 = 0x200;
const SPEAKER_SIDE_RIGHT: u32 = 0x400;
const SPEAKER_TOP_CENTER: u32 = 0x800;
const SPEAKER_TOP_FRONT_LEFT: u32 = 0x1000;
const SPEAKER_TOP_FRONT_CENTER: u32 = 0x2000;
const SPEAKER_TOP_FRONT_RIGHT: u32 = 0x4000;
const SPEAKER_TOP_BACK_LEFT: u32 = 0x8000;
const SPEAKER_TOP_BACK_CENTER: u32 = 0x10000;
const SPEAKER_TOP_BACK_RIGHT: u32 = 0x20000;

fn speaker_bit_gains(bit: u32) -> (f64, f64) {
    const INV_SQRT2: f64 = std::f64::consts::FRAC_1_SQRT_2;
    match bit {
        SPEAKER_FRONT_LEFT => (1.0, 0.0),
        SPEAKER_FRONT_RIGHT => (0.0, 1.0),
        SPEAKER_FRONT_CENTER => (INV_SQRT2, INV_SQRT2),
        SPEAKER_LOW_FREQUENCY => (0.5, 0.5),
        SPEAKER_BACK_LEFT | SPEAKER_SIDE_LEFT | SPEAKER_TOP_FRONT_LEFT | SPEAKER_TOP_BACK_LEFT => {
            (INV_SQRT2, 0.0)
        }
        SPEAKER_BACK_RIGHT
        | SPEAKER_SIDE_RIGHT
        | SPEAKER_TOP_FRONT_RIGHT
        | SPEAKER_TOP_BACK_RIGHT => (0.0, INV_SQRT2),
        SPEAKER_FRONT_LEFT_OF_CENTER => (0.866, 0.5),
        SPEAKER_FRONT_RIGHT_OF_CENTER => (0.5, 0.866),
        SPEAKER_BACK_CENTER | SPEAKER_TOP_CENTER | SPEAKER_TOP_FRONT_CENTER
        | SPEAKER_TOP_BACK_CENTER => (INV_SQRT2, INV_SQRT2),
        _ => (0.5, 0.5),
    }
}

/// Downmixes a single interleaved multichannel frame to stereo `(left, right)` using
/// `WAVEFORMATEXTENSIBLE::dwChannelMask` (falling back to standard 5.1/7.1 order
/// `FL, FR, FC, LFE, BL, BR, SL, SR` when `channel_mask` is 0 or mismatches channel count).
pub fn downmix_multichannel_frame(samples: &[f64], channel_mask: u32) -> (f64, f64) {
    let ch = samples.len();
    if ch == 0 {
        return (0.0, 0.0);
    }
    if ch == 1 {
        return (samples[0], samples[0]);
    }
    if ch == 2 {
        return (samples[0], samples[1]);
    }

    const FALLBACK_ORDER: [u32; 8] = [
        SPEAKER_FRONT_LEFT,
        SPEAKER_FRONT_RIGHT,
        SPEAKER_FRONT_CENTER,
        SPEAKER_LOW_FREQUENCY,
        SPEAKER_BACK_LEFT,
        SPEAKER_BACK_RIGHT,
        SPEAKER_SIDE_LEFT,
        SPEAKER_SIDE_RIGHT,
    ];

    let use_mask = channel_mask != 0 && channel_mask.count_ones() as usize == ch;
    let mut l = 0.0_f64;
    let mut r = 0.0_f64;
    let mut sum_l = 0.0_f64;
    let mut sum_r = 0.0_f64;

    if use_mask {
        let mut rem = channel_mask;
        for &v in samples {
            let bit = rem.isolate_lowest_one();
            rem &= rem - 1;
            let (gl, gr) = speaker_bit_gains(bit);
            l += v * gl;
            r += v * gr;
            sum_l += gl;
            sum_r += gr;
        }
    } else {
        for (idx, &v) in samples.iter().enumerate() {
            let bit = FALLBACK_ORDER.get(idx).copied().unwrap_or(0);
            let (gl, gr) = speaker_bit_gains(bit);
            l += v * gl;
            r += v * gr;
            sum_l += gl;
            sum_r += gr;
        }
    }

    let max_sum = sum_l.max(sum_r);
    let norm = if max_sum > 1.0 { 1.0 / max_sum } else { 1.0 };
    (l * norm, r * norm)
}

pub struct ProAudioGuard(Option<HANDLE>);

impl ProAudioGuard {
    /// Elevates the current thread to the Windows MMCSS "Pro Audio" task profile.
    pub fn acquire() -> Self {
        unsafe {
            let mut task_idx = 0u32;
            let name = HSTRING::from("Pro Audio");
            let handle = AvSetMmThreadCharacteristicsW(PCWSTR(name.as_ptr()), &mut task_idx).ok();
            Self(handle)
        }
    }
}

impl Drop for ProAudioGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            if !h.is_invalid() {
                unsafe {
                    let _ = AvRevertMmThreadCharacteristics(h);
                }
            }
        }
    }
}

fn elevate_pro_audio() -> ProAudioGuard {
    ProAudioGuard::acquire()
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

pub fn open_device_by_id_pub(device_id: &str) -> Result<IMMDevice, String> {
    open_device_by_id(device_id)
}

fn format_rate_khz(rate: u32) -> String {
    if rate.is_multiple_of(1000) {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f32 / 1000.0)
    }
}

fn init_exclusive_render_inner(
    device: &IMMDevice,
    candidate_rates: &[u32],
    bit_candidates: &[(u16, u16, SampleQuantization, bool)],
    use_event_callback: bool,
    unsupported_err: String,
) -> Result<(IAudioClient, NegotiatedFormat, Option<HANDLE>), String> {
    unsafe {
        let probe_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient failed: {e}"))?;

        let mut selected: Option<(WAVEFORMATEXTENSIBLE, NegotiatedFormat)> = None;
        'outer: for &rate in candidate_rates {
            for &(container, valid, quant, legacy16) in bit_candidates {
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
                if hr == S_OK {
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

        let (wf, mut fmt) = selected.ok_or(unsupported_err)?;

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

        let mut event_owner;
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
            if e.code() != AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
                && hns_duration > default_period
                && default_period > 0
            {
                hns_duration = default_period;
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
            event_owner = OwnedHandle::new(
                CreateEventW(None, false, false, None)
                    .map_err(|e| format!("CreateEventW failed: {e}"))?,
            );
            client
                .SetEventHandle(event_owner.raw())
                .map_err(|e| format!("SetEventHandle failed: {e}"))?;
            Some(event_owner.disarm())
        } else {
            None
        };

        Ok((client, fmt, event_handle))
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

    init_exclusive_render_inner(
        device,
        &candidate_rates,
        &bit_candidates,
        use_event_callback,
        "Thiết bị không hỗ trợ WASAPI Exclusive Mode (kiểm tra mục 'Allow applications to take exclusive control' trong Sound Settings).".to_string(),
    )
}

/// Initializes WASAPI Exclusive Mode for the Direct Player (Mode D1 Bit-Perfect & Mode D2 Direct DSP).
/// When `allow_rate_fallback` is `false` (Mode D1), strictly locks to `target_rate` and never
/// truncates below `min_valid_bits`. When `true` (Mode D2), prefers `target_rate` and falls back
/// across standard audiophile sample rates while prioritizing 24/32-bit PCM.
pub fn init_exclusive_render_exact(
    device: &IMMDevice,
    target_rate: u32,
    min_valid_bits: u16,
    allow_rate_fallback: bool,
) -> Result<(IAudioClient, NegotiatedFormat, Option<HANDLE>), String> {
    if !allow_rate_fallback {
        let candidate_rates = [target_rate];
        let bit_candidates: &[(u16, u16, SampleQuantization, bool)] = if min_valid_bits <= 16 {
            &[
                (16, 16, SampleQuantization::Pcm16, false),
                (16, 16, SampleQuantization::Pcm16, true),
                (32, 24, SampleQuantization::Pcm24In32, false),
                (24, 24, SampleQuantization::Pcm24Packed, false),
                (32, 32, SampleQuantization::Pcm32, false),
            ]
        } else if min_valid_bits <= 24 {
            &[
                (32, 24, SampleQuantization::Pcm24In32, false),
                (24, 24, SampleQuantization::Pcm24Packed, false),
                (32, 32, SampleQuantization::Pcm32, false),
            ]
        } else {
            &[(32, 32, SampleQuantization::Pcm32, false)]
        };

        let err_msg = format!(
            "Thiết bị không hỗ trợ native {target_rate} Hz / {min_valid_bits}-bit ở chế độ Bit-Perfect (D1). Hãy chuyển sang chế độ D2 (Direct Hi-Res DSP)."
        );
        init_exclusive_render_inner(device, &candidate_rates, bit_candidates, true, err_msg)
    } else {
        let mut candidate_rates = vec![target_rate];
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
        init_exclusive_render_inner(
            device,
            &candidate_rates,
            &bit_candidates,
            true,
            "Thiết bị không hỗ trợ WASAPI Exclusive Mode (kiểm tra mục 'Allow applications to take exclusive control' trong Sound Settings).".to_string(),
        )
    }
}

/// Probes WASAPI Exclusive capabilities on `device_id` without playing audio (used by `--probe` & UI status).
pub fn probe_exclusive_capabilities(device_id: &str) -> Result<NegotiatedFormat, String> {
    ensure_workers_idle()?;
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

// Keep ownership of cancelled workers without blocking the UI on a stalled driver.
// A new session cannot start until the old workers have released their clients.
static RETIRING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

pub(crate) fn retire_worker(worker: JoinHandle<()>) {
    if worker.is_finished() {
        let _ = worker.join();
    } else {
        RETIRING.lock().push(worker);
    }
}

// Normal stop waits for the render event (200 ms) plus scheduling slack.
// On driver stalls, keep the session isolated just like a cancelled start.
pub(crate) fn finish_worker(worker: JoinHandle<()>) {
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while !worker.is_finished() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    retire_worker(worker);
}

pub(crate) fn ensure_workers_idle() -> Result<(), String> {
    let mut workers = RETIRING.lock();
    workers.retain(|h| !h.is_finished());
    if workers.is_empty() {
        Ok(())
    } else {
        Err("Driver âm thanh vẫn đang dừng phiên trước. Vui lòng thử lại sau.".into())
    }
}

// Declare the event owner before the client, then this guard after its service.
// Reverse local drop order guarantees Stop -> service -> client -> event, even on ?.
struct ActiveClient<'a>(Option<&'a IAudioClient>);

impl ActiveClient<'_> {
    fn stop(&mut self) -> Result<(), String> {
        if let Some(client) = self.0.take() {
            unsafe { client.Stop() }.map_err(|e| format!("IAudioClient::Stop failed: {e}"))?;
        }
        Ok(())
    }
}

impl Drop for ActiveClient<'_> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn prime_silence(render: &IAudioRenderClient, frames: u32) -> Result<(), String> {
    if frames == 0 {
        return Err("WASAPI buffer rỗng".into());
    }
    unsafe {
        render.GetBuffer(frames).map_err(|e| format!("Initial GetBuffer failed: {e}"))?;
        render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            .map_err(|e| format!("Initial ReleaseBuffer failed: {e}"))
    }
}

fn chime_wait(code: u32) -> Result<(), String> {
    if code == WAIT_OBJECT_0.0 {
        Ok(())
    } else if code == windows::Win32::Foundation::WAIT_TIMEOUT.0 {
        Err("Test Exclusive: timeout khi chờ buffer".into())
    } else {
        Err(format!("Test Exclusive: WaitForSingleObject failed ({code:#x})"))
    }
}

// Exclusive event mode alternates two buffers. Queue two silent blocks after
// the last audio block so the driver consumes it before Stop.
fn submit_chime(
    frames: usize, block: usize,
    mut submit: impl FnMut(usize) -> Result<(), String>,
) -> Result<(), String> {
    if block == 0 {
        return Err("WASAPI buffer rỗng".into());
    }
    for i in 0..frames.div_ceil(block) + 2 {
        submit(i * block)?;
    }
    Ok(())
}

/// Plays a clean ~1.2s stereo audiophile chime directly through WASAPI Exclusive Mode
/// on the target wired headphone so the user can verify bit-clean Exclusive output immediately.
pub fn play_exclusive_test_chime(device_id: &str) -> Result<NegotiatedFormat, String> {
    ensure_workers_idle()?;
    let _com = ComScope::new()?;
    let device = open_device_by_id(device_id)?;
    let event;
    let (client, fmt, ev_opt) = init_exclusive_render(&device, 48000, true)?;
    event = OwnedHandle::new(ev_opt.ok_or_else(|| "Missing event handle".to_string())?);

    unsafe {
        let render_client: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;

        let sr = fmt.sample_rate as f64;
        let total_frames = (sr * 1.25) as usize;
        prime_silence(&render_client, fmt.buffer_frames)?;
        client.Start().map_err(|e| format!("IAudioClient::Start failed: {e}"))?;
        let mut active = ActiveClient(Some(&client));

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

        submit_chime(total_frames, fmt.buffer_frames as usize, |cursor| {
            chime_wait(WaitForSingleObject(event.raw(), 500).0)?;
            if cursor >= total_frames {
                return prime_silence(&render_client, fmt.buffer_frames);
            }
            let buf_ptr = render_client.GetBuffer(fmt.buffer_frames)
                .map_err(|e| format!("Test GetBuffer failed: {e}"))?;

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
            render_client.ReleaseBuffer(fmt.buffer_frames, 0)
                .map_err(|e| format!("Test ReleaseBuffer failed: {e}"))
        })?;
        active.stop()?;
        Ok(fmt)
    }
}

pub struct PureAudioEngine {
    stop_flag: Arc<AtomicBool>,
    runtime_error: Arc<Mutex<Option<String>>>,
    cable_input_id: String,
    previous_console_id: Option<String>,
    previous_multimedia_id: Option<String>,
    previous_communications_id: Option<String>,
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
    failed_communications: Option<String>,
    failed_volumes: Vec<SavedVolumeEntry>,
) {
    if failed_console.is_some()
        || failed_multimedia.is_some()
        || failed_communications.is_some()
        || !failed_volumes.is_empty()
    {
        if let Err(e) = save_recovery_state(&RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: failed_console,
            multimedia_id: failed_multimedia,
            communications_id: failed_communications,
            saved_volumes: failed_volumes,
            cable_input_id: cable_input_id.to_string(),
        }) {
            eprintln!("PureAudio recovery save failed: {e}");
        }
    } else if let Err(e) = clear_recovery_state() {
        eprintln!("PureAudio recovery cleanup error: {e}");
    }
}

/// Determines which playback endpoint to restore when Tab 1 stops.
/// Preserves any real non-VB-Cable endpoint; if Windows was already stuck on
/// `cable_input_id` before starting, falls back to `target_headphone_id` so
/// stopping Tab 1 returns audio to a real physical output instead of leaving
/// Windows stranded on the virtual cable sink.
fn resolve_restore_role_target(
    current_role_id: Option<String>,
    cable_input_id: &str,
    target_headphone_id: &str,
) -> Option<String> {
    match current_role_id {
        None => Some(target_headphone_id.to_string()),
        Some(id) if id == cable_input_id => Some(target_headphone_id.to_string()),
        other => other,
    }
}

impl PureAudioEngine {
    /// Starts the full-system 64-bit DSP + WASAPI Exclusive pipeline:
    /// 1. Saves current Windows Default Playback Device.
    /// 2. Initializes WASAPI Exclusive on `target_headphone_id`.
    /// 3. Opens WASAPI Loopback capture on `cable_input_id`.
    /// 4. Switches Windows Default Playback Device to `cable_input_id`.
    pub fn start(
        cable_input_id: &str,
        _cable_output_id: Option<&str>,
        target_headphone_id: &str,
        _previous_default_id: Option<String>,
        dsp_control: Arc<SharedDspControl>,
    ) -> Result<Self, String> {
        let _com = ComScope::new()?;
        ensure_workers_idle()?;
        if target_headphone_id == cable_input_id {
            return Err(
                "Thiết bị đầu ra trùng với VB-Cable Input; hãy chọn tai nghe hoặc DAC khác."
                    .to_string(),
            );
        }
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

        // 1. Inspect capture format from VB-Cable via WASAPI Loopback on CABLE Input
        let (capture_dev_id, use_loopback) = (cable_input_id.to_string(), true);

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

        // Capture separate eConsole, eMultimedia & eCommunications default roles for faithful restoration.
        // Never silently ignore role query errors or substitute one role into another.
        let (raw_console, raw_multi, raw_comm) = get_default_render_roles();
        let raw_console =
            raw_console.map_err(|e| format!("Không đọc được thiết bị mặc định Windows: {e}"))?;
        let raw_multi =
            raw_multi.map_err(|e| format!("Không đọc được thiết bị mặc định Windows: {e}"))?;
        let raw_comm =
            raw_comm.map_err(|e| format!("Không đọc được thiết bị mặc định Windows: {e}"))?;
        let previous_console_id =
            resolve_restore_role_target(raw_console, cable_input_id, target_headphone_id);
        let previous_multimedia_id =
            resolve_restore_role_target(raw_multi, cable_input_id, target_headphone_id);
        let previous_communications_id =
            resolve_restore_role_target(raw_comm, cable_input_id, target_headphone_id);

        // 3. Save endpoint volumes & persist recovery state BEFORE modifying any endpoint.
        // Never forcefully unmute an endpoint that the user had muted!
        let mut saved_volumes = Vec::new();
        let mut vol_targets: Vec<&str> = Vec::with_capacity(2);
        for ep_id in [target_headphone_id, cable_input_id] {
            if !vol_targets.contains(&ep_id) {
                vol_targets.push(ep_id);
            }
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
            communications_id: previous_communications_id.clone(),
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
                communications_id: previous_communications_id.clone(),
                saved_volumes: saved_volumes.clone(),
                cable_input_id: cable_input_id.to_string(),
            }) {
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err(format!("Không cập nhật được trạng thái khôi phục: {e}"));
            }
        }

        let hw_vol_verified = target_hp_verified && all_targets_verified;
        let hw_vol_partial = !hw_vol_verified && any_endpoint_changed;

        // Ring buffer holds ~500ms of interleaved f32 stereo samples (at max of capture/render rate)
        let rb_capacity = ((capture_rate.max(probed_fmt.sample_rate) as usize) * 2) / 2;
        let rb = HeapRb::<f32>::new(rb_capacity.max(32768));
        let (mut prod, mut cons) = rb.split();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let runtime_error = Arc::new(Mutex::new(None));
        let (cap_ready_tx, cap_ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let (ren_ready_tx, ren_ready_rx) = std::sync::mpsc::channel::<Result<NegotiatedFormat, String>>();

        // 4. Spawn Render Thread (WASAPI Exclusive + 64-bit DSP)
        let stop_ren = Arc::clone(&stop_flag);
        let err_ren = Arc::clone(&runtime_error);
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
                let ev;
                let (client, fmt, ev_opt) = match init_exclusive_render(&dev, capture_rate, true) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };
                let Some(ev_raw) = ev_opt else {
                    let _ = ren_ready_tx.send(Err("Missing exclusive event handle".into()));
                    return;
                };
                ev = OwnedHandle::new(ev_raw);

                let render_client: IAudioRenderClient = match unsafe { client.GetService() } {
                    Ok(rc) => rc,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(format!("GetService failed: {e}")));
                        return;
                    }
                };

                let (initial_settings, mut last_dsp_ver) = dsp_ren.snapshot_blocking();
                let mut dsp = match DspPipeline::try_new_fixed_latency(
                    capture_rate,
                    fmt.sample_rate,
                    &initial_settings,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };

                if let Err(e) = prime_silence(&render_client, fmt.buffer_frames) {
                    let _ = ren_ready_tx.send(Err(e));
                    return;
                }
                if stop_ren.load(Ordering::Acquire) {
                    return;
                }
                unsafe {
                    if let Err(e) = client.Start() {
                        let _ = ren_ready_tx.send(Err(format!("Exclusive Start failed: {e}")));
                        return;
                    }
                }

                let _active = ActiveClient(Some(&client));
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
                let mut consecutive_timeouts = 0u32;
                let mut op_errs = WasapiOpErrors::default();

                while !stop_ren.load(Ordering::Acquire) {
                    let wait = unsafe { WaitForSingleObject(ev.raw(), 200) };
                    match handle_tab1_wait_result(
                        wait.0,
                        &mut consecutive_timeouts,
                        TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS,
                    ) {
                        Tab1WaitOutcome::Ready => {}
                        Tab1WaitOutcome::Continue => continue,
                        Tab1WaitOutcome::FatalTimeout => {
                            record_runtime_error(
                                &err_ren,
                                &stop_ren,
                                "Render WASAPI Exclusive hết thời gian chờ tín hiệu (timeout)."
                                    .to_string(),
                            );
                            break;
                        }
                        Tab1WaitOutcome::FatalWaitError => {
                            record_runtime_error(
                                &err_ren,
                                &stop_ren,
                                format!(
                                    "Render WaitForSingleObject thất bại (0x{:08X})",
                                    wait.0
                                ),
                            );
                            break;
                        }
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
                            let max_in_frames = in_scratch.len() / 2;
                            let need_in_frames = crate::dsp::compute_pull_frames(
                                deficit_out,
                                ratio,
                                dsp.resampler_input_frames_needed(),
                                max_in_frames,
                            );
                            let want_samples = need_in_frames * 2;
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
                        let ptr = match render_client.GetBuffer(fmt.buffer_frames) {
                            Ok(p) => {
                                op_errs.reset_get_buffer();
                                p
                            }
                            Err(e) => {
                                let too_many = op_errs.fail_get_buffer();
                                if is_fatal_wasapi_error(&e) || too_many {
                                    record_runtime_error(
                                        &err_ren,
                                        &stop_ren,
                                        format_wasapi_runtime_error("Render GetBuffer", &e),
                                    );
                                    break;
                                }
                                continue;
                            }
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
                                if use_loopback {
                                    // Reset priming on loopback idle so resume prebuffers ~25ms cleanly.
                                    primed = false;
                                } else {
                                    dsp_ren.telemetry.inc_xrun();
                                    dsp_ren
                                        .telemetry
                                        .add_inserted_silence_frames(block_frames as u32);
                                }
                            }
                            // Write silence cleanly while waiting for ringbuf to refill
                            dst_bytes.fill(0);
                            dsp_ren.telemetry.update(0.0, 0.0, 0.0, 0.0);
                        }

                        if let Err(e) = render_client.ReleaseBuffer(fmt.buffer_frames, 0) {
                            let too_many = op_errs.fail_release_buffer();
                            if is_fatal_wasapi_error(&e) || too_many {
                                record_runtime_error(
                                    &err_ren,
                                    &stop_ren,
                                    format_wasapi_runtime_error("Render ReleaseBuffer", &e),
                                );
                                break;
                            }
                            continue;
                        }
                        op_errs.reset_release_buffer();
                    }
                }

            });

        let render_thread = match render_spawn {
            Ok(h) => h,
            Err(e) => {
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err(format!("Failed to spawn render thread: {e}"));
            }
        };

        let negotiated_format = match ren_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(fmt)) => fmt,
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err(e);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err("Timeout starting WASAPI Exclusive render thread".into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err(
                    "WASAPI Exclusive render thread exited unexpectedly during startup".into(),
                );
            }
        };

        // 5. Spawn Capture Thread (VB-Cable Shared Capture)
        let stop_cap = Arc::clone(&stop_flag);
        let err_cap = Arc::clone(&runtime_error);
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
                    capture_rate,
                    use_loopback,
                    &stop_cap,
                    &err_cap,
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
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err(format!("Failed to spawn capture thread: {e}"));
            }
        };

        match cap_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(capture_thread);
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err(e);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(capture_thread);
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err("Timeout starting VB-Cable capture thread".into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(capture_thread);
                retire_worker(render_thread);
                let failed_volumes = restore_saved_volumes(&saved_volumes);
                persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
                return Err("VB-Cable capture thread exited unexpectedly during startup".into());
            }
        }

        // Abort before switching the Windows default endpoint if either worker already failed.
        if stop_flag.load(Ordering::Acquire) {
            let early_err = runtime_error
                .lock()
                .clone()
                .unwrap_or_else(|| "Luồng âm thanh đã dừng bất ngờ ngay khi khởi động.".to_string());
            retire_worker(capture_thread);
            retire_worker(render_thread);
            let failed_volumes = restore_saved_volumes(&saved_volumes);
            persist_or_clear_recovery(cable_input_id, None, None, None, failed_volumes);
            return Err(early_err);
        }

        // 6. Switch Windows Default Playback Device to VB-Cable Input
        if let Err(e) = set_default_playback_device(cable_input_id) {
            stop_flag.store(true, Ordering::Release);
            retire_worker(capture_thread);
            retire_worker(render_thread);
            let rollback_state = RecoveryState {
                schema_version: RECOVERY_SCHEMA_VERSION,
                console_id: previous_console_id,
                multimedia_id: previous_multimedia_id,
                communications_id: previous_communications_id,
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
            runtime_error,
            cable_input_id: cable_input_id.to_string(),
            previous_console_id,
            previous_multimedia_id,
            previous_communications_id,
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

    pub fn runtime_error(&self) -> Option<String> {
        self.runtime_error.lock().clone()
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
            finish_worker(h);
        }
        if let Some(h) = self.render_thread.take() {
            finish_worker(h);
        }

        let has_pending = self.recovery_active
            || !self.saved_volumes.is_empty()
            || self.previous_console_id.is_some()
            || self.previous_multimedia_id.is_some()
            || self.previous_communications_id.is_some();
        if !has_pending {
            return None;
        }

        let state = RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: self.previous_console_id.take(),
            multimedia_id: self.previous_multimedia_id.take(),
            communications_id: self.previous_communications_id.take(),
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

#[allow(clippy::too_many_arguments)]
fn run_capture_loop(
    device_id: &str,
    expected_capture_rate: u32,
    use_loopback: bool,
    stop_flag: &AtomicBool,
    runtime_error: &Arc<Mutex<Option<String>>>,
    prod: &mut ringbuf::HeapProd<f32>,
    dsp_ctrl: &SharedDspControl,
    ready_tx: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    unsafe {
        let dev = open_device_by_id(device_id)?;
        let ev_opt;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Capture Activate failed: {e}"))?;
        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("Capture GetMixFormat failed: {e}"))?;

        let sample_rate = (*mix_ptr).nSamplesPerSec;
        let channels = (*mix_ptr).nChannels as usize;
        let bits = (*mix_ptr).wBitsPerSample;
        let block_align = (*mix_ptr).nBlockAlign as usize;
        let format_tag = (*mix_ptr).wFormatTag;
        let (is_float, is_pcm_int, channel_mask) = if format_tag == 3 {
            (true, false, 0u32)
        } else if format_tag == (WAVE_FORMAT_PCM as u16) {
            (false, true, 0u32)
        } else if format_tag == WAVE_FORMAT_EXTENSIBLE_TAG && (*mix_ptr).cbSize >= 22 {
            let ext_ptr = mix_ptr as *const WAVEFORMATEXTENSIBLE;
            let subformat = std::ptr::addr_of!((*ext_ptr).SubFormat).read_unaligned();
            let mask = std::ptr::addr_of!((*ext_ptr).dwChannelMask).read_unaligned();
            (
                subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                subformat == KSDATAFORMAT_SUBTYPE_PCM,
                mask,
            )
        } else {
            (false, false, 0u32)
        };

        let mut temp_stereo: Vec<f32> = Vec::with_capacity(8192);
        let mut frame_scratch = [0.0_f64; 32];

        let format_err = if sample_rate != expected_capture_rate {
            Some(format!(
                "Tần số lấy mẫu của VB-Cable đã thay đổi ({expected_capture_rate} Hz -> {sample_rate} Hz). Hãy thử bật lại."
            ))
        } else if channels == 0 || channels > frame_scratch.len() {
            Some(format!(
                "Số kênh VB-Cable không được hỗ trợ ({channels} kênh; tối đa {}).",
                frame_scratch.len()
            ))
        } else if bits == 0 || !bits.is_multiple_of(8) || block_align != channels * ((bits as usize) / 8) {
            Some(format!(
                "Định dạng khung VB-Cable không hợp lệ (block_align={block_align}, channels={channels}, bits={bits})."
            ))
        } else if !((bits == 32 && is_float) || (is_pcm_int && matches!(bits, 16 | 24 | 32))) {
            Some(format!(
                "Định dạng âm thanh VB-Cable không được hỗ trợ (tag={format_tag}, {bits}-bit, float={is_float}, pcm={is_pcm_int})."
            ))
        } else {
            None
        };
        if let Some(err) = format_err {
            CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
            return Err(err);
        }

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

        ev_opt = if !use_loopback {
            Some(OwnedHandle::new(
                CreateEventW(None, false, false, None)
                    .map_err(|e| format!("Capture CreateEventW failed: {e}"))?,
            ))
        } else {
            None
        };
        if let Some(ev) = &ev_opt {
            client.SetEventHandle(ev.raw())
                .map_err(|e| format!("Capture SetEventHandle failed: {e}"))?;
        }

        let cap_client: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;

        if stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        client
            .Start()
            .map_err(|e| format!("Capture Start failed: {e}"))?;
        let _active = ActiveClient(Some(&client));
        let _ = ready_tx.send(Ok(()));

        let mut op_errs = WasapiOpErrors::default();

        'outer: while !stop_flag.load(Ordering::Acquire) {
            if let Some(ref ev) = ev_opt {
                let wait = WaitForSingleObject(ev.raw(), 50);
                if wait == WAIT_FAILED {
                    record_runtime_error(
                        runtime_error,
                        stop_flag,
                        "Capture WaitForSingleObject thất bại (WAIT_FAILED)".to_string(),
                    );
                    break;
                }
            } else {
                thread::sleep(Duration::from_millis(5));
            }
            if stop_flag.load(Ordering::Acquire) {
                break;
            }

            loop {
                match cap_client.GetNextPacketSize() {
                    Ok(0) => {
                        op_errs.reset_next_packet();
                        break;
                    }
                    Ok(_) => {
                        op_errs.reset_next_packet();
                    }
                    Err(e) => {
                        let too_many = op_errs.fail_next_packet();
                        if is_fatal_wasapi_error(&e) || too_many {
                            record_runtime_error(
                                runtime_error,
                                stop_flag,
                                format_wasapi_runtime_error("Capture GetNextPacketSize", &e),
                            );
                            break 'outer;
                        }
                        break;
                    }
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut pkt_flags = 0u32;

                if let Err(e) = cap_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut pkt_flags,
                    None,
                    None,
                ) {
                    let too_many = op_errs.fail_get_buffer();
                    if is_fatal_wasapi_error(&e) || too_many {
                        record_runtime_error(
                            runtime_error,
                            stop_flag,
                            format_wasapi_runtime_error("Capture GetBuffer", &e),
                        );
                        break 'outer;
                    }
                    break;
                }
                op_errs.reset_get_buffer();

                let nf = num_frames as usize;
                if nf == 0 {
                    if let Err(e) = cap_client.ReleaseBuffer(num_frames) {
                        let too_many = op_errs.fail_release_buffer();
                        if is_fatal_wasapi_error(&e) || too_many {
                            record_runtime_error(
                                runtime_error,
                                stop_flag,
                                format_wasapi_runtime_error("Capture ReleaseBuffer", &e),
                            );
                            break 'outer;
                        }
                    } else {
                        op_errs.reset_release_buffer();
                    }
                    break;
                }

                temp_stereo.clear();
                let is_silent = (pkt_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                    || data_ptr.is_null();
                if is_silent {
                    temp_stereo.resize(nf * 2, 0.0);
                } else if channels == 0 || channels > frame_scratch.len() {
                    dsp_ctrl.telemetry.add_dropped_capture_frames(nf as u32);
                    temp_stereo.resize(nf * 2, 0.0);
                } else if bits == 32 && is_float {
                    let samples = std::slice::from_raw_parts(data_ptr as *const f32, nf * channels);
                    for f in 0..nf {
                        let base = f * channels;
                        let (l, r) = if channels == 1 {
                            let v = samples[base];
                            (v, v)
                        } else if channels == 2 {
                            (samples[base], samples[base + 1])
                        } else {
                            for ch in 0..channels {
                                frame_scratch[ch] = samples[base + ch] as f64;
                            }
                            let (dl, dr) =
                                downmix_multichannel_frame(&frame_scratch[..channels], channel_mask);
                            (dl as f32, dr as f32)
                        };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
                    }
                } else if bits == 32 && is_pcm_int {
                    let samples = std::slice::from_raw_parts(data_ptr as *const i32, nf * channels);
                    for f in 0..nf {
                        let base = f * channels;
                        let (l, r) = if channels == 1 {
                            let v = (samples[base] as f64 / 2_147_483_648.0) as f32;
                            (v, v)
                        } else if channels == 2 {
                            (
                                (samples[base] as f64 / 2_147_483_648.0) as f32,
                                (samples[base + 1] as f64 / 2_147_483_648.0) as f32,
                            )
                        } else {
                            for ch in 0..channels {
                                frame_scratch[ch] = (samples[base + ch] as f64) / 2_147_483_648.0;
                            }
                            let (dl, dr) =
                                downmix_multichannel_frame(&frame_scratch[..channels], channel_mask);
                            (dl as f32, dr as f32)
                        };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
                    }
                } else if bits == 24 && is_pcm_int {
                    let bytes = std::slice::from_raw_parts(data_ptr, nf * channels * 3);
                    let decode_24 = |idx: usize| -> f64 {
                        let b0 = bytes[idx] as u32;
                        let b1 = bytes[idx + 1] as u32;
                        let b2 = bytes[idx + 2] as u32;
                        let raw = ((b2 << 24) | (b1 << 16) | (b0 << 8)) as i32 >> 8;
                        (raw as f64) / 8_388_608.0
                    };
                    for f in 0..nf {
                        let base = f * channels * 3;
                        let (l, r) = if channels == 1 {
                            let v = decode_24(base) as f32;
                            (v, v)
                        } else if channels == 2 {
                            (decode_24(base) as f32, decode_24(base + 3) as f32)
                        } else {
                            for (ch, slot) in frame_scratch.iter_mut().enumerate().take(channels) {
                                *slot = decode_24(base + ch * 3);
                            }
                            let (dl, dr) =
                                downmix_multichannel_frame(&frame_scratch[..channels], channel_mask);
                            (dl as f32, dr as f32)
                        };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
                    }
                } else if bits == 16 && is_pcm_int {
                    let samples = std::slice::from_raw_parts(data_ptr as *const i16, nf * channels);
                    for f in 0..nf {
                        let base = f * channels;
                        let (l, r) = if channels == 1 {
                            let v = (samples[base] as f64 / 32_768.0) as f32;
                            (v, v)
                        } else if channels == 2 {
                            (
                                (samples[base] as f64 / 32_768.0) as f32,
                                (samples[base + 1] as f64 / 32_768.0) as f32,
                            )
                        } else {
                            for ch in 0..channels {
                                frame_scratch[ch] = (samples[base + ch] as f64) / 32_768.0;
                            }
                            let (dl, dr) =
                                downmix_multichannel_frame(&frame_scratch[..channels], channel_mask);
                            (dl as f32, dr as f32)
                        };
                        temp_stereo.push(l);
                        temp_stereo.push(r);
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
                if let Err(e) = cap_client.ReleaseBuffer(num_frames) {
                    let too_many = op_errs.fail_release_buffer();
                    if is_fatal_wasapi_error(&e) || too_many {
                        record_runtime_error(
                            runtime_error,
                            stop_flag,
                            format_wasapi_runtime_error("Capture ReleaseBuffer", &e),
                        );
                        break 'outer;
                    }
                    break;
                }
                op_errs.reset_release_buffer();
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASK_5_1: u32 = SPEAKER_FRONT_LEFT
        | SPEAKER_FRONT_RIGHT
        | SPEAKER_FRONT_CENTER
        | SPEAKER_LOW_FREQUENCY
        | SPEAKER_BACK_LEFT
        | SPEAKER_BACK_RIGHT;

    #[test]
    fn test_resolve_restore_role_target_falls_back_when_stuck_on_cable() {
        assert_eq!(
            resolve_restore_role_target(Some("speakers".into()), "cable_in", "headphones"),
            Some("speakers".into())
        );
        assert_eq!(
            resolve_restore_role_target(Some("cable_in".into()), "cable_in", "headphones"),
            Some("headphones".into())
        );
        assert_eq!(
            resolve_restore_role_target(None, "cable_in", "headphones"),
            Some("headphones".into())
        );
    }

    #[test]
    fn test_downmix_5_1_per_channel_impulses() {
        let assert_impulse = |idx: usize, mask: u32, check: fn(f64, f64)| {
            let mut frame = [0.0_f64; 6];
            frame[idx] = 1.0;
            let (l, r) = downmix_multichannel_frame(&frame, mask);
            check(l, r);
        };

        for mask in [MASK_5_1, 0u32] {
            // FL -> left only
            assert_impulse(0, mask, |l, r| {
                assert!(l > 0.0 && r.abs() < 1e-12, "FL must be left-only: ({l}, {r})");
            });
            // FR -> right only
            assert_impulse(1, mask, |l, r| {
                assert!(r > 0.0 && l.abs() < 1e-12, "FR must be right-only: ({l}, {r})");
            });
            // FC -> equal L & R
            assert_impulse(2, mask, |l, r| {
                assert!(l > 0.0 && (l - r).abs() < 1e-12, "FC must be symmetric: ({l}, {r})");
            });
            // LFE -> equal L & R (attenuated relative to FC)
            assert_impulse(3, mask, |l, r| {
                assert!(l > 0.0 && (l - r).abs() < 1e-12, "LFE must be symmetric: ({l}, {r})");
            });
            // BL -> left only
            assert_impulse(4, mask, |l, r| {
                assert!(l > 0.0 && r.abs() < 1e-12, "BL must be left-only: ({l}, {r})");
            });
            // BR -> right only
            assert_impulse(5, mask, |l, r| {
                assert!(r > 0.0 && l.abs() < 1e-12, "BR must be right-only: ({l}, {r})");
            });

            // All-ones frame must stay bounded within [-1.0, 1.0]
            let (l_all, r_all) = downmix_multichannel_frame(&[1.0; 6], mask);
            assert!(l_all <= 1.0 + 1e-12 && r_all <= 1.0 + 1e-12);
            assert!((l_all - 1.0).abs() < 1e-12 && (r_all - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn test_downmix_center_vs_lfe_ratio_and_edge_cases() {
        let mut fc = [0.0_f64; 6];
        fc[2] = 1.0;
        let (fc_l, _) = downmix_multichannel_frame(&fc, MASK_5_1);
        let mut lfe = [0.0_f64; 6];
        lfe[3] = 1.0;
        let (lfe_l, _) = downmix_multichannel_frame(&lfe, MASK_5_1);
        assert!(
            ((fc_l / lfe_l) - (std::f64::consts::FRAC_1_SQRT_2 / 0.5)).abs() < 1e-12,
            "unexpected FC/LFE ratio: {}",
            fc_l / lfe_l
        );
        assert_eq!(downmix_multichannel_frame(&[], 0), (0.0, 0.0));
        assert_eq!(downmix_multichannel_frame(&[0.5], 0), (0.5, 0.5));
        assert_eq!(downmix_multichannel_frame(&[0.25, -0.75], 0), (0.25, -0.75));
    }

    #[test]
    fn test_tab1_render_wait_timeout_limits_retries() {
        let mut timeouts = 0u32;
        for _ in 0..(TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS - 1) {
            assert_eq!(
                handle_tab1_wait_result(
                    windows::Win32::Foundation::WAIT_TIMEOUT.0,
                    &mut timeouts,
                    TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS,
                ),
                Tab1WaitOutcome::Continue
            );
        }
        assert_eq!(
            handle_tab1_wait_result(
                windows::Win32::Foundation::WAIT_TIMEOUT.0,
                &mut timeouts,
                TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS,
            ),
            Tab1WaitOutcome::FatalTimeout
        );

        // Ready resets counter cleanly.
        assert_eq!(
            handle_tab1_wait_result(
                WAIT_OBJECT_0.0,
                &mut timeouts,
                TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS,
            ),
            Tab1WaitOutcome::Ready
        );
        assert_eq!(timeouts, 0);
        assert_eq!(
            handle_tab1_wait_result(
                WAIT_FAILED.0,
                &mut timeouts,
                TAB1_MAX_CONSECUTIVE_WAIT_TIMEOUTS,
            ),
            Tab1WaitOutcome::FatalWaitError
        );
    }

    #[test]
    fn test_tab1_per_op_error_counters_reach_threshold_independently() {
        let mut errs = WasapiOpErrors::default();
        // Repeated GetNextPacketSize Ok(n>0) must NOT mask repeated GetBuffer errors.
        for i in 1..TAB1_MAX_CONSECUTIVE_OP_ERRORS {
            errs.reset_next_packet();
            assert!(!errs.fail_get_buffer(), "should not trip on err #{i}");
        }
        errs.reset_next_packet();
        assert!(errs.fail_get_buffer(), "must trip on 5th GetBuffer error");

        // Same isolation for ReleaseBuffer errors even when GetNextPacketSize & GetBuffer succeed.
        let mut rel_errs = WasapiOpErrors::default();
        for i in 1..TAB1_MAX_CONSECUTIVE_OP_ERRORS {
            rel_errs.reset_next_packet();
            rel_errs.reset_get_buffer();
            assert!(!rel_errs.fail_release_buffer(), "should not trip on rel err #{i}");
        }
        rel_errs.reset_next_packet();
        rel_errs.reset_get_buffer();
        assert!(rel_errs.fail_release_buffer(), "must trip on 5th ReleaseBuffer error");
    }
}

#[test]
fn chime_propagates_wait_and_buffer_failures_including_drain() {
    assert!(chime_wait(WAIT_OBJECT_0.0).is_ok());
    assert!(chime_wait(WAIT_FAILED.0).is_err());
    assert!(chime_wait(windows::Win32::Foundation::WAIT_TIMEOUT.0).is_err());
    for stage in ["GetBuffer", "ReleaseBuffer"] {
        for failed in [0, 4, 8, 12] {
            let result = submit_chime(5, 4, |pos| {
                if pos == failed { Err(stage.into()) } else { Ok(()) }
            });
            assert_eq!(result.unwrap_err(), stage);
        }
    }
    let mut offsets = Vec::new();
    submit_chime(5, 4, |pos| { offsets.push(pos); Ok(()) }).unwrap();
    assert_eq!(offsets, [0, 4, 8, 12]);
}

#[test]
fn stalled_worker_blocks_new_session_until_release() {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let h = thread::spawn(move || { let _ = rx.recv(); });
    retire_worker(h);
    assert!(ensure_workers_idle().is_err());
    tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while ensure_workers_idle().is_err() {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
}
