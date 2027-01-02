use crate::audio::devices::{
    clear_recovery_state, create_device_enumerator, get_default_render_roles, get_endpoint_volume,
    has_pending_recovery_state, recover_from_previous_crash, recover_state_with,
    restore_volume_entry_with, save_recovery_state, set_default_playback_device,
    set_default_playback_device_for_role, set_endpoint_mute, set_endpoint_volume_scalar, ComScope,
    RecoveryState, SavedVolumeEntry, RECOVERY_SCHEMA_VERSION,
};
use crate::audio::loopback_feed::LoopbackFeed;
use crate::dsp::{AudioTelemetry, DspPipeline, DspSettings, SampleQuantization, SharedDspControl};
use parking_lot::Mutex;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, S_OK};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};

/// How often the audio threads look after the card's queue.
pub(crate) const LOOK_INTERVAL: Duration = Duration::from_millis(5);
/// Lengths to ask for the card's queue. Not every driver grants the longest one.
const QUEUE_LENGTHS_MS: [i64; 3] = [250, 100, 40];
/// The card gets its sound in blocks of this length, if its queue has room for two of them.
pub(crate) const BLOCK_MS: usize = 20;
/// Looks in a row without any progress (about two seconds) that mean the card is stuck.
const FROZEN_LOOKS: u32 = 400;
/// Failed looks in a row before Tab 1 gives up. For that long, the card plays on from its queue.
const MAX_FAILED_LOOKS: u32 = 20;
/// How much sound Windows keeps for Tab 1 while the audio thread is held up.
const CAPTURE_BUFFER: Duration = Duration::from_millis(500);
const MAX_CAPTURE_CHANNELS: usize = 32;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const WAVE_FORMAT_PCM_TAG: u16 = WAVE_FORMAT_PCM as u16;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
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

    /// Frames to hand over at a time. Two blocks always fit, even if the driver granted a much
    /// shorter queue than it was asked for.
    pub(crate) fn block_frames(&self) -> usize {
        let block = self.sample_rate as usize * BLOCK_MS / 1000;
        block.min(self.buffer_frames as usize / 2).max(1)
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
            wFormatTag: WAVE_FORMAT_PCM_TAG,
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

#[derive(Debug)]
pub(crate) enum AudioError {
    /// The card no longer plays, although there is sound in its queue.
    Frozen,
    Call(&'static str, windows::core::Error),
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frozen => write!(f, "hết thời gian chờ tín hiệu (timeout)."),
            Self::Call(call, e) => write!(f, "{call} thất bại ({e})"),
        }
    }
}

impl AudioError {
    /// Trying again cannot help.
    fn is_fatal(&self) -> bool {
        match self {
            Self::Frozen => true,
            Self::Call(_, e) => [
                AUDCLNT_E_DEVICE_INVALIDATED,
                AUDCLNT_E_SERVICE_NOT_RUNNING,
                AUDCLNT_E_RESOURCES_INVALIDATED,
            ]
            .contains(&e.code()),
        }
    }

    /// What Tab 1 tells the user when it has to stop.
    fn advice(&self) -> &'static str {
        match self {
            Self::Frozen => "Tai nghe/DAC không còn nhận âm thanh. Hãy kiểm tra lại thiết bị rồi bấm nút nguồn để bật lại.",
            Self::Call(_, e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => "Thiết bị âm thanh đã bị ngắt kết nối hoặc thay đổi. Hãy kiểm tra lại tai nghe/DAC rồi bấm nút nguồn để bật lại.",
            Self::Call(_, e) if e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING => "Dịch vụ âm thanh Windows đang tạm dừng. Hãy bật lại Windows Audio hoặc tắt và mở lại ứng dụng.",
            Self::Call(_, e) if e.code() == AUDCLNT_E_RESOURCES_INVALIDATED => "Phiên âm thanh Exclusive đã bị hệ thống hoặc ứng dụng khác tạm ngắt. Hãy bấm nút nguồn để bật lại.",
            Self::Call(..) => "Luồng âm thanh gặp gián đoạn ngoài ý muốn. Hãy bấm nút nguồn để bật lại hoặc tắt mở lại ứng dụng.",
        }
    }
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

/// A sound card in WASAPI Exclusive mode. It plays from one long queue that the audio thread tops up
/// every few milliseconds, so nobody hears it when that thread is held up for a moment. (With
/// events there are only two short blocks, and a missed event makes the card repeat old sound.)
pub(crate) struct ExclusiveOutput {
    render: IAudioRenderClient,
    client: IAudioClient,
    pub(crate) format: NegotiatedFormat,
    queued: u32,
    frozen_looks: u32,
}

impl ExclusiveOutput {
    fn new(client: IAudioClient, mut format: NegotiatedFormat) -> Result<Self, String> {
        unsafe {
            format.buffer_frames =
                client.GetBufferSize().map_err(|e| format!("GetBufferSize failed: {e}"))?;
            let render = client
                .GetService()
                .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;
            Ok(Self { render, client, format, queued: 0, frozen_looks: 0 })
        }
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        2 * (self.format.bits_per_container as usize / 8)
    }

    /// Starts playing, with a little silence in front that lasts until the first look.
    pub(crate) fn start(&mut self) -> Result<(), String> {
        let silence = vec![0; self.format.block_frames() * self.frame_bytes()];
        self.write(&silence)
            .and_then(|()| unsafe { self.client.Start() }.map_err(|e| AudioError::Call("Start", e)))
            .map_err(|e| format!("Exclusive Start failed: {e}"))
    }

    /// How many frames the card still has to play. This also notices when the card is stuck. It
    /// counts looks, because the clock jumps when the computer wakes from sleep. Asking again
    /// within one look does no harm: a card that is stuck takes nothing, so there is no reason to.
    pub(crate) fn queued(&mut self) -> Result<usize, AudioError> {
        let queued = unsafe { self.client.GetCurrentPadding() }
            .map_err(|e| AudioError::Call("GetCurrentPadding", e))?;
        let progress = queued == 0 || queued != self.queued;
        self.frozen_looks = if progress { 0 } else { self.frozen_looks + 1 };
        self.queued = queued;
        if self.frozen_looks >= FROZEN_LOOKS {
            return Err(AudioError::Frozen);
        }
        Ok(queued as usize)
    }

    /// How many more frames fit into the queue.
    pub(crate) fn room(&self) -> usize {
        self.format.buffer_frames.saturating_sub(self.queued) as usize
    }

    /// Adds whole frames to the queue. They have to fit.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), AudioError> {
        let frames = (bytes.len() / self.frame_bytes()) as u32;
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            let data = self
                .render
                .GetBuffer(frames)
                .map_err(|e| AudioError::Call("GetBuffer", e))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            self.render
                .ReleaseBuffer(frames, 0)
                .map_err(|e| AudioError::Call("ReleaseBuffer", e))?;
        }
        self.queued += frames;
        Ok(())
    }

    /// Plays all of `bytes` and returns once the last frame has been heard.
    fn play_to_end(&mut self, bytes: &[u8]) -> Result<(), AudioError> {
        let block = self.format.block_frames();
        let silence = vec![0; block * 2 * self.frame_bytes()];
        for bytes in [bytes, &silence] {
            for part in bytes.chunks(block * self.frame_bytes()) {
                while self.queued()? > block * 4 || self.room() < block {
                    thread::sleep(LOOK_INTERVAL);
                }
                self.write(part)?;
            }
        }
        while self.queued()? > block {
            thread::sleep(LOOK_INTERVAL);
        }
        Ok(())
    }
}

impl Drop for ExclusiveOutput {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// Opens `device` without events, which allows a queue that is much longer than one block.
fn initialize_exclusive(
    device: &IMMDevice,
    wf: &WAVEFORMATEXTENSIBLE,
) -> Result<IAudioClient, String> {
    let mut failure = String::new();
    for ms in QUEUE_LENGTHS_MS {
        let mut duration = ms * 10_000;
        // Some drivers only take whole blocks of their own, and say which length would be right.
        for _ in 0..2 {
            unsafe {
                // A client that failed to initialize cannot be used again.
                let client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("Activate IAudioClient failed: {e}"))?;
                let mut period = 0i64;
                let _ = client.GetDevicePeriod(Some(&mut period), None);
                let Err(e) = client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    0,
                    duration,
                    period,
                    &wf.Format,
                    None,
                ) else {
                    return Ok(client);
                };
                failure = e.to_string();
                if e.code() != AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                    break;
                }
                let frames = client
                    .GetBufferSize()
                    .map_err(|e| format!("GetBufferSize after unaligned error failed: {e}"))?;
                let rate = wf.Format.nSamplesPerSec as f64;
                duration = (10_000_000.0 * (frames as f64) / rate + 0.5) as i64;
            }
        }
    }
    Err(format!("IAudioClient::Initialize Exclusive failed: {failure}"))
}

/// Opens `device` with the first of these formats that it supports.
fn init_exclusive_render_inner(
    device: &IMMDevice,
    candidate_rates: &[u32],
    bit_candidates: &[(u16, u16, SampleQuantization, bool)],
    unsupported_err: String,
) -> Result<ExclusiveOutput, String> {
    let probe: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Activate IAudioClient failed: {e}"))?;
    for &sample_rate in candidate_rates {
        for &(bits_per_container, valid_bits, quant, legacy16) in bit_candidates {
            let wf = if legacy16 {
                build_pcm_legacy16(sample_rate)
            } else {
                build_pcm_extensible(sample_rate, bits_per_container, valid_bits)
            };
            let supported =
                unsafe { probe.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wf.Format, None) };
            if supported == S_OK {
                let format = NegotiatedFormat {
                    sample_rate,
                    bits_per_container,
                    valid_bits,
                    quant,
                    buffer_frames: 0,
                };
                return ExclusiveOutput::new(initialize_exclusive(device, &wf)?, format);
            }
        }
    }
    Err(unsupported_err)
}

/// Probes and initializes WASAPI Exclusive Mode on `device`, prioritizing 24-bit integer PCM
/// and matching `preferred_rate` first.
pub(crate) fn init_exclusive_render(
    device: &IMMDevice,
    preferred_rate: u32,
) -> Result<ExclusiveOutput, String> {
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
        "Thiết bị không hỗ trợ WASAPI Exclusive Mode (kiểm tra mục 'Allow applications to take exclusive control' trong Sound Settings).".to_string(),
    )
}

/// Initializes WASAPI Exclusive Mode for the Direct Player (Mode D1 Bit-Perfect & Mode D2 Direct DSP).
/// When `allow_rate_fallback` is `false` (Mode D1), strictly locks to `target_rate` and never
/// truncates below `min_valid_bits`. When `true` (Mode D2), prefers `target_rate` and falls back
/// across standard audiophile sample rates while prioritizing 24/32-bit PCM.
pub(crate) fn init_exclusive_render_exact(
    device: &IMMDevice,
    target_rate: u32,
    min_valid_bits: u16,
    allow_rate_fallback: bool,
) -> Result<ExclusiveOutput, String> {
    if allow_rate_fallback {
        return init_exclusive_render(device, target_rate);
    }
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
    init_exclusive_render_inner(device, &[target_rate], bit_candidates, err_msg)
}

/// Probes WASAPI Exclusive capabilities on `device_id` without playing audio (used by `--probe`).
pub fn probe_exclusive_capabilities(device_id: &str) -> Result<NegotiatedFormat, String> {
    ensure_workers_idle()?;
    let _com = ComScope::new()?;
    let output = init_exclusive_render(&open_device_by_id(device_id)?, 48000)?;
    Ok(output.format.clone())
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

// Normal stop takes one look plus the time the driver needs to close the stream.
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

/// A gentle stereo harmonic triad of 1.25 s: left, then right, then both. Every part starts and ends
/// at zero, so nothing clicks.
fn chime(sample_rate: u32) -> (Vec<f64>, Vec<f64>) {
    let rate = sample_rate as f64;
    (0..(rate * 1.25) as usize)
        .map(|i| {
            let t = (i as f64) / rate;
            let swell = |from: f64| {
                let u = ((t - from) / 0.45).clamp(0.0, 1.0);
                (PI * u).sin().powi(2) * 0.16
            };
            let u = ((t - 0.70) / 0.55).clamp(0.0, 1.0);
            let both = (PI * u).sin() * (1.0 - u * 0.35) * 0.14;
            let tone = |hz: f64| (2.0 * PI * hz * t).sin() + 0.35 * (4.0 * PI * hz * t).sin();
            (tone(523.25) * (swell(0.0) + both), tone(659.25) * (swell(0.35) + both))
        })
        .unzip()
}

/// Plays the chime directly through WASAPI Exclusive Mode on the target wired headphone so the
/// user can verify bit-clean Exclusive output immediately.
pub fn play_exclusive_test_chime(device_id: &str) -> Result<NegotiatedFormat, String> {
    ensure_workers_idle()?;
    let _com = ComScope::new()?;
    let mut output = init_exclusive_render(&open_device_by_id(device_id)?, 48000)?;
    let format = output.format.clone();
    let mut dsp = DspPipeline::new(
        format.sample_rate,
        format.sample_rate,
        &DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: true,
            dither_enabled: true,
            volume_percent: 70.0,
            ..Default::default()
        },
    );
    let (left, right) = chime(format.sample_rate);
    let mut bytes = vec![0; left.len() * output.frame_bytes()];
    dsp.write_pcm_bytes(&left, &right, format.quant, &mut bytes);
    output.start()?;
    output.play_to_end(&bytes).map_err(|e| format!("Test Exclusive: {e}"))?;
    Ok(format)
}

pub struct PureAudioEngine {
    stop_flag: Arc<AtomicBool>,
    runtime_error: Arc<Mutex<Option<String>>>,
    cable_input_id: String,
    previous_console_id: Option<String>,
    previous_multimedia_id: Option<String>,
    previous_communications_id: Option<String>,
    saved_volumes: Vec<SavedVolumeEntry>,
    audio_thread: Option<JoinHandle<()>>,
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
    /// 1. Opens `target_headphone_id` in Exclusive Mode and listens to what is played into
    ///    `cable_input_id`.
    /// 2. Saves the hardware volumes and raises them. Nothing else can play on the headphones any
    ///    more by then, so the user never hears another program at full volume.
    /// 3. Switches the Windows default playback device to `cable_input_id`.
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

        let (capture_rate, capture_bits) = probe_shared_mix_format(cable_input_id)?;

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

        let stop_flag = Arc::new(AtomicBool::new(false));
        let runtime_error = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel();
        let audio_thread = {
            let stop = Arc::clone(&stop_flag);
            let error = Arc::clone(&runtime_error);
            let cable = cable_input_id.to_string();
            let headphone = target_headphone_id.to_string();
            thread::Builder::new()
                .name("pureaudio-tab1".into())
                .spawn(move || {
                    let result = run_audio_thread(
                        &cable,
                        &headphone,
                        capture_rate,
                        &dsp_control,
                        &stop,
                        &ready_tx,
                    );
                    if let Err(e) = result {
                        *error.lock() = Some(e.clone());
                        stop.store(true, Ordering::Release);
                        // Only heard while the start is still waiting for this thread.
                        let _ = ready_tx.send(Err(e));
                    }
                })
                .map_err(|e| format!("Failed to spawn audio thread: {e}"))?
        };
        let started = ready_rx.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| {
            Err("Luồng âm thanh không khởi động được. Vui lòng thử lại.".to_string())
        });
        let negotiated_format = match started {
            Ok(format) => format,
            Err(e) => {
                stop_flag.store(true, Ordering::Release);
                retire_worker(audio_thread);
                return Err(e);
            }
        };

        // From here on, dropping the engine puts everything back the way it was.
        let mut engine = Self {
            stop_flag,
            runtime_error,
            cable_input_id: cable_input_id.to_string(),
            previous_console_id,
            previous_multimedia_id,
            previous_communications_id,
            saved_volumes: Vec::new(),
            audio_thread: Some(audio_thread),
            recovery_active: true,
            negotiated_format,
            capture_rate,
            capture_bits,
            hw_vol_verified: false,
            hw_vol_partial: false,
        };
        engine.raise_hardware_volumes(target_headphone_id)?;
        // Do not send the sound of the whole system into a thread that has already failed.
        if engine.stop_flag.load(Ordering::Acquire) {
            return Err(engine.runtime_error().unwrap_or_else(|| {
                "Luồng âm thanh đã dừng bất ngờ ngay khi khởi động.".to_string()
            }));
        }
        set_default_playback_device(cable_input_id)
            .map_err(|e| format!("Không thể chuyển loa mặc định sang VB-Cable: {e}"))?;
        Ok(engine)
    }

    fn recovery_state(&self) -> RecoveryState {
        RecoveryState {
            schema_version: RECOVERY_SCHEMA_VERSION,
            console_id: self.previous_console_id.clone(),
            multimedia_id: self.previous_multimedia_id.clone(),
            communications_id: self.previous_communications_id.clone(),
            saved_volumes: self.saved_volumes.clone(),
            cable_input_id: self.cable_input_id.clone(),
        }
    }

    /// Sets the headphones and VB-Cable to 100%, so that only the DSP controls the volume. What has
    /// to be put back later is on disk before anything changes. Never unmutes an endpoint that the
    /// user had muted!
    fn raise_hardware_volumes(&mut self, headphone_id: &str) -> Result<(), String> {
        let targets = [headphone_id, &self.cable_input_id.clone()].map(str::to_string);
        for endpoint_id in &targets {
            if let Ok((before_vol, before_mute)) = get_endpoint_volume(endpoint_id) {
                self.saved_volumes.push(SavedVolumeEntry {
                    endpoint_id: endpoint_id.clone(),
                    before_vol,
                    before_mute,
                    applied_vol: if before_mute { None } else { Some(1.0) },
                    applied_mute: None,
                });
            }
        }
        save_recovery_state(&self.recovery_state())?;

        let mut verified = 0;
        for entry in self.saved_volumes.iter_mut().filter(|e| !e.before_mute) {
            let raised = set_endpoint_volume_scalar(&entry.endpoint_id, 1.0).is_ok();
            match get_endpoint_volume(&entry.endpoint_id) {
                Ok((volume, _)) if !raised && (volume - entry.before_vol).abs() <= 0.005 => {
                    entry.applied_vol = None;
                }
                Ok((volume, mute)) => {
                    entry.applied_vol = Some(volume);
                    verified += (raised && volume >= 0.99 && !mute) as usize;
                }
                // Keep 100% as the applied volume, so stop() still tries to put it back.
                Err(_) => {}
            }
        }
        self.hw_vol_verified = verified == targets.len();
        self.hw_vol_partial = !self.hw_vol_verified && verified > 0;
        save_recovery_state(&self.recovery_state())
            .map_err(|e| format!("Không cập nhật được trạng thái khôi phục: {e}"))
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
        // Turn the headphones down before they are released: whatever plays on them next must not
        // start at 100%.
        self.saved_volumes = restore_saved_volumes(&self.saved_volumes);
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.audio_thread.take() {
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

/// How the samples of the shared stream are stored.
#[derive(Debug, Clone, Copy)]
struct SampleLayout {
    channels: usize,
    channel_mask: u32,
    sample_bytes: usize,
    is_float: bool,
}

impl SampleLayout {
    /// # Safety
    /// `mix` must point to a format as `IAudioClient::GetMixFormat` returns it.
    unsafe fn read_from(mix: *const WAVEFORMATEX, expected_rate: u32) -> Result<Self, String> {
        let rate = (*mix).nSamplesPerSec;
        let channels = (*mix).nChannels as usize;
        let bits = (*mix).wBitsPerSample;
        let block_align = (*mix).nBlockAlign as usize;
        let format_tag = (*mix).wFormatTag;
        let (is_float, is_pcm, channel_mask) = match format_tag {
            WAVE_FORMAT_IEEE_FLOAT_TAG => (true, false, 0),
            WAVE_FORMAT_PCM_TAG => (false, true, 0),
            WAVE_FORMAT_EXTENSIBLE_TAG if (*mix).cbSize >= 22 => {
                let ext = (mix as *const WAVEFORMATEXTENSIBLE).read_unaligned();
                let subformat = ext.SubFormat;
                (
                    subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                    subformat == KSDATAFORMAT_SUBTYPE_PCM,
                    ext.dwChannelMask,
                )
            }
            _ => (false, false, 0),
        };
        if rate != expected_rate {
            return Err(format!(
                "Tần số lấy mẫu của VB-Cable đã thay đổi ({expected_rate} Hz -> {rate} Hz). Hãy thử bật lại."
            ));
        }
        if channels == 0 || channels > MAX_CAPTURE_CHANNELS {
            return Err(format!(
                "Số kênh VB-Cable không được hỗ trợ ({channels} kênh; tối đa {MAX_CAPTURE_CHANNELS})."
            ));
        }
        if !matches!((is_float, is_pcm, bits), (true, _, 32) | (_, true, 16 | 24 | 32)) {
            return Err(format!(
                "Định dạng âm thanh VB-Cable không được hỗ trợ (tag={format_tag}, {bits}-bit, float={is_float}, pcm={is_pcm})."
            ));
        }
        let sample_bytes = bits as usize / 8;
        if block_align != channels * sample_bytes {
            return Err(format!(
                "Định dạng khung VB-Cable không hợp lệ (block_align={block_align}, channels={channels}, bits={bits})."
            ));
        }
        Ok(Self { channels, channel_mask, sample_bytes, is_float })
    }

    fn frame_bytes(&self) -> usize {
        self.channels * self.sample_bytes
    }

    /// Appends whole frames to `stereo`, mixed down to two channels.
    fn append_stereo(&self, packet: &[u8], stereo: &mut Vec<f32>) {
        let mut frame = [0.0_f64; MAX_CAPTURE_CHANNELS];
        let frame = &mut frame[..self.channels];
        for bytes in packet.chunks_exact(self.frame_bytes()) {
            for (value, bytes) in frame.iter_mut().zip(bytes.chunks_exact(self.sample_bytes)) {
                *value = self.sample(bytes);
            }
            let (l, r) = downmix_multichannel_frame(frame, self.channel_mask);
            stereo.extend([l as f32, r as f32]);
        }
    }

    fn sample(&self, bytes: &[u8]) -> f64 {
        let value = match *bytes {
            [a, b] => i16::from_le_bytes([a, b]) as f64 / 32_768.0,
            [a, b, c] => (i32::from_le_bytes([0, a, b, c]) >> 8) as f64 / 8_388_608.0,
            [a, b, c, d] if self.is_float => f32::from_le_bytes([a, b, c, d]) as f64,
            [a, b, c, d] => i32::from_le_bytes([a, b, c, d]) as f64 / 2_147_483_648.0,
            _ => 0.0,
        };
        // A program can play garbage such as "not a number". It must not get into the filters.
        if value.is_finite() {
            value
        } else {
            0.0
        }
    }
}

/// Reads what all programs together play into VB-Cable.
struct LoopbackReader {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    layout: SampleLayout,
    stereo: Vec<f32>,
    last_look: Instant,
    /// Where the next packet begins if nothing gets lost, in frames.
    next_position: u64,
}

impl LoopbackReader {
    fn open(device_id: &str, expected_rate: u32) -> Result<Self, String> {
        unsafe {
            let client: IAudioClient = open_device_by_id(device_id)?
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("Capture Activate failed: {e}"))?;
            let mix = client
                .GetMixFormat()
                .map_err(|e| format!("Capture GetMixFormat failed: {e}"))?;
            let layout = SampleLayout::read_from(mix, expected_rate).and_then(|layout| {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        CAPTURE_BUFFER.as_millis() as i64 * 10_000,
                        0,
                        mix,
                        None,
                    )
                    .map_err(|e| format!("Capture Initialize failed: {e}"))?;
                Ok(layout)
            });
            CoTaskMemFree(Some(mix as *const std::ffi::c_void));
            let capture = client
                .GetService()
                .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"));
            Ok(Self {
                layout: layout?,
                capture: capture?,
                client,
                stereo: Vec::with_capacity(8192),
                last_look: Instant::now(),
                next_position: 0,
            })
        }
    }

    fn start(&mut self) -> Result<(), String> {
        self.last_look = Instant::now();
        unsafe { self.client.Start() }.map_err(|e| format!("Capture Start failed: {e}"))
    }

    /// Hands over everything that has arrived since the last look.
    fn read_all(
        &mut self,
        feed: &mut LoopbackFeed,
        telemetry: &AudioTelemetry,
    ) -> Result<(), AudioError> {
        // The position also jumps where Windows sends nothing during a pause. Sound can only be
        // lost if nobody has looked for longer than the buffer lasts.
        let overflow = self.last_look.elapsed() >= CAPTURE_BUFFER;
        self.last_look = Instant::now();
        unsafe {
            while self
                .capture
                .GetNextPacketSize()
                .map_err(|e| AudioError::Call("Capture GetNextPacketSize", e))?
                > 0
            {
                let mut data: *mut u8 = std::ptr::null_mut();
                let (mut frames, mut flags, mut position) = (0u32, 0u32, 0u64);
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, Some(&mut position), None)
                    .map_err(|e| AudioError::Call("Capture GetBuffer", e))?;
                self.stereo.clear();
                if data.is_null() || flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                    self.stereo.resize(frames as usize * 2, 0.0);
                } else {
                    let bytes = frames as usize * self.layout.frame_bytes();
                    self.layout
                        .append_stereo(std::slice::from_raw_parts(data, bytes), &mut self.stereo);
                }
                self.capture
                    .ReleaseBuffer(frames)
                    .map_err(|e| AudioError::Call("Capture ReleaseBuffer", e))?;
                if frames == 0 {
                    break;
                }
                feed.push(&self.stereo);
                if overflow && position > self.next_position {
                    telemetry.add_dropped_capture_frames((position - self.next_position) as u32);
                }
                self.next_position = position + frames as u64;
            }
        }
        Ok(())
    }
}

impl Drop for LoopbackReader {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// The only audio thread of Tab 1: takes what was played into the cable, processes it, and keeps the
/// queue of the card filled. Returns when `stop` is set, or with the reason why it cannot go on.
fn run_audio_thread(
    cable_id: &str,
    headphone_id: &str,
    capture_rate: u32,
    control: &SharedDspControl,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<NegotiatedFormat, String>>,
) -> Result<(), String> {
    let _com = ComScope::new()?;
    let _priority = ProAudioGuard::acquire();
    let mut output = init_exclusive_render(&open_device_by_id(headphone_id)?, capture_rate)?;
    let format = output.format.clone();
    let (settings, mut version) = control.snapshot_blocking();
    let mut dsp =
        DspPipeline::try_new_fixed_latency(capture_rate, format.sample_rate, &settings)?;
    let mut feed = LoopbackFeed::new(capture_rate, format.sample_rate, &dsp);
    let mut reader = LoopbackReader::open(cable_id, capture_rate)?;
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    reader.start()?;
    output.start()?;
    let _ = ready.send(Ok(format));

    let mut bytes = Vec::new();
    let mut failed_looks = 0;
    while !stop.load(Ordering::Acquire) {
        thread::sleep(LOOK_INTERVAL);
        if let Some(settings) = control.snapshot_if_changed(&mut version) {
            dsp.apply_settings(&settings, false);
        }
        // Keep the card going even if nothing could be read.
        let read = reader.read_all(&mut feed, &control.telemetry);
        let played = fill_queue(&mut output, &mut feed, &mut dsp, &mut bytes, &control.telemetry);
        match read.and(played) {
            Ok(()) => failed_looks = 0,
            Err(e) => {
                failed_looks += 1;
                if e.is_fatal() || failed_looks >= MAX_FAILED_LOOKS {
                    eprintln!("PureAudio Tab 1 stopped: {e}");
                    return Err(e.advice().to_string());
                }
            }
        }
    }
    Ok(())
}

/// Hands everything that has arrived to the card, in small steps so it gets the first ones quickly.
fn fill_queue(
    output: &mut ExclusiveOutput,
    feed: &mut LoopbackFeed,
    dsp: &mut DspPipeline,
    bytes: &mut Vec<u8>,
    telemetry: &AudioTelemetry,
) -> Result<(), AudioError> {
    loop {
        let queued = output.queued()?;
        let more = feed.prepare(queued, dsp, telemetry);
        let (left, right) = feed.ready();
        let frames = left.len().min(output.room());
        bytes.resize(frames * output.frame_bytes(), 0);
        dsp.write_pcm_bytes(&left[..frames], &right[..frames], output.format.quant, bytes);
        output.write(bytes)?;
        feed.advance(frames);
        if !more {
            return Ok(());
        }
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
    fn capture_reads_every_sample_format() {
        let layout = |is_float, sample_bytes| SampleLayout {
            channels: 2,
            channel_mask: 0,
            sample_bytes,
            is_float,
        };
        let read = |layout: SampleLayout, packet: &[u8]| {
            let mut stereo = Vec::new();
            layout.append_stereo(packet, &mut stereo);
            stereo
        };
        let float = |values: [f32; 2]| values.map(f32::to_le_bytes).concat();

        assert_eq!(read(layout(true, 4), &float([0.5, -0.123_456_79])), [0.5, -0.123_456_79]);
        assert_eq!(read(layout(true, 4), &float([f32::NAN, f32::INFINITY])), [0.0, 0.0]);
        assert_eq!(read(layout(false, 2), &[0x00, 0x40, 0x00, 0x80]), [0.5, -1.0]);
        assert_eq!(read(layout(false, 3), &[0, 0, 0x40, 0xFF, 0xFF, 0xFF]), [0.5, -1.0 / 8_388_608.0]);
        assert_eq!(read(layout(false, 4), &[0, 0, 0, 0x40, 0, 0, 0, 0x80]), [0.5, -1.0]);

        let mono = SampleLayout { channels: 1, ..layout(false, 2) };
        assert_eq!(read(mono, &[0x00, 0x40, 0x00, 0xC0]), [0.5, 0.5, -0.5, -0.5]);
        let surround = SampleLayout { channels: 6, channel_mask: MASK_5_1, ..layout(true, 4) };
        let (l, r) = downmix_multichannel_frame(&[0.5, 0.25, 0.0, 0.0, 0.0, 0.0], MASK_5_1);
        assert_eq!(
            read(surround, &[0.5_f32, 0.25, 0.0, 0.0, 0.0, 0.0].map(f32::to_le_bytes).concat()),
            [l as f32, r as f32]
        );
    }

    #[test]
    fn capture_rejects_formats_it_cannot_read() {
        let read = |wf: &WAVEFORMATEXTENSIBLE| unsafe {
            SampleLayout::read_from(std::ptr::addr_of!(wf.Format), 48000)
        };
        let good = build_pcm_extensible(48000, 24, 24);
        let layout = read(&good).unwrap();
        assert_eq!((layout.channels, layout.frame_bytes(), layout.is_float), (2, 6, false));
        assert_eq!(read(&build_pcm_legacy16(48000)).unwrap().frame_bytes(), 4);

        assert!(read(&build_pcm_extensible(44100, 24, 24)).unwrap_err().contains("44100"));
        let mut bad = good;
        bad.Format.nChannels = 0;
        assert!(read(&bad).is_err());
        let mut bad = good;
        bad.Format.nBlockAlign = 8;
        assert!(read(&bad).is_err());
        let mut bad = good;
        bad.Format.wBitsPerSample = 8;
        assert!(read(&bad).is_err());
        let mut bad = good;
        bad.Format.wFormatTag = 0x55;
        assert!(read(&bad).is_err());
    }

    #[test]
    fn the_test_chime_does_not_click() {
        let (left, right) = chime(48000);
        assert_eq!((left.len(), right.len()), (60_000, 60_000));
        for side in [&left, &right] {
            let steepest = side.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max);
            let loudest = side.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
            assert!(loudest > 0.1 && loudest < 0.35, "loudest sample {loudest}");
            // 0.35 at 1318.5 Hz cannot change faster than this from one sample to the next.
            assert!(steepest < 0.05, "a step of {steepest}");
            assert!(side[0].abs() < 1e-9 && side[59_999].abs() < 1e-3);
        }
    }

    #[test]
    fn only_lost_devices_stop_tab1_at_once() {
        let call = |code| AudioError::Call("GetBuffer", windows::core::Error::from_hresult(code));
        assert!(AudioError::Frozen.is_fatal());
        assert!(call(AUDCLNT_E_DEVICE_INVALIDATED).is_fatal());
        assert!(!call(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED).is_fatal());
        assert!(call(AUDCLNT_E_DEVICE_INVALIDATED).advice().contains("ngắt kết nối"));
    }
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
