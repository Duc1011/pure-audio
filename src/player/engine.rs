use crate::audio::devices::{get_endpoint_volume, ComScope};
use crate::audio::wasapi_engine::{
    ensure_workers_idle, finish_worker, init_exclusive_render_exact, open_device_by_id_pub,
    retire_worker, NegotiatedFormat, ProAudioGuard,
};
use crate::dsp::spectrum::{SpectrumAnalyzer, SPECTRUM_BINS};
use crate::dsp::{DspPipeline, SharedDspControl};
use crate::player::decoder::{
    is_track_bit_perfect_eligible, pack_bit_perfect_pcm, sanitize_seek_target, TrackDecoder,
};
use crate::player::{DirectPlayMode, PlaybackStatus, PlayerSnapshot, TrackInfo};
use parking_lot::Mutex;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{IAudioClient, IAudioRenderClient};
use windows::Win32::System::Threading::WaitForSingleObject;

const MAX_CONSECUTIVE_WAIT_TIMEOUTS: u32 = 10;
const NO_GEN: u64 = u64::MAX;
const DRAIN_INITIAL_BLOCKS: u8 = 2;
const DRAIN_MAX_EXTRA_BLOCKS: u8 = 4;
const D1_VOLUME_ESCALATION_TOLERANCE: f32 = 0.005;

#[derive(Debug, Clone, PartialEq)]
pub struct D1VolumeConfirmation {
    pub device_id: String,
    pub observed_volume_scalar: Option<f32>,
    pub observed_unreadable: bool,
}

#[derive(Debug, Clone)]
pub struct D1SafetyPrompt {
    pub device_id: String,
    pub warning: String,
    pub confirmation: D1VolumeConfirmation,
}

#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    pub start_paused: bool,
    pub start_position_secs: f64,
    pub d1_confirmed_endpoint: Option<D1VolumeConfirmation>,
}

fn format_high_vol_warning(vol: f32) -> String {
    format!(
        "Âm lượng thiết bị đang ở {:.0}% — hãy giảm trên DAC/amp hoặc Windows mixer trước khi phát Bit-Perfect.",
        vol * 100.0
    )
}

fn format_unreadable_vol_warning(err: &str) -> String {
    format!(
        "Không đọc được âm lượng thiết bị ({err}) — hãy kiểm tra âm lượng trên DAC/amp hoặc Windows mixer trước khi phát Bit-Perfect."
    )
}

fn classify_d1_volume_safety(
    device_id: &str,
    current: Result<(f32, bool), String>,
) -> Option<D1SafetyPrompt> {
    match current {
        Ok((vol, mute)) => {
            if !vol.is_finite() || !(0.0..=1.0).contains(&vol) {
                return Some(D1SafetyPrompt {
                    device_id: device_id.to_string(),
                    warning: format_unreadable_vol_warning(&format!(
                        "giá trị âm lượng không hợp lệ: {vol}"
                    )),
                    confirmation: D1VolumeConfirmation {
                        device_id: device_id.to_string(),
                        observed_volume_scalar: None,
                        observed_unreadable: true,
                    },
                });
            }
            if vol >= 0.80 && !mute {
                Some(D1SafetyPrompt {
                    device_id: device_id.to_string(),
                    warning: format_high_vol_warning(vol),
                    confirmation: D1VolumeConfirmation {
                        device_id: device_id.to_string(),
                        observed_volume_scalar: Some(vol),
                        observed_unreadable: false,
                    },
                })
            } else {
                None
            }
        }
        Err(e) => Some(D1SafetyPrompt {
            device_id: device_id.to_string(),
            warning: format_unreadable_vol_warning(&e),
            confirmation: D1VolumeConfirmation {
                device_id: device_id.to_string(),
                observed_volume_scalar: None,
                observed_unreadable: true,
            },
        }),
    }
}

/// Probes Windows endpoint volume read-only for D1 Bit-Perfect safety confirmation.
/// Returns `Some(D1SafetyPrompt)` bound to `device_id` when volume >= 80% (unmuted) or unreadable.
/// Returns `None` only when readback confirms volume < 80% or muted.
pub fn probe_d1_volume_safety(device_id: &str) -> Option<D1SafetyPrompt> {
    classify_d1_volume_safety(device_id, get_endpoint_volume(device_id))
}

/// Thin compatibility wrapper returning only the warning text from `probe_d1_volume_safety`.
#[allow(dead_code)]
pub fn check_bit_perfect_volume_safety(device_id: &str) -> Option<String> {
    probe_d1_volume_safety(device_id).map(|p| p.warning)
}

/// Single shared rule determining whether a prior D1 confirmation covers a freshly observed prompt.
/// An unreadable confirmation does NOT cover a newly readable high volume (>= 80%).
pub fn d1_confirmation_covers_prompt(
    confirm: &D1VolumeConfirmation,
    prompt: &D1SafetyPrompt,
) -> bool {
    if confirm.device_id != prompt.confirmation.device_id {
        return false;
    }
    if prompt.confirmation.observed_unreadable {
        confirm.observed_unreadable
    } else if let Some(vol) = prompt.confirmation.observed_volume_scalar {
        confirm
            .observed_volume_scalar
            .is_some_and(|prev| vol <= prev + D1_VOLUME_ESCALATION_TOLERANCE)
    } else {
        false
    }
}

/// Validates endpoint-bound D1 volume safety confirmation against the freshly read endpoint state.
/// Never modifies hardware volume or mute.
pub fn validate_d1_volume_confirmation(
    device_id: &str,
    current: Result<(f32, bool), String>,
    confirm: Option<&D1VolumeConfirmation>,
) -> Result<Option<String>, String> {
    let Some(prompt) = classify_d1_volume_safety(device_id, current) else {
        return Ok(None);
    };

    match confirm {
        Some(c) if d1_confirmation_covers_prompt(c, &prompt) => Ok(Some(prompt.warning)),
        Some(c) if c.device_id != device_id => Err(
            "Từ chối phát D1 Bit-Perfect: xác nhận an toàn không khớp với thiết bị xuất hiện tại."
                .to_string(),
        ),
        Some(_) if prompt.confirmation.observed_unreadable => Err(
            "Từ chối phát D1 Bit-Perfect: trạng thái âm lượng thiết bị không còn đọc được sau khi xác nhận; cần xác nhận lại."
                .to_string(),
        ),
        Some(_) => {
            let vol = prompt
                .confirmation
                .observed_volume_scalar
                .unwrap_or(0.0);
            Err(format!(
                "Từ chối phát D1 Bit-Perfect: mức âm lượng mới đọc được ({:.0}%) cần xác nhận lại trước khi phát.",
                vol * 100.0
            ))
        }
        None => Err(format!(
            "Từ chối phát D1 Bit-Perfect: cần xác nhận an toàn âm lượng ({}).",
            prompt.warning
        )),
    }
}

fn format_rate_khz(rate: u32) -> String {
    if rate.is_multiple_of(1000) {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f32 / 1000.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrainState {
    active: bool,
    remaining_blocks: u8,
    extra_blocks: u8,
}

impl DrainState {
    fn inactive() -> Self {
        Self {
            active: false,
            remaining_blocks: 0,
            extra_blocks: 0,
        }
    }

    fn begin(&mut self) {
        self.active = true;
        self.remaining_blocks = DRAIN_INITIAL_BLOCKS;
        self.extra_blocks = 0;
    }

    fn reset(&mut self) {
        *self = Self::inactive();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Ready,
    Continue,
    FatalTimeout,
    FatalWaitError,
}

fn handle_wait_result(
    wait_code: u32,
    consecutive_timeouts: &mut u32,
    max_timeouts: u32,
) -> WaitOutcome {
    if wait_code == WAIT_OBJECT_0.0 {
        *consecutive_timeouts = 0;
        WaitOutcome::Ready
    } else if wait_code == WAIT_TIMEOUT.0 {
        // Pause and drain still submit silence to a running client. A missing
        // event means the device stalled even when no music is being rendered.
        *consecutive_timeouts = consecutive_timeouts.saturating_add(1);
        if *consecutive_timeouts >= max_timeouts {
            return WaitOutcome::FatalTimeout;
        }
        WaitOutcome::Continue
    } else {
        WaitOutcome::FatalWaitError
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DrainStep {
    KeepDraining,
    Finished,
    FatalPaddingError(String),
}

fn step_drain_after_release(
    drain: &mut DrainState,
    padding_res: Result<u32, String>,
) -> DrainStep {
    let padding = match padding_res {
        Ok(p) => p,
        Err(e) => {
            drain.reset();
            return DrainStep::FatalPaddingError(e);
        }
    };

    if drain.remaining_blocks > 0 {
        drain.remaining_blocks -= 1;
        if drain.remaining_blocks == 0 && padding == 0 {
            drain.reset();
            return DrainStep::Finished;
        }
        return DrainStep::KeepDraining;
    }

    drain.extra_blocks = drain.extra_blocks.saturating_add(1);
    if padding == 0 || drain.extra_blocks >= DRAIN_MAX_EXTRA_BLOCKS {
        drain.reset();
        DrainStep::Finished
    } else {
        DrainStep::KeepDraining
    }
}

fn store_eof_if_current(shared: &EngineShared, dec_gen: u64) {
    if shared.seek_gen.load(Ordering::Acquire) == dec_gen {
        shared.eof_gen.store(dec_gen, Ordering::Release);
    }
}

fn store_ended_if_current(shared: &EngineShared, ren_gen: u64) {
    if shared.seek_gen.load(Ordering::Acquire) == ren_gen {
        shared.ended_gen.store(ren_gen, Ordering::Release);
    }
}

fn compute_prebuffer_samples(rate: u32, block_samples: usize, rb_cap: usize) -> usize {
    let raw = (((rate as usize) * 2) / 25).max(block_samples * 2);
    let max_prebuffer = (rb_cap / 2).max(2) & !1;
    raw.min(max_prebuffer)
}

struct ExclusiveSessionGuard {
    client: Option<IAudioClient>,
    event: Option<windows::Win32::Foundation::HANDLE>,
    started: bool,
}

impl ExclusiveSessionGuard {
    fn new(client: IAudioClient, event: windows::Win32::Foundation::HANDLE) -> Self {
        Self {
            client: Some(client),
            event: Some(event),
            started: false,
        }
    }

    fn client(&self) -> &IAudioClient {
        self.client.as_ref().expect("exclusive client active")
    }

    fn event(&self) -> windows::Win32::Foundation::HANDLE {
        self.event.expect("exclusive event active")
    }

    fn mark_started(&mut self) {
        self.started = true;
    }
}

impl Drop for ExclusiveSessionGuard {
    fn drop(&mut self) {
        if self.started {
            if let Some(ref c) = self.client {
                unsafe {
                    let _ = c.Stop();
                }
            }
        }
        // Release IAudioClient before closing the event handle it references.
        self.client.take();
        if let Some(ev) = self.event.take() {
            unsafe {
                let _ = CloseHandle(ev);
            }
        }
    }
}

struct EngineShared {
    stop_flag: AtomicBool,
    paused: AtomicBool,
    eof_gen: AtomicU64,
    ended_gen: AtomicU64,
    bit_perfect_intact: AtomicBool,
    seek_gen: AtomicU64,
    seek_target_bits: AtomicU64,
    decoder_acked_gen: AtomicU64,
    render_flushed_gen: AtomicU64,
    origin_frames: AtomicU64,
    rendered_since_origin: AtomicU64,
    dsp_latency_frames: AtomicU64,
    dropped_events: std::sync::atomic::AtomicU32,
    last_error: Mutex<Option<String>>,
}

impl EngineShared {
    fn new(start_paused: bool, initial_secs: f64, initial_origin_frames: u64) -> Self {
        Self {
            stop_flag: AtomicBool::new(false),
            paused: AtomicBool::new(start_paused),
            eof_gen: AtomicU64::new(NO_GEN),
            ended_gen: AtomicU64::new(NO_GEN),
            bit_perfect_intact: AtomicBool::new(false),
            seek_gen: AtomicU64::new(0),
            seek_target_bits: AtomicU64::new(initial_secs.to_bits()),
            decoder_acked_gen: AtomicU64::new(0),
            render_flushed_gen: AtomicU64::new(0),
            origin_frames: AtomicU64::new(initial_origin_frames),
            rendered_since_origin: AtomicU64::new(0),
            dsp_latency_frames: AtomicU64::new(0),
            dropped_events: std::sync::atomic::AtomicU32::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn set_error(&self, msg: String) {
        let mut g = self.last_error.lock();
        if g.is_none() {
            *g = Some(msg);
        }
    }

    fn add_dropped_events(&self, count: u32) {
        if count > 0 {
            self.dropped_events.fetch_add(count, Ordering::Relaxed);
        }
    }

    fn invalidate_bit_perfect(&self) {
        self.bit_perfect_intact.store(false, Ordering::Release);
    }
}

enum DecoderRingProd {
    Int(ringbuf::HeapProd<i32>),
    Float(ringbuf::HeapProd<f64>),
}

enum RenderRingCons {
    Int(ringbuf::HeapCons<i32>),
    Float(ringbuf::HeapCons<f64>),
}

pub struct DirectPlayerEngine {
    shared: Arc<EngineShared>,
    dsp_control: Arc<SharedDspControl>,
    mode: DirectPlayMode,
    track: TrackInfo,
    negotiated_format: NegotiatedFormat,
    hw_vol_warning: Option<String>,
    decoder_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
}

impl DirectPlayerEngine {
    #[allow(dead_code)]
    pub fn start_track(
        device_id: &str,
        track_path: &Path,
        mode: DirectPlayMode,
        dsp_control: Arc<SharedDspControl>,
    ) -> Result<Self, String> {
        Self::start_track_with_options(
            device_id,
            track_path,
            mode,
            dsp_control,
            StartOptions::default(),
        )
    }

    pub fn start_track_with_options(
        device_id: &str,
        track_path: &Path,
        mode: DirectPlayMode,
        dsp_control: Arc<SharedDspControl>,
        options: StartOptions,
    ) -> Result<Self, String> {
        let _com = ComScope::new()?;

        ensure_workers_idle()?;
        // 1. Engine-side endpoint-bound D1 volume safety validation BEFORE opening WASAPI
        //    or spawning threads. Never modifies hardware volume or mute.
        let hw_vol_warning = if mode == DirectPlayMode::BitPerfect {
            validate_d1_volume_confirmation(
                device_id,
                get_endpoint_volume(device_id),
                options.d1_confirmed_endpoint.as_ref(),
            )?
        } else {
            None
        };

        // 2. Open and probe track decoder FIRST so errors fail cleanly before touching audio device.
        let mut decoder = TrackDecoder::open(track_path)?;
        let start_target =
            sanitize_seek_target(options.start_position_secs, decoder.info.duration_secs);
        let initial_secs = if start_target > 0.0 {
            let sought = decoder.seek(start_target)?;
            sanitize_seek_target(sought, decoder.info.duration_secs)
        } else {
            0.0
        };
        let track = decoder.info.clone();
        let pack_bits = decoder.pack_bits;
        let is_float_source = decoder.is_float_source;

        // 3. Configure Exclusive Mode parameters (single-init on render thread to avoid double-init DAC glitches).
        let allow_rate_fallback = mode == DirectPlayMode::DirectDsp;
        let min_valid_bits = match mode {
            DirectPlayMode::BitPerfect => pack_bits,
            DirectPlayMode::DirectDsp => 16,
        };

        dsp_control.telemetry.reset();

        // ~500ms ring buffer of interleaved stereo samples
        let rb_cap = ((track.sample_rate.max(48_000) as usize) * 2) / 2;
        let rb_cap = (rb_cap.max(32_768)) & !1;

        let (dec_prod, ren_cons) = match mode {
            DirectPlayMode::BitPerfect => {
                let rb = HeapRb::<i32>::new(rb_cap);
                let (p, c) = rb.split();
                (DecoderRingProd::Int(p), RenderRingCons::Int(c))
            }
            DirectPlayMode::DirectDsp => {
                let rb = HeapRb::<f64>::new(rb_cap);
                let (p, c) = rb.split();
                (DecoderRingProd::Float(p), RenderRingCons::Float(c))
            }
        };

        let initial_origin = (initial_secs * (track.sample_rate as f64)).round() as u64;
        let shared = Arc::new(EngineShared::new(
            options.start_paused,
            initial_secs,
            initial_origin,
        ));

        let (ren_ready_tx, ren_ready_rx) =
            std::sync::mpsc::channel::<Result<NegotiatedFormat, String>>();

        // 4. Spawn Render Thread (event-driven WASAPI Exclusive + MMCSS Pro Audio)
        let shared_ren = Arc::clone(&shared);
        let dsp_ren = Arc::clone(&dsp_control);
        let dev_id = device_id.to_string();
        let src_rate = track.sample_rate;
        let track_for_bp = track.clone();
        let ren_spawn = thread::Builder::new()
            .name("pureaudio-direct-render".into())
            .spawn(move || {
                let _com = match ComScope::new() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };
                let _mmcss = ProAudioGuard::acquire();

                let dev = match open_device_by_id_pub(&dev_id) {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };

                let (client, fmt, ev_opt) = match init_exclusive_render_exact(
                    &dev,
                    src_rate,
                    min_valid_bits,
                    allow_rate_fallback,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                };
                let Some(ev) = ev_opt else {
                    let _ = ren_ready_tx.send(Err("Missing exclusive event handle".to_string()));
                    return;
                };
                let mut session = ExclusiveSessionGuard::new(client, ev);

                if mode == DirectPlayMode::BitPerfect {
                    let mut probe_dst = [0u8; 8];
                    let probe_src = [0i32; 2];
                    if let Err(e) =
                        pack_bit_perfect_pcm(&probe_src, pack_bits, fmt.quant, &mut probe_dst)
                    {
                        let _ = ren_ready_tx.send(Err(e));
                        return;
                    }
                    let bp_ok = is_track_bit_perfect_eligible(
                        &track_for_bp,
                        is_float_source,
                        fmt.sample_rate,
                        fmt.valid_bits,
                        pack_bits,
                    );
                    shared_ren
                        .bit_perfect_intact
                        .store(bp_ok, Ordering::Release);
                } else {
                    shared_ren
                        .bit_perfect_intact
                        .store(false, Ordering::Release);
                }

                // Set initial origin frame count in output sample rate domain BEFORE client.Start().
                let origin_out = (initial_secs * (fmt.sample_rate as f64)).round() as u64;
                shared_ren.origin_frames.store(origin_out, Ordering::Release);
                shared_ren
                    .rendered_since_origin
                    .store(0, Ordering::Release);

                let render_client: IAudioRenderClient = match unsafe { session.client().GetService() } {
                    Ok(rc) => rc,
                    Err(e) => {
                        let _ = ren_ready_tx
                            .send(Err(format!("GetService(IAudioRenderClient) failed: {e}")));
                        return;
                    }
                };

                // For DirectDsp, construct the DSP pipeline BEFORE starting WASAPI Exclusive
                // so unsafe SRC ratios (e.g. crafted 1 Hz -> 48/192 kHz) fail cleanly before
                // allocating or starting hardware playback.
                let direct_dsp_state = if mode == DirectPlayMode::DirectDsp {
                    let (initial_settings, last_dsp_ver) = dsp_ren.snapshot_blocking();
                    match DspPipeline::try_new_fixed_latency(
                        src_rate,
                        fmt.sample_rate,
                        &initial_settings,
                    ) {
                        Ok(dsp) => Some((dsp, last_dsp_ver)),
                        Err(e) => {
                            let _ = ren_ready_tx.send(Err(e));
                            return;
                        }
                    }
                } else {
                    None
                };

                unsafe {
                    if let Ok(ptr) = render_client.GetBuffer(fmt.buffer_frames) {
                        let bytes = (fmt.buffer_frames as usize)
                            * 2
                            * ((fmt.bits_per_container / 8) as usize);
                        std::ptr::write_bytes(ptr, 0, bytes);
                        if let Err(e) = render_client.ReleaseBuffer(fmt.buffer_frames, 0) {
                            let _ = ren_ready_tx
                                .send(Err(format!("Initial ReleaseBuffer failed: {e}")));
                            return;
                        }
                    } else {
                        let _ = ren_ready_tx.send(Err("Initial GetBuffer failed".to_string()));
                        return;
                    }
                    if shared_ren.stop_flag.load(Ordering::Acquire) {
                        return;
                    }
                    if let Err(e) = session.client().Start() {
                        let _ = ren_ready_tx.send(Err(format!("Exclusive Start failed: {e}")));
                        return;
                    }
                }
                session.mark_started();

                let _ = ren_ready_tx.send(Ok(fmt.clone()));

                match ren_cons {
                    RenderRingCons::Int(cons) => {
                        run_bit_perfect_render_loop(
                            cons,
                            session.client(),
                            &render_client,
                            session.event(),
                            &fmt,
                            rb_cap,
                            pack_bits,
                            &shared_ren,
                            &dsp_ren,
                        );
                    }
                    RenderRingCons::Float(cons) => {
                        let (dsp, last_dsp_ver) = direct_dsp_state
                            .expect("DirectDsp pipeline must be initialized before start");
                        run_direct_dsp_render_loop(
                            cons,
                            session.client(),
                            &render_client,
                            session.event(),
                            src_rate,
                            &fmt,
                            rb_cap,
                            dsp,
                            last_dsp_ver,
                            &shared_ren,
                            &dsp_ren,
                        );
                    }
                }
                // `session` Drop stops the client, drops IAudioClient, and closes `ev`.
            });

        let render_thread = ren_spawn
            .map_err(|e| format!("Failed to spawn direct render thread: {e}"))?;

        let negotiated_format = match ren_ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(fmt)) => fmt,
            Ok(Err(e)) => {
                shared.stop_flag.store(true, Ordering::Release);
                retire_worker(render_thread);
                return Err(e);
            }
            Err(_) => {
                shared.stop_flag.store(true, Ordering::Release);
                retire_worker(render_thread);
                return Err("Timeout starting DirectPlayer WASAPI Exclusive thread".to_string());
            }
        };

        // 5. Spawn Decoder Thread
        let shared_dec = Arc::clone(&shared);
        let dec_spawn = thread::Builder::new()
            .name("pureaudio-direct-decoder".into())
            .spawn(move || {
                run_decoder_loop(decoder, dec_prod, &shared_dec);
            });

        let decoder_thread = match dec_spawn {
            Ok(h) => h,
            Err(e) => {
                shared.stop_flag.store(true, Ordering::Release);
                retire_worker(render_thread);
                return Err(format!("Failed to spawn decoder thread: {e}"));
            }
        };

        Ok(Self {
            shared,
            dsp_control,
            mode,
            track,
            negotiated_format,
            hw_vol_warning,
            decoder_thread: Some(decoder_thread),
            render_thread: Some(render_thread),
        })
    }

    #[allow(dead_code)]
    pub fn pause(&self) {
        self.shared.paused.store(true, Ordering::Release);
    }

    #[allow(dead_code)]
    pub fn resume(&self) {
        self.shared.paused.store(false, Ordering::Release);
    }

    pub fn toggle_pause(&self) {
        let was_paused = self.shared.paused.load(Ordering::Acquire);
        self.shared.paused.store(!was_paused, Ordering::Release);
    }

    pub fn seek(&self, target_secs: f64) {
        let clamped = sanitize_seek_target(target_secs, self.track.duration_secs);
        let target_frames = (clamped * (self.negotiated_format.sample_rate as f64)).round() as u64;
        self.shared
            .seek_target_bits
            .store(clamped.to_bits(), Ordering::Release);
        self.shared
            .origin_frames
            .store(target_frames, Ordering::Release);
        self.shared
            .rendered_since_origin
            .store(0, Ordering::Release);
        // Incrementing seek_gen atomically invalidates any older eof_gen / ended_gen.
        self.shared.seek_gen.fetch_add(1, Ordering::Release);
        if let Some(ref handle) = self.decoder_thread {
            handle.thread().unpark();
        }
    }

    pub fn stop(&mut self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.decoder_thread.take() {
            h.thread().unpark();
            finish_worker(h);
        }
        if let Some(h) = self.render_thread.take() {
            finish_worker(h);
        }
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        let cur_gen = self.shared.seek_gen.load(Ordering::Acquire);
        let status = if self.shared.stop_flag.load(Ordering::Acquire) {
            PlaybackStatus::Stopped
        } else if self.shared.ended_gen.load(Ordering::Acquire) == cur_gen {
            PlaybackStatus::Ended
        } else if self.shared.paused.load(Ordering::Acquire) {
            PlaybackStatus::Paused
        } else {
            PlaybackStatus::Playing
        };

        let out_rate = self.negotiated_format.sample_rate.max(1) as f64;
        let origin = self.shared.origin_frames.load(Ordering::Acquire);
        let rendered = self.shared.rendered_since_origin.load(Ordering::Acquire);
        let latency = self.shared.dsp_latency_frames.load(Ordering::Acquire);
        let eff_frames = origin.saturating_add(rendered.saturating_sub(latency));
        let pos = (eff_frames as f64) / out_rate;
        let position_secs = if self.track.duration_secs > 0.0 {
            pos.clamp(0.0, self.track.duration_secs)
        } else {
            pos.max(0.0)
        };

        let (_, _, _, _, underruns) = self.dsp_control.telemetry.snapshot();
        let (_, silence_frames, _) = self.dsp_control.telemetry.health_snapshot();
        let dropped_events = self.shared.dropped_events.load(Ordering::Relaxed);
        let error = self.shared.last_error.lock().clone();
        let is_bit_perfect_verified = self.mode == DirectPlayMode::BitPerfect
            && error.is_none()
            && self.shared.bit_perfect_intact.load(Ordering::Acquire);

        PlayerSnapshot {
            status,
            mode: self.mode,
            track: Some(self.track.clone()),
            position_secs,
            duration_secs: self.track.duration_secs,
            negotiated_rate: self.negotiated_format.sample_rate,
            negotiated_bits: self.negotiated_format.valid_bits,
            is_resampling: self.track.sample_rate != self.negotiated_format.sample_rate,
            is_bit_perfect_verified,
            error,
            hw_vol_warning: self.hw_vol_warning.clone(),
            underruns,
            dropped_events,
            silence_frames,
        }
    }

    pub fn signal_chain_summary(&self) -> String {
        let in_khz = format_rate_khz(self.track.sample_rate);
        let out_khz = format_rate_khz(self.negotiated_format.sample_rate);
        match self.mode {
            DirectPlayMode::BitPerfect => {
                let intact = self.shared.bit_perfect_intact.load(Ordering::Acquire)
                    && self.shared.last_error.lock().is_none();
                if intact {
                    format!(
                        "File {} {}-bit/{in_khz} -> Bit-Exact Stereo PCM -> Out {}-bit/{out_khz} Exclusive",
                        self.track.codec, self.track.bits_per_sample, self.negotiated_format.valid_bits
                    )
                } else {
                    format!(
                        "File {} {}-bit/{in_khz} -> PCM -> Out {}-bit/{out_khz} Exclusive (Not Bit-Perfect)",
                        self.track.codec, self.track.bits_per_sample, self.negotiated_format.valid_bits
                    )
                }
            }
            DirectPlayMode::DirectDsp => format!(
                "File {} {}-bit/{in_khz} -> DSP {out_khz} (f64) -> Out {}-bit/{out_khz} Exclusive",
                self.track.codec, self.track.bits_per_sample, self.negotiated_format.valid_bits
            ),
        }
    }
}

impl Drop for DirectPlayerEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn push_all_i32(
    prod: &mut ringbuf::HeapProd<i32>,
    data: &[i32],
    shared: &EngineShared,
    dec_gen: u64,
) -> bool {
    let mut offset = 0usize;
    while offset < data.len() {
        if shared.stop_flag.load(Ordering::Acquire)
            || shared.seek_gen.load(Ordering::Acquire) != dec_gen
        {
            return false;
        }
        let pushed = prod.push_slice(&data[offset..]);
        offset += pushed;
        if offset < data.len() {
            thread::park_timeout(Duration::from_millis(5));
        }
    }
    true
}

fn push_all_f64(
    prod: &mut ringbuf::HeapProd<f64>,
    data: &[f64],
    shared: &EngineShared,
    dec_gen: u64,
) -> bool {
    let mut offset = 0usize;
    while offset < data.len() {
        if shared.stop_flag.load(Ordering::Acquire)
            || shared.seek_gen.load(Ordering::Acquire) != dec_gen
        {
            return false;
        }
        let pushed = prod.push_slice(&data[offset..]);
        offset += pushed;
        if offset < data.len() {
            thread::park_timeout(Duration::from_millis(5));
        }
    }
    true
}

trait DecoderDriver {
    fn initial_decode_errors(&self) -> u32;
    fn current_decode_errors(&self) -> u32;
    fn had_non_stereo_frame(&self) -> bool;
    fn seek_to(&mut self, target_secs: f64) -> Result<(), String>;
    fn decode_and_push(&mut self, shared: &EngineShared, dec_gen: u64) -> Result<bool, String>;
}

struct TrackDecoderDriver {
    decoder: TrackDecoder,
    prod: DecoderRingProd,
    buf_i32: Vec<i32>,
    buf_l: Vec<f64>,
    buf_r: Vec<f64>,
    buf_f64_interleaved: Vec<f64>,
}

impl DecoderDriver for TrackDecoderDriver {
    fn initial_decode_errors(&self) -> u32 {
        self.decoder.decode_errors
    }

    fn current_decode_errors(&self) -> u32 {
        self.decoder.decode_errors
    }

    fn had_non_stereo_frame(&self) -> bool {
        self.decoder.had_non_stereo_frame
    }

    fn seek_to(&mut self, target_secs: f64) -> Result<(), String> {
        self.decoder.seek(target_secs).map(|_| ())
    }

    fn decode_and_push(&mut self, shared: &EngineShared, dec_gen: u64) -> Result<bool, String> {
        match &mut self.prod {
            DecoderRingProd::Int(p) => {
                let has_more = self.decoder.decode_next_i32(&mut self.buf_i32)?;
                if has_more {
                    let _ = push_all_i32(p, &self.buf_i32, shared, dec_gen);
                }
                Ok(has_more)
            }
            DecoderRingProd::Float(p) => {
                let has_more = self
                    .decoder
                    .decode_next_f64(&mut self.buf_l, &mut self.buf_r)?;
                if has_more {
                    self.buf_f64_interleaved.clear();
                    for (&l, &r) in self.buf_l.iter().zip(self.buf_r.iter()) {
                        self.buf_f64_interleaved.push(l);
                        self.buf_f64_interleaved.push(r);
                    }
                    let _ = push_all_f64(p, &self.buf_f64_interleaved, shared, dec_gen);
                }
                Ok(has_more)
            }
        }
    }
}

fn run_decoder_loop_with(driver: &mut impl DecoderDriver, shared: &EngineShared) {
    let mut dec_gen = 0u64;
    let mut last_decode_errors = driver.initial_decode_errors();
    let mut local_eof = false;

    while !shared.stop_flag.load(Ordering::Acquire) {
        let req_gen = shared.seek_gen.load(Ordering::Acquire);
        if req_gen != dec_gen {
            // Phase 1 of 2-phase seek handshake: perform seek WITHOUT pushing old-gen samples.
            let target = f64::from_bits(shared.seek_target_bits.load(Ordering::Acquire));
            if let Err(e) = driver.seek_to(target) {
                shared.invalidate_bit_perfect();
                shared.set_error(e);
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
            local_eof = false;
            dec_gen = req_gen;
            shared.decoder_acked_gen.store(dec_gen, Ordering::Release);

            while !shared.stop_flag.load(Ordering::Acquire)
                && shared.render_flushed_gen.load(Ordering::Acquire) < dec_gen
            {
                if shared.seek_gen.load(Ordering::Acquire) != dec_gen {
                    break;
                }
                thread::park_timeout(Duration::from_millis(2));
            }
            continue;
        }

        if local_eof {
            thread::park_timeout(Duration::from_millis(20));
            continue;
        }

        match driver.decode_and_push(shared, dec_gen) {
            Ok(true) => {
                if driver.had_non_stereo_frame() {
                    shared.invalidate_bit_perfect();
                }
                let errs = driver.current_decode_errors();
                if errs > last_decode_errors {
                    let delta = errs - last_decode_errors;
                    last_decode_errors = errs;
                    shared.add_dropped_events(delta);
                    shared.invalidate_bit_perfect();
                    shared.set_error(format!(
                        "Lỗi giải mã khung âm thanh ({} lỗi)",
                        last_decode_errors
                    ));
                }
            }
            Ok(false) => {
                if driver.had_non_stereo_frame() {
                    shared.invalidate_bit_perfect();
                }
                let errs = driver.current_decode_errors();
                if errs > last_decode_errors {
                    let delta = errs - last_decode_errors;
                    last_decode_errors = errs;
                    shared.add_dropped_events(delta);
                    shared.invalidate_bit_perfect();
                    shared.set_error(format!(
                        "Lỗi giải mã khung âm thanh ({} lỗi)",
                        last_decode_errors
                    ));
                }
                local_eof = true;
                store_eof_if_current(shared, dec_gen);
            }
            Err(e) => {
                // Fatal decoder error: immediately stop engine to release WASAPI Exclusive
                // without marking eof_gen or ended_gen.
                shared.invalidate_bit_perfect();
                shared.set_error(e);
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
        }
    }
}

fn run_decoder_loop(decoder: TrackDecoder, prod: DecoderRingProd, shared: &EngineShared) {
    let mut driver = TrackDecoderDriver {
        decoder,
        prod,
        buf_i32: Vec::with_capacity(16_384),
        buf_l: Vec::with_capacity(8_192),
        buf_r: Vec::with_capacity(8_192),
        buf_f64_interleaved: Vec::with_capacity(16_384),
    };
    run_decoder_loop_with(&mut driver, shared);
}

#[allow(clippy::too_many_arguments)]
fn run_bit_perfect_render_loop(
    mut cons: ringbuf::HeapCons<i32>,
    client: &IAudioClient,
    render_client: &IAudioRenderClient,
    ev: windows::Win32::Foundation::HANDLE,
    fmt: &NegotiatedFormat,
    rb_cap: usize,
    pack_bits: u16,
    shared: &EngineShared,
    dsp_ctrl: &SharedDspControl,
) {
    let block_frames = fmt.buffer_frames as usize;
    let block_samples = block_frames * 2;
    let bytes_per_frame = 2 * ((fmt.bits_per_container / 8) as usize);
    let prebuffer_samples = compute_prebuffer_samples(fmt.sample_rate, block_samples, rb_cap);

    let inv_scale = match pack_bits {
        16 => 1.0_f64 / 32_768.0,
        24 => 1.0_f64 / 8_388_608.0,
        _ => 1.0_f64 / 2_147_483_648.0,
    };

    // Pre-allocate ALL scratch buffers before entering the real-time render loop (zero allocs).
    let mut in_i32 = vec![0i32; block_samples];
    let mut tel_l = vec![0.0_f64; block_frames];
    let mut tel_r = vec![0.0_f64; block_frames];
    let mut spectrum = SpectrumAnalyzer::new(fmt.sample_rate as f64);
    let mut spectrum_bins = [0.0_f32; SPECTRUM_BINS];

    let mut ren_gen = 0u64;
    let mut primed = false;
    let mut drain = DrainState::inactive();
    let mut consecutive_timeouts = 0u32;

    while !shared.stop_flag.load(Ordering::Acquire) {
        let wait = unsafe { WaitForSingleObject(ev, 200) };
        if shared.stop_flag.load(Ordering::Acquire) {
            break;
        }
        match handle_wait_result(
            wait.0,
            &mut consecutive_timeouts,
            MAX_CONSECUTIVE_WAIT_TIMEOUTS,
        ) {
            WaitOutcome::Ready => {}
            WaitOutcome::Continue => continue,
            WaitOutcome::FatalTimeout => {
                shared.set_error(
                    "Lỗi thiết bị xuất WASAPI Exclusive: hết thời gian chờ tín hiệu (timeout)."
                        .to_string(),
                );
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
            WaitOutcome::FatalWaitError => {
                shared.set_error(format!(
                    "Lỗi thiết bị xuất WASAPI Exclusive: WaitForSingleObject trả về 0x{:08X}",
                    wait.0
                ));
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
        }

        // Phase 2 of 2-phase seek handshake: wait for decoder ack BEFORE clearing ringbuf.
        let req_gen = shared.seek_gen.load(Ordering::Acquire);
        let mut seeking_wait = false;
        if req_gen != ren_gen {
            if shared.decoder_acked_gen.load(Ordering::Acquire) >= req_gen {
                cons.clear();
                primed = false;
                drain.reset();
                shared
                    .rendered_since_origin
                    .store(0, Ordering::Release);
                ren_gen = req_gen;
                shared.render_flushed_gen.store(ren_gen, Ordering::Release);
            } else {
                seeking_wait = true;
            }
        }

        let paused = shared.paused.load(Ordering::Acquire);
        let ended = shared.ended_gen.load(Ordering::Acquire) == ren_gen;
        let eof = shared.eof_gen.load(Ordering::Acquire) == ren_gen;

        let ptr = match unsafe { render_client.GetBuffer(fmt.buffer_frames) } {
            Ok(p) => p,
            Err(e) => {
                shared.set_error(format!(
                    "Lỗi thiết bị xuất WASAPI Exclusive: GetBuffer thất bại ({e})"
                ));
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
        };
        let dst_bytes =
            unsafe { std::slice::from_raw_parts_mut(ptr, block_frames * bytes_per_frame) };

        let mut entered_draining_now = false;

        if seeking_wait || paused || ended || drain.active {
            dst_bytes.fill(0);
            dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
        } else {
            if !primed && (cons.occupied_len() >= prebuffer_samples || eof) {
                primed = true;
            }

            let avail = cons.occupied_len();
            if primed && (avail >= block_samples || (eof && avail >= 2)) {
                let take = avail.min(block_samples) & !1;
                if take < block_samples {
                    in_i32.fill(0);
                }
                let popped = cons.pop_slice(&mut in_i32[..take]);
                let popped_frames = popped / 2;

                // Bit-exact integer pack directly into WASAPI Exclusive buffer!
                if let Err(e) = pack_bit_perfect_pcm(&in_i32, pack_bits, fmt.quant, dst_bytes) {
                    shared.add_dropped_events(1);
                    shared.invalidate_bit_perfect();
                    shared.set_error(e);
                    dst_bytes.fill(0);
                    dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
                } else {
                    // Read-only telemetry (VU + FFT spectrum) — output bytes are NEVER touched!
                    let mut peak_l = 0.0_f64;
                    let mut peak_r = 0.0_f64;
                    let mut sum_sq_l = 0.0_f64;
                    let mut sum_sq_r = 0.0_f64;
                    for i in 0..block_frames {
                        let l = (in_i32[i * 2] as f64) * inv_scale;
                        let r = (in_i32[i * 2 + 1] as f64) * inv_scale;
                        tel_l[i] = l;
                        tel_r[i] = r;
                        peak_l = peak_l.max(l.abs());
                        peak_r = peak_r.max(r.abs());
                        sum_sq_l += l * l;
                        sum_sq_r += r * r;
                    }
                    let inv_n = 1.0 / (block_frames.max(1) as f64);
                    dsp_ctrl.telemetry.update(
                        peak_l as f32,
                        peak_r as f32,
                        (sum_sq_l * inv_n).sqrt() as f32,
                        (sum_sq_r * inv_n).sqrt() as f32,
                    );
                    if spectrum.push_stereo(&tel_l, &tel_r, &mut spectrum_bins) {
                        dsp_ctrl.telemetry.update_spectrum(&spectrum_bins);
                    }
                }

                shared
                    .rendered_since_origin
                    .fetch_add(popped_frames as u64, Ordering::Relaxed);

                if eof && cons.occupied_len() < 2 {
                    entered_draining_now = true;
                }
            } else if eof && avail < 2 {
                dst_bytes.fill(0);
                dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
                entered_draining_now = true;
            } else {
                if primed {
                    shared.invalidate_bit_perfect();
                    dsp_ctrl.telemetry.inc_xrun();
                    dsp_ctrl
                        .telemetry
                        .add_inserted_silence_frames(block_frames as u32);
                }
                dst_bytes.fill(0);
                dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
            }
        }

        if let Err(e) = unsafe { render_client.ReleaseBuffer(fmt.buffer_frames, 0) } {
            shared.set_error(format!(
                "Lỗi thiết bị xuất WASAPI Exclusive: ReleaseBuffer thất bại ({e})"
            ));
            shared.stop_flag.store(true, Ordering::Release);
            break;
        }

        // Only advance drain/ended AFTER ReleaseBuffer succeeds so the final block plays cleanly.
        if entered_draining_now {
            drain.begin();
        } else if drain.active && !seeking_wait && !paused && !ended {
            let pad_res = unsafe { client.GetCurrentPadding() }
                .map_err(|e| format!("GetCurrentPadding thất bại ({e})"));
            match step_drain_after_release(&mut drain, pad_res) {
                DrainStep::KeepDraining => {}
                DrainStep::Finished => {
                    store_ended_if_current(shared, ren_gen);
                }
                DrainStep::FatalPaddingError(e) => {
                    shared.set_error(format!("Lỗi thiết bị xuất WASAPI Exclusive: {e}"));
                    shared.stop_flag.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_direct_dsp_render_loop(
    mut cons: ringbuf::HeapCons<f64>,
    client: &IAudioClient,
    render_client: &IAudioRenderClient,
    ev: windows::Win32::Foundation::HANDLE,
    src_rate: u32,
    fmt: &NegotiatedFormat,
    rb_cap: usize,
    mut dsp: DspPipeline,
    mut last_dsp_ver: u64,
    shared: &EngineShared,
    dsp_ctrl: &SharedDspControl,
) {
    let block_frames = fmt.buffer_frames as usize;
    let bytes_per_frame = 2 * ((fmt.bits_per_container / 8) as usize);
    let ratio = (src_rate as f64) / (fmt.sample_rate as f64);
    let max_prebuffer = (rb_cap / 2).max(2) & !1;
    let resamp_chunk_samples = dsp.resampler_input_frames_needed().saturating_mul(2);
    let prebuffer_samples = compute_prebuffer_samples(src_rate, block_frames * 2, rb_cap)
        .max(resamp_chunk_samples)
        .min(max_prebuffer);

    let mut last_resampler_errors = dsp.resampler_error_count();
    shared
        .dsp_latency_frames
        .store(dsp.latency_samples() as u64, Ordering::Release);

    // Pre-allocate scratch buffers so steady-state processing performs zero heap allocations.
    let mut in_scratch = vec![0.0_f64; block_frames * 8 + 1024];
    let mut in_l_scratch = vec![0.0_f64; block_frames * 4 + 512];
    let mut in_r_scratch = vec![0.0_f64; block_frames * 4 + 512];
    let mut out_q_l: Vec<f64> = Vec::with_capacity(block_frames * 8 + 16_384);
    let mut out_q_r: Vec<f64> = Vec::with_capacity(block_frames * 8 + 16_384);
    let mut tail_pad_l = vec![0.0_f64; block_frames];
    let mut tail_pad_r = vec![0.0_f64; block_frames];

    let mut ren_gen = 0u64;
    let mut primed = false;
    let mut tail_flushed = false;
    let mut drain = DrainState::inactive();
    let mut consecutive_timeouts = 0u32;

    while !shared.stop_flag.load(Ordering::Acquire) {
        let wait = unsafe { WaitForSingleObject(ev, 200) };
        if shared.stop_flag.load(Ordering::Acquire) {
            break;
        }
        match handle_wait_result(
            wait.0,
            &mut consecutive_timeouts,
            MAX_CONSECUTIVE_WAIT_TIMEOUTS,
        ) {
            WaitOutcome::Ready => {}
            WaitOutcome::Continue => continue,
            WaitOutcome::FatalTimeout => {
                shared.set_error(
                    "Lỗi thiết bị xuất WASAPI Exclusive: hết thời gian chờ tín hiệu (timeout)."
                        .to_string(),
                );
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
            WaitOutcome::FatalWaitError => {
                shared.set_error(format!(
                    "Lỗi thiết bị xuất WASAPI Exclusive: WaitForSingleObject trả về 0x{:08X}",
                    wait.0
                ));
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
        }

        // Phase 2 of 2-phase seek handshake: wait for decoder ack BEFORE clearing ringbuf & resetting DSP.
        let req_gen = shared.seek_gen.load(Ordering::Acquire);
        let mut seeking_wait = false;
        if req_gen != ren_gen {
            if shared.decoder_acked_gen.load(Ordering::Acquire) >= req_gen {
                cons.clear();
                out_q_l.clear();
                out_q_r.clear();
                dsp.reset_state();
                primed = false;
                tail_flushed = false;
                drain.reset();
                shared
                    .rendered_since_origin
                    .store(0, Ordering::Release);
                ren_gen = req_gen;
                shared.render_flushed_gen.store(ren_gen, Ordering::Release);
            } else {
                seeking_wait = true;
            }
        }

        if let Some(cfg) = dsp_ctrl.snapshot_if_changed(&mut last_dsp_ver) {
            dsp.apply_settings(&cfg, false);
        }

        let paused = shared.paused.load(Ordering::Acquire);
        let ended = shared.ended_gen.load(Ordering::Acquire) == ren_gen;
        let eof = shared.eof_gen.load(Ordering::Acquire) == ren_gen;

        let ptr = match unsafe { render_client.GetBuffer(fmt.buffer_frames) } {
            Ok(p) => p,
            Err(e) => {
                shared.set_error(format!(
                    "Lỗi thiết bị xuất WASAPI Exclusive: GetBuffer thất bại ({e})"
                ));
                shared.stop_flag.store(true, Ordering::Release);
                break;
            }
        };
        let dst_bytes =
            unsafe { std::slice::from_raw_parts_mut(ptr, block_frames * bytes_per_frame) };

        let mut entered_draining_now = false;

        if seeking_wait || paused || ended || drain.active {
            dst_bytes.fill(0);
            dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
        } else {
            if !primed && (cons.occupied_len() >= prebuffer_samples || eof) {
                primed = true;
            }

            if primed {
                let mut guard_iters = 0;
                while out_q_l.len() < block_frames && guard_iters < 16 {
                    guard_iters += 1;
                    let avail = cons.occupied_len();
                    if avail < 2 {
                        break;
                    }
                    let deficit_out = block_frames - out_q_l.len();
                    let max_in_frames = (in_scratch.len() / 2).min(in_l_scratch.len());
                    let need_in_frames = crate::dsp::compute_pull_frames(
                        deficit_out,
                        ratio,
                        dsp.resampler_input_frames_needed(),
                        max_in_frames,
                    );
                    let want_samples = need_in_frames * 2;
                    let take = avail.min(want_samples) & !1;
                    if take == 0 {
                        break;
                    }
                    let popped = cons.pop_slice(&mut in_scratch[..take]);
                    let popped_frames = popped / 2;
                    for i in 0..popped_frames {
                        in_l_scratch[i] = in_scratch[i * 2];
                        in_r_scratch[i] = in_scratch[i * 2 + 1];
                    }
                    let (pl, pr) = dsp.process_frames_f64(
                        &in_l_scratch[..popped_frames],
                        &in_r_scratch[..popped_frames],
                        &dsp_ctrl.telemetry,
                    );
                    out_q_l.extend_from_slice(pl);
                    out_q_r.extend_from_slice(pr);
                    let cur_re = dsp.resampler_error_count();
                    if cur_re > last_resampler_errors {
                        shared.add_dropped_events((cur_re - last_resampler_errors) as u32);
                        last_resampler_errors = cur_re;
                    }
                }

                if eof && cons.occupied_len() < 2 && out_q_l.len() < block_frames && !tail_flushed {
                    let (tl, tr) = dsp.flush_tail(&dsp_ctrl.telemetry);
                    out_q_l.extend_from_slice(tl);
                    out_q_r.extend_from_slice(tr);
                    let cur_re = dsp.resampler_error_count();
                    if cur_re > last_resampler_errors {
                        shared.add_dropped_events((cur_re - last_resampler_errors) as u32);
                        last_resampler_errors = cur_re;
                    }
                    tail_flushed = true;
                }
            }

            if out_q_l.len() >= block_frames {
                dsp.write_pcm_bytes(
                    &out_q_l[..block_frames],
                    &out_q_r[..block_frames],
                    fmt.quant,
                    dst_bytes,
                );
                out_q_l.drain(..block_frames);
                out_q_r.drain(..block_frames);
                shared
                    .rendered_since_origin
                    .fetch_add(block_frames as u64, Ordering::Relaxed);
                if eof && tail_flushed && out_q_l.is_empty() {
                    entered_draining_now = true;
                }
            } else if eof && tail_flushed && !out_q_l.is_empty() {
                let n = out_q_l.len();
                tail_pad_l.fill(0.0);
                tail_pad_r.fill(0.0);
                tail_pad_l[..n].copy_from_slice(&out_q_l[..n]);
                tail_pad_r[..n].copy_from_slice(&out_q_r[..n]);
                out_q_l.clear();
                out_q_r.clear();
                dsp.write_pcm_bytes(&tail_pad_l, &tail_pad_r, fmt.quant, dst_bytes);
                shared
                    .rendered_since_origin
                    .fetch_add(n as u64, Ordering::Relaxed);
                entered_draining_now = true;
            } else if eof && tail_flushed && out_q_l.is_empty() {
                dst_bytes.fill(0);
                dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
                entered_draining_now = true;
            } else {
                if primed {
                    dsp_ctrl.telemetry.inc_xrun();
                    dsp_ctrl
                        .telemetry
                        .add_inserted_silence_frames(block_frames as u32);
                }
                dst_bytes.fill(0);
                dsp_ctrl.telemetry.update(0.0, 0.0, 0.0, 0.0);
            }
        }

        if let Err(e) = unsafe { render_client.ReleaseBuffer(fmt.buffer_frames, 0) } {
            shared.set_error(format!(
                "Lỗi thiết bị xuất WASAPI Exclusive: ReleaseBuffer thất bại ({e})"
            ));
            shared.stop_flag.store(true, Ordering::Release);
            break;
        }

        // Only advance drain/ended AFTER ReleaseBuffer succeeds so the final block plays cleanly.
        if entered_draining_now {
            drain.begin();
        } else if drain.active && !seeking_wait && !paused && !ended {
            let pad_res = unsafe { client.GetCurrentPadding() }
                .map_err(|e| format!("GetCurrentPadding thất bại ({e})"));
            match step_drain_after_release(&mut drain, pad_res) {
                DrainStep::KeepDraining => {}
                DrainStep::Finished => {
                    store_ended_if_current(shared, ren_gen);
                }
                DrainStep::FatalPaddingError(e) => {
                    shared.set_error(format!("Lỗi thiết bị xuất WASAPI Exclusive: {e}"));
                    shared.stop_flag.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn conf(device_id: &str, vol: Option<f32>, unreadable: bool) -> D1VolumeConfirmation {
        D1VolumeConfirmation {
            device_id: device_id.to_string(),
            observed_volume_scalar: vol,
            observed_unreadable: unreadable,
        }
    }

    #[test]
    fn test_d1_volume_confirmation_endpoint_binding_and_escalation() {
        let check_both = |dev: &str, cur: Result<(f32, bool), String>, c: Option<&D1VolumeConfirmation>| {
            let res = validate_d1_volume_confirmation(dev, cur.clone(), c);
            let prompt = classify_d1_volume_safety(dev, cur);
            match (&prompt, c) {
                (None, _) => assert_eq!(res.as_ref().ok().and_then(|o| o.as_ref()), None),
                (Some(p), Some(cf)) => {
                    assert_eq!(res.is_ok(), d1_confirmation_covers_prompt(cf, p));
                }
                (Some(_), None) => assert!(res.is_err()),
            }
            res
        };

        // Safe states (<80% or muted) pass without confirmation.
        assert_eq!(check_both("dev-a", Ok((0.79, false)), None).unwrap(), None);
        assert_eq!(check_both("dev-a", Ok((1.0, true)), None).unwrap(), None);

        // Unsafe state without confirmation is rejected.
        assert!(check_both("dev-a", Ok((0.81, false)), None).is_err());
        assert!(check_both("dev-a", Err("com err".into()), None).is_err());

        // A 81% -> B 100% (endpoint mismatch) rejected.
        let c_a_81 = conf("dev-a", Some(0.81), false);
        assert!(check_both("dev-b", Ok((1.0, false)), Some(&c_a_81)).is_err());

        // A 81% -> A 100% (volume escalated) rejected.
        assert!(check_both("dev-a", Ok((1.0, false)), Some(&c_a_81)).is_err());

        // A 81% -> Err (became unreadable) rejected.
        assert!(check_both("dev-a", Err("unreadable".into()), Some(&c_a_81)).is_err());

        // A 81% -> A 81% (and tiny 0.004 rounding drift within 0.005) allowed.
        assert!(check_both("dev-a", Ok((0.81, false)), Some(&c_a_81))
            .unwrap()
            .is_some());
        assert!(check_both("dev-a", Ok((0.814, false)), Some(&c_a_81))
            .unwrap()
            .is_some());

        // Unreadable confirmation on same endpoint accepted ONLY when still unreadable.
        let c_a_unreadable = conf("dev-a", None, true);
        assert!(
            check_both("dev-a", Err("still unreadable".into()), Some(&c_a_unreadable))
                .unwrap()
                .is_some()
        );
        // Unreadable confirmation followed by newly readable high volume (e.g. 100%) MUST require re-confirm.
        let err_newly_readable = check_both("dev-a", Ok((1.0, false)), Some(&c_a_unreadable));
        assert!(err_newly_readable.is_err());
        assert!(err_newly_readable.unwrap_err().contains("100%"));
        // Unreadable confirmation on different endpoint rejected.
        assert!(check_both("dev-b", Err("still unreadable".into()), Some(&c_a_unreadable)).is_err());
    }

    #[test]
    fn test_seek_eof_generation_interleaving_with_barrier() {
        let shared = Arc::new(EngineShared::new(false, 0.0, 0));
        let barrier_checked = Arc::new(Barrier::new(2));
        let barrier_seeked = Arc::new(Barrier::new(2));

        let shared_dec = Arc::clone(&shared);
        let b_checked = Arc::clone(&barrier_checked);
        let b_seeked = Arc::clone(&barrier_seeked);

        let dec_gen = 0u64;
        let dec_thread = thread::spawn(move || {
            // Simulate decoder checking seek_gen == dec_gen right before a concurrent seek().
            assert_eq!(shared_dec.seek_gen.load(Ordering::Acquire), dec_gen);
            b_checked.wait();
            // Wait until seek() advances seek_gen to 1.
            b_seeked.wait();
            // Now attempt to publish EOF for old dec_gen (0).
            store_eof_if_current(&shared_dec, dec_gen);
        });

        barrier_checked.wait();
        // Concurrent seek advances generation to 1.
        shared.seek_gen.store(1, Ordering::Release);
        barrier_seeked.wait();
        dec_thread.join().unwrap();

        // Stale EOF from gen 0 must NEVER mark gen 1 as EOF or Ended!
        assert_eq!(shared.eof_gen.load(Ordering::Acquire), NO_GEN);
        assert_eq!(shared.ended_gen.load(Ordering::Acquire), NO_GEN);

        // Even if render tried to store ended for stale gen 0, seek_gen == 1 blocks it.
        store_ended_if_current(&shared, 0);
        assert_eq!(shared.ended_gen.load(Ordering::Acquire), NO_GEN);

        // For current gen 1, EOF and Ended store cleanly.
        store_eof_if_current(&shared, 1);
        store_ended_if_current(&shared, 1);
        assert_eq!(shared.eof_gen.load(Ordering::Acquire), 1);
        assert_eq!(shared.ended_gen.load(Ordering::Acquire), 1);
    }

    #[test]
    fn running_client_times_out_only_on_consecutive_missed_events() {
        let mut missed = 0;
        let mut wait = |code| handle_wait_result(code, &mut missed, 2);
        assert_eq!(wait(WAIT_TIMEOUT.0), WaitOutcome::Continue);
        assert_eq!(wait(WAIT_OBJECT_0.0), WaitOutcome::Ready);
        assert_eq!(wait(WAIT_TIMEOUT.0), WaitOutcome::Continue);
        assert_eq!(wait(WAIT_TIMEOUT.0), WaitOutcome::FatalTimeout);
    }

    #[test]
    fn test_drain_timeout_and_padding_error_handling() {
        let mut drain = DrainState::inactive();
        drain.begin();

        // Timeouts also count during draining.
        let mut timeouts = 0u32;
        for _ in 0..(MAX_CONSECUTIVE_WAIT_TIMEOUTS - 1) {
            assert_eq!(
                handle_wait_result(
                    WAIT_TIMEOUT.0,
                    &mut timeouts,
                    MAX_CONSECUTIVE_WAIT_TIMEOUTS
                ),
                WaitOutcome::Continue
            );
        }
        assert_eq!(
            handle_wait_result(
                WAIT_TIMEOUT.0,
                &mut timeouts,
                MAX_CONSECUTIVE_WAIT_TIMEOUTS
            ),
            WaitOutcome::FatalTimeout
        );

        // GetCurrentPadding error must abort without finishing drain cleanly.
        let mut drain_err = DrainState::inactive();
        drain_err.begin();
        assert_eq!(
            step_drain_after_release(&mut drain_err, Err("device invalidated".into())),
            DrainStep::FatalPaddingError("device invalidated".into())
        );
        assert!(!drain_err.active);

        // Normal drain: finishes only after DRAIN_INITIAL_BLOCKS == 0 and padding == 0.
        let mut drain_ok = DrainState::inactive();
        drain_ok.begin();
        assert_eq!(
            step_drain_after_release(&mut drain_ok, Ok(0)),
            DrainStep::KeepDraining
        );
        assert_eq!(
            step_drain_after_release(&mut drain_ok, Ok(0)),
            DrainStep::Finished
        );

        // Non-zero padding delays completion up to DRAIN_MAX_EXTRA_BLOCKS.
        let mut drain_slow = DrainState::inactive();
        drain_slow.begin();
        assert_eq!(
            step_drain_after_release(&mut drain_slow, Ok(128)),
            DrainStep::KeepDraining
        );
        assert_eq!(
            step_drain_after_release(&mut drain_slow, Ok(128)),
            DrainStep::KeepDraining
        );
        for _ in 0..(DRAIN_MAX_EXTRA_BLOCKS - 1) {
            assert_eq!(
                step_drain_after_release(&mut drain_slow, Ok(64)),
                DrainStep::KeepDraining
            );
        }
        assert_eq!(
            step_drain_after_release(&mut drain_slow, Ok(64)),
            DrainStep::Finished
        );
    }

    struct FailingDecoderDriver;

    impl DecoderDriver for FailingDecoderDriver {
        fn initial_decode_errors(&self) -> u32 {
            0
        }

        fn current_decode_errors(&self) -> u32 {
            0
        }

        fn had_non_stereo_frame(&self) -> bool {
            false
        }

        fn seek_to(&mut self, _target_secs: f64) -> Result<(), String> {
            Ok(())
        }

        fn decode_and_push(
            &mut self,
            _shared: &EngineShared,
            _dec_gen: u64,
        ) -> Result<bool, String> {
            Err("fatal corrupt stream".to_string())
        }
    }

    #[test]
    fn test_fatal_decoder_error_stops_engine_without_ended() {
        let shared = EngineShared::new(false, 0.0, 0);
        shared.bit_perfect_intact.store(true, Ordering::Release);
        let mut driver = FailingDecoderDriver;

        run_decoder_loop_with(&mut driver, &shared);

        assert!(shared.stop_flag.load(Ordering::Acquire));
        assert!(!shared.bit_perfect_intact.load(Ordering::Acquire));
        assert_eq!(
            shared.last_error.lock().as_deref(),
            Some("fatal corrupt stream")
        );
        assert_eq!(shared.eof_gen.load(Ordering::Acquire), NO_GEN);
        assert_eq!(shared.ended_gen.load(Ordering::Acquire), NO_GEN);
    }

    #[test]
    fn test_d1_volume_safety_fails_closed_on_nan_and_out_of_range() {
        for &bad_vol in &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.05] {
            let prompt = classify_d1_volume_safety("dev-x", Ok((bad_vol, false)))
                .expect("non-finite/out-of-range volume must fail closed");
            assert!(prompt.confirmation.observed_unreadable);
            assert!(prompt.confirmation.observed_volume_scalar.is_none());
            assert!(validate_d1_volume_confirmation("dev-x", Ok((bad_vol, false)), None).is_err());
        }
        // Even with mute=true, NaN must still fail closed.
        let nan_muted = classify_d1_volume_safety("dev-x", Ok((f32::NAN, true)))
            .expect("NaN volume with mute must still fail closed");
        assert!(nan_muted.confirmation.observed_unreadable);
    }

    #[test]
    fn test_prebuffer_samples_clamped_to_ring_capacity() {
        assert_eq!(compute_prebuffer_samples(48_000, 40_000, 48_000), 24_000);
        assert_eq!(compute_prebuffer_samples(48_000, 1_920, 48_000), 3_840);
        assert_eq!(compute_prebuffer_samples(192_000, 7_680, 192_000), 15_360);
        assert_eq!(compute_prebuffer_samples(48_000, 100, 10), 4);
    }

    #[test]
    fn test_truncated_flac_aborts_decoder_loop_and_blocks_auto_advance() {
        let dir = std::env::temp_dir().join(format!(
            "pure_audio_engine_flac_eof_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let full_path = dir.join("full.flac");
        let cut_path = dir.join("cut.flac");
        crate::player::decoder::write_synthetic_native_flac(&full_path, 49_152, 48, 0);
        crate::player::decoder::write_synthetic_native_flac(&cut_path, 49_152, 24, 0);

        // 1. Truncated FLAC in both D1 (Int) and D2 (Float): stops engine within 5 s watchdog,
        //    invalidates bit-perfect, sets error, and leaves eof_gen / ended_gen unset.
        for d1 in [true, false] {
            let decoder = TrackDecoder::open(&cut_path).unwrap();
            let shared = Arc::new(EngineShared::new(false, 0.0, 0));
            shared.bit_perfect_intact.store(true, Ordering::Release);
            let shared_dec = Arc::clone(&shared);
            let mut drain_buf_i = vec![0i32; 4096];
            let mut drain_buf_f = vec![0.0f64; 4096];
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut timed_out = false;

            if d1 {
                let (prod, mut cons) = HeapRb::<i32>::new(32_768).split();
                let dec_thread = thread::spawn(move || {
                    run_decoder_loop(decoder, DecoderRingProd::Int(prod), &shared_dec);
                });
                while !shared.stop_flag.load(Ordering::Acquire) {
                    if std::time::Instant::now() >= deadline {
                        timed_out = true;
                        shared.stop_flag.store(true, Ordering::Release);
                        break;
                    }
                    if cons.pop_slice(&mut drain_buf_i) == 0 {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                dec_thread.join().unwrap();
            } else {
                let (prod, mut cons) = HeapRb::<f64>::new(32_768).split();
                let dec_thread = thread::spawn(move || {
                    run_decoder_loop(decoder, DecoderRingProd::Float(prod), &shared_dec);
                });
                while !shared.stop_flag.load(Ordering::Acquire) {
                    if std::time::Instant::now() >= deadline {
                        timed_out = true;
                        shared.stop_flag.store(true, Ordering::Release);
                        break;
                    }
                    if cons.pop_slice(&mut drain_buf_f) == 0 {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                dec_thread.join().unwrap();
            }

            assert!(
                !timed_out,
                "d1={d1}: timed out waiting for truncated FLAC decoder loop to abort"
            );
            assert!(shared.stop_flag.load(Ordering::Acquire));
            assert!(!shared.bit_perfect_intact.load(Ordering::Acquire));
            assert_eq!(shared.eof_gen.load(Ordering::Acquire), NO_GEN);
            assert_eq!(shared.ended_gen.load(Ordering::Acquire), NO_GEN);
            let err = shared.last_error.lock().clone().unwrap_or_default();
            assert!(err.contains("FLAC") && err.contains("cắt cụt"), "d1={d1} err={err}");
        }

        // 2. Complete FLAC in D1: reaches eof_gen == 0 cleanly with bit-perfect intact and no error.
        let decoder = TrackDecoder::open(&full_path).unwrap();
        let shared = Arc::new(EngineShared::new(false, 0.0, 0));
        shared.bit_perfect_intact.store(true, Ordering::Release);
        let shared_dec = Arc::clone(&shared);
        let (prod, mut cons) = HeapRb::<i32>::new(32_768).split();
        let dec_thread = thread::spawn(move || {
            run_decoder_loop(decoder, DecoderRingProd::Int(prod), &shared_dec);
        });
        let mut drain = vec![0i32; 4096];
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut timed_out = false;
        while shared.eof_gen.load(Ordering::Acquire) == NO_GEN {
            if std::time::Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            if cons.pop_slice(&mut drain) == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        shared.stop_flag.store(true, Ordering::Release);
        dec_thread.join().unwrap();
        assert!(!timed_out, "timed out waiting for full.flac EOF");
        assert_eq!(shared.eof_gen.load(Ordering::Acquire), 0);
        assert!(shared.bit_perfect_intact.load(Ordering::Acquire));
        assert!(shared.last_error.lock().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
