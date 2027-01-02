use crate::audio::devices::{get_endpoint_volume, ComScope};
use crate::audio::wasapi_engine::{
    ensure_workers_idle, finish_worker, init_exclusive_render_exact, open_device_by_id_pub,
    retire_worker, AudioError, ExclusiveOutput, NegotiatedFormat, ProAudioGuard, LOOK_INTERVAL,
};
use crate::dsp::spectrum::{SpectrumAnalyzer, SPECTRUM_BINS};
use crate::dsp::{AudioTelemetry, DspPipeline, SampleQuantization, SharedDspControl};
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

const NO_GEN: u64 = u64::MAX;
/// Music kept ready in the card's queue, so nobody hears it when the render thread is held up.
const MUSIC_QUEUE_MS: usize = 120;
/// Silence does not need that much. The music comes back sooner after a pause or a seek.
const SILENCE_QUEUE_MS: usize = 40;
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
    /// Music that the card still has in its queue.
    queued_frames: AtomicU64,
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
            queued_frames: AtomicU64::new(0),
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

        // Interleaved stereo samples for 2 s, because a busy disk can hold the decoder up for a while.
        let rb_cap = track.sample_rate.max(48_000) as usize * 2 * 2;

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

        // 4. Spawn Render Thread (WASAPI Exclusive + MMCSS Pro Audio)
        let shared_ren = Arc::clone(&shared);
        let dsp_ren = Arc::clone(&dsp_control);
        let dev_id = device_id.to_string();
        let src_rate = track.sample_rate;
        let track_for_bp = track.clone();
        let ren_spawn = thread::Builder::new()
            .name("pureaudio-direct-render".into())
            .spawn(move || {
                let run = || -> Result<(), String> {
                    let _com = ComScope::new()?;
                    let _mmcss = ProAudioGuard::acquire();
                    let mut output = init_exclusive_render_exact(
                        &open_device_by_id_pub(&dev_id)?,
                        src_rate,
                        min_valid_bits,
                        allow_rate_fallback,
                    )?;
                    let fmt = output.format.clone();

                    let bp_ok = mode == DirectPlayMode::BitPerfect && {
                        pack_bit_perfect_pcm(&[0i32; 2], pack_bits, fmt.quant, &mut [0u8; 8])?;
                        is_track_bit_perfect_eligible(
                            &track_for_bp,
                            is_float_source,
                            fmt.sample_rate,
                            fmt.valid_bits,
                            pack_bits,
                        )
                    };
                    shared_ren
                        .bit_perfect_intact
                        .store(bp_ok, Ordering::Release);

                    // Set initial origin frame count in output sample rate domain before playing.
                    let origin_out = (initial_secs * (fmt.sample_rate as f64)).round() as u64;
                    shared_ren.origin_frames.store(origin_out, Ordering::Release);
                    shared_ren
                        .rendered_since_origin
                        .store(0, Ordering::Release);

                    // Build the source BEFORE starting the card, so unsafe SRC ratios (e.g. crafted
                    // 1 Hz -> 48/192 kHz) fail cleanly.
                    let mut source: Box<dyn BlockSource> = match ren_cons {
                        RenderRingCons::Int(ring) => {
                            Box::new(BitPerfectSource::new(ring, &fmt, rb_cap, pack_bits))
                        }
                        RenderRingCons::Float(ring) => {
                            let source =
                                DspSource::new(ring, src_rate, &fmt, rb_cap, Arc::clone(&dsp_ren))?;
                            shared_ren
                                .dsp_latency_frames
                                .store(source.dsp.latency_samples() as u64, Ordering::Release);
                            Box::new(source)
                        }
                    };
                    if shared_ren.stop_flag.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    output.start()?;
                    let _ = ren_ready_tx.send(Ok(fmt));
                    run_render_loop(&mut output, source.as_mut(), &shared_ren, &dsp_ren.telemetry)
                        .map_err(|e| format!("Lỗi thiết bị xuất WASAPI Exclusive: {e}"))
                };
                if let Err(e) = run() {
                    shared_ren.set_error(e.clone());
                    shared_ren.stop_flag.store(true, Ordering::Release);
                    // Only heard while the start is still waiting for this thread.
                    let _ = ren_ready_tx.send(Err(e));
                }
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
        let latency = self.shared.dsp_latency_frames.load(Ordering::Acquire)
            + self.shared.queued_frames.load(Ordering::Acquire);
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

/// What became of a block that the card needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// It is full. So many of its frames are music, the rest is the silence after the track.
    Music(usize),
    /// Not enough has been decoded yet.
    Wait,
    /// The whole track has been handed out.
    End,
}

/// Turns decoded samples into blocks for the card.
trait BlockSource {
    /// Forgets everything from before a seek.
    fn clear(&mut self);
    /// Whether enough has been decoded to start playing.
    fn is_ready(&self) -> bool;
    /// Fills one block. With `eof`, the decoder has delivered everything.
    fn fill(
        &mut self,
        eof: bool,
        block: &mut [u8],
        shared: &EngineShared,
        telemetry: &AudioTelemetry,
    ) -> Fill;
}

/// D1: packs the decoded integers into the card's format without changing them.
struct BitPerfectSource {
    ring: ringbuf::HeapCons<i32>,
    prebuffer: usize,
    pack_bits: u16,
    quant: SampleQuantization,
    samples: Vec<i32>,
    meter_l: Vec<f64>,
    meter_r: Vec<f64>,
    spectrum: SpectrumAnalyzer,
}

impl BitPerfectSource {
    fn new(
        ring: ringbuf::HeapCons<i32>,
        fmt: &NegotiatedFormat,
        rb_cap: usize,
        pack_bits: u16,
    ) -> Self {
        let frames = fmt.block_frames();
        Self {
            ring,
            prebuffer: compute_prebuffer_samples(fmt.sample_rate, frames * 2, rb_cap),
            pack_bits,
            quant: fmt.quant,
            samples: vec![0; frames * 2],
            meter_l: vec![0.0; frames],
            meter_r: vec![0.0; frames],
            spectrum: SpectrumAnalyzer::new(fmt.sample_rate as f64),
        }
    }

    /// Read-only telemetry (VU + FFT spectrum). The output bytes are never touched.
    fn update_meters(&mut self, telemetry: &AudioTelemetry) {
        let scale = match self.pack_bits {
            16 => 1.0 / 32_768.0,
            24 => 1.0 / 8_388_608.0,
            _ => 1.0 / 2_147_483_648.0,
        };
        for i in 0..self.meter_l.len() {
            self.meter_l[i] = (self.samples[i * 2] as f64) * scale;
            self.meter_r[i] = (self.samples[i * 2 + 1] as f64) * scale;
        }
        let peak = |side: &[f64]| side.iter().fold(0.0_f64, |m, v| m.max(v.abs())) as f32;
        let rms = |side: &[f64]| {
            (side.iter().map(|v| v * v).sum::<f64>() / (side.len().max(1) as f64)).sqrt() as f32
        };
        let (l, r) = (&self.meter_l, &self.meter_r);
        telemetry.update(peak(l), peak(r), rms(l), rms(r));
        let mut bins = [0.0_f32; SPECTRUM_BINS];
        if self.spectrum.push_stereo(l, r, &mut bins) {
            telemetry.update_spectrum(&bins);
        }
    }
}

impl BlockSource for BitPerfectSource {
    fn clear(&mut self) {
        self.ring.clear();
    }

    fn is_ready(&self) -> bool {
        self.ring.occupied_len() >= self.prebuffer
    }

    fn fill(
        &mut self,
        eof: bool,
        block: &mut [u8],
        shared: &EngineShared,
        telemetry: &AudioTelemetry,
    ) -> Fill {
        let available = self.ring.occupied_len();
        if available < self.samples.len() && !eof {
            return Fill::Wait;
        }
        let taken = available.min(self.samples.len()) & !1;
        if taken == 0 {
            return Fill::End;
        }
        self.ring.pop_slice(&mut self.samples[..taken]);
        self.samples[taken..].fill(0);

        // Bit-exact integer pack directly into the card's format!
        if let Err(e) = pack_bit_perfect_pcm(&self.samples, self.pack_bits, self.quant, block) {
            shared.add_dropped_events(1);
            shared.invalidate_bit_perfect();
            shared.set_error(e);
            block.fill(0);
            telemetry.clear_live_meters();
        } else {
            self.update_meters(telemetry);
        }
        Fill::Music(taken / 2)
    }
}

/// D2: runs the decoded samples through the DSP.
struct DspSource {
    ring: ringbuf::HeapCons<f64>,
    prebuffer: usize,
    dsp: DspPipeline,
    control: Arc<SharedDspControl>,
    dsp_version: u64,
    quant: SampleQuantization,
    /// Input frames per output frame.
    ratio: f64,
    block_frames: usize,
    input: Vec<f64>,
    input_l: Vec<f64>,
    input_r: Vec<f64>,
    out_l: Vec<f64>,
    out_r: Vec<f64>,
    tail_flushed: bool,
    resampler_errors: u64,
}

impl DspSource {
    fn new(
        ring: ringbuf::HeapCons<f64>,
        src_rate: u32,
        fmt: &NegotiatedFormat,
        rb_cap: usize,
        control: Arc<SharedDspControl>,
    ) -> Result<Self, String> {
        let (settings, dsp_version) = control.snapshot_blocking();
        let dsp = DspPipeline::try_new_fixed_latency(src_rate, fmt.sample_rate, &settings)?;
        let frames = fmt.block_frames();
        let prebuffer = compute_prebuffer_samples(src_rate, frames * 2, rb_cap)
            .max(dsp.resampler_input_frames_needed().saturating_mul(2))
            .min((rb_cap / 2).max(2) & !1);
        // Pre-allocate, so steady-state processing performs zero heap allocations.
        let max_input_frames = frames * 4 + 512;
        Ok(Self {
            ring,
            prebuffer,
            resampler_errors: dsp.resampler_error_count(),
            dsp,
            control,
            dsp_version,
            quant: fmt.quant,
            ratio: (src_rate as f64) / (fmt.sample_rate as f64),
            block_frames: frames,
            input: vec![0.0; max_input_frames * 2],
            input_l: vec![0.0; max_input_frames],
            input_r: vec![0.0; max_input_frames],
            out_l: Vec::with_capacity(frames * 8 + 16_384),
            out_r: Vec::with_capacity(frames * 8 + 16_384),
            tail_flushed: false,
        })
    }

    /// Processes the next piece of what has been decoded. `false`: there is nothing left.
    fn process_more(&mut self, telemetry: &AudioTelemetry) -> bool {
        let frames = crate::dsp::compute_pull_frames(
            self.block_frames - self.out_l.len(),
            self.ratio,
            self.dsp.resampler_input_frames_needed(),
            self.input_l.len(),
        )
        .min(self.ring.occupied_len() / 2);
        if frames == 0 {
            return false;
        }
        self.ring.pop_slice(&mut self.input[..frames * 2]);
        for i in 0..frames {
            self.input_l[i] = self.input[i * 2];
            self.input_r[i] = self.input[i * 2 + 1];
        }
        let (l, r) =
            self.dsp
                .process_frames_f64(&self.input_l[..frames], &self.input_r[..frames], telemetry);
        self.out_l.extend_from_slice(l);
        self.out_r.extend_from_slice(r);
        true
    }
}

impl BlockSource for DspSource {
    fn clear(&mut self) {
        self.ring.clear();
        self.out_l.clear();
        self.out_r.clear();
        self.dsp.reset_state();
        self.tail_flushed = false;
    }

    fn is_ready(&self) -> bool {
        self.ring.occupied_len() >= self.prebuffer
    }

    fn fill(
        &mut self,
        eof: bool,
        block: &mut [u8],
        shared: &EngineShared,
        telemetry: &AudioTelemetry,
    ) -> Fill {
        if let Some(settings) = self.control.snapshot_if_changed(&mut self.dsp_version) {
            self.dsp.apply_settings(&settings, false);
        }
        while self.out_l.len() < self.block_frames && self.process_more(telemetry) {}
        if eof && self.out_l.len() < self.block_frames && !self.tail_flushed {
            let (l, r) = self.dsp.flush_tail(telemetry);
            self.out_l.extend_from_slice(l);
            self.out_r.extend_from_slice(r);
            self.tail_flushed = true;
        }
        let errors = self.dsp.resampler_error_count();
        shared.add_dropped_events((errors - self.resampler_errors) as u32);
        self.resampler_errors = errors;

        let music = self.out_l.len().min(self.block_frames);
        if music < self.block_frames {
            if !self.tail_flushed {
                return Fill::Wait;
            }
            if music == 0 {
                return Fill::End;
            }
            self.out_l.resize(self.block_frames, 0.0);
            self.out_r.resize(self.block_frames, 0.0);
        }
        let (l, r) = (&self.out_l[..self.block_frames], &self.out_r[..self.block_frames]);
        self.dsp.write_pcm_bytes(l, r, self.quant, block);
        self.out_l.drain(..self.block_frames);
        self.out_r.drain(..self.block_frames);
        Fill::Music(music)
    }
}

/// Decides what the card's queue gets next. Knows nothing about WASAPI, so it can be tested.
struct RenderState {
    block_frames: usize,
    music_queue: usize,
    silence_queue: usize,
    gen: u64,
    primed: bool,
    finished: bool,
    /// Silent frames added to the queue since the last music.
    silence: usize,
}

impl RenderState {
    fn new(fmt: &NegotiatedFormat) -> Self {
        let frames = |ms: usize| fmt.sample_rate as usize * ms / 1000;
        // One block always has to fit behind what is in the queue.
        let longest = (fmt.buffer_frames as usize).saturating_sub(fmt.block_frames());
        Self {
            block_frames: fmt.block_frames(),
            music_queue: frames(MUSIC_QUEUE_MS).min(longest),
            silence_queue: frames(SILENCE_QUEUE_MS).min(longest),
            gen: 0,
            primed: false,
            finished: false,
            // Nothing else is in the queue at the start.
            silence: fmt.buffer_frames as usize,
        }
    }

    /// Fills `block` if the card, which still has `queued` frames to play, should get one now.
    fn next_block(
        &mut self,
        queued: usize,
        source: &mut dyn BlockSource,
        block: &mut [u8],
        shared: &EngineShared,
        telemetry: &AudioTelemetry,
    ) -> bool {
        let seeking = self.follow_seek(source, shared);
        let paused = shared.paused.load(Ordering::Acquire);
        let ended = shared.ended_gen.load(Ordering::Acquire) == self.gen;
        let eof = shared.eof_gen.load(Ordering::Acquire) == self.gen;
        shared
            .queued_frames
            .store(queued.saturating_sub(self.silence) as u64, Ordering::Release);
        // One more block, because the card is a little behind its own numbers.
        if self.finished && !paused && self.silence >= queued + self.block_frames {
            store_ended_if_current(shared, self.gen);
        }

        if !(seeking || paused || ended || self.finished) {
            if queued > self.music_queue {
                return false;
            }
            self.primed |= eof || source.is_ready();
            let fill = if self.primed {
                source.fill(eof, block, shared, telemetry)
            } else {
                Fill::Wait
            };
            match fill {
                Fill::Music(frames) => {
                    if queued == 0 && self.silence == 0 {
                        // This thread was held up for longer than the queue lasts.
                        shared.invalidate_bit_perfect();
                        telemetry.inc_xrun();
                    }
                    self.silence = self.block_frames - frames;
                    shared
                        .rendered_since_origin
                        .fetch_add(frames as u64, Ordering::Relaxed);
                    return true;
                }
                Fill::End => self.finished = true,
                // The decoder still has as long as the queue lasts.
                Fill::Wait if queued >= self.block_frames => return false,
                Fill::Wait if self.primed => {
                    self.primed = false;
                    shared.invalidate_bit_perfect();
                    telemetry.inc_xrun();
                    telemetry.add_inserted_silence_frames(self.block_frames as u32);
                }
                Fill::Wait => {}
            }
        }

        if queued > self.silence_queue {
            return false;
        }
        block.fill(0);
        telemetry.clear_live_meters();
        self.silence += self.block_frames;
        true
    }

    /// Phase 2 of the 2-phase seek handshake: waits for the decoder's ack BEFORE clearing what it
    /// delivered earlier. Returns whether that is still missing.
    fn follow_seek(&mut self, source: &mut dyn BlockSource, shared: &EngineShared) -> bool {
        let requested = shared.seek_gen.load(Ordering::Acquire);
        if requested == self.gen {
            return false;
        }
        if shared.decoder_acked_gen.load(Ordering::Acquire) < requested {
            return true;
        }
        source.clear();
        self.primed = false;
        self.finished = false;
        shared.rendered_since_origin.store(0, Ordering::Release);
        self.gen = requested;
        shared.render_flushed_gen.store(requested, Ordering::Release);
        false
    }
}

fn run_render_loop(
    output: &mut ExclusiveOutput,
    source: &mut dyn BlockSource,
    shared: &EngineShared,
    telemetry: &AudioTelemetry,
) -> Result<(), AudioError> {
    let mut state = RenderState::new(&output.format);
    let mut block = vec![0; state.block_frames * output.frame_bytes()];
    while !shared.stop_flag.load(Ordering::Acquire) {
        while state.next_block(output.queued()?, source, &mut block, shared, telemetry) {
            output.write(&block)?;
        }
        thread::sleep(LOOK_INTERVAL);
    }
    Ok(())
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

    fn format(sample_rate: u32, queue_ms: u32) -> NegotiatedFormat {
        NegotiatedFormat {
            sample_rate,
            bits_per_container: 32,
            valid_bits: 24,
            quant: SampleQuantization::Pcm24In32,
            buffer_frames: sample_rate * queue_ms / 1000,
        }
    }

    /// Hands out one value per millisecond of music. The values count up from 1.
    struct Counter {
        decoded: usize,
        taken: usize,
    }

    impl BlockSource for Counter {
        fn clear(&mut self) {
            self.taken = self.decoded;
        }

        fn is_ready(&self) -> bool {
            self.decoded - self.taken >= 80
        }

        fn fill(
            &mut self,
            eof: bool,
            block: &mut [u8],
            _shared: &EngineShared,
            _telemetry: &AudioTelemetry,
        ) -> Fill {
            let ready = (self.decoded - self.taken).min(block.len());
            if ready < block.len() && !eof {
                return Fill::Wait;
            }
            if ready == 0 {
                return Fill::End;
            }
            block.fill(0);
            for byte in &mut block[..ready] {
                self.taken += 1;
                *byte = (self.taken % 251) as u8 + 1;
            }
            Fill::Music(ready)
        }
    }

    /// A card at 1000 Hz with one byte per frame, so every number here is in milliseconds.
    struct Card {
        state: RenderState,
        source: Counter,
        shared: EngineShared,
        telemetry: AudioTelemetry,
        queue: std::collections::VecDeque<u8>,
        heard: Vec<u8>,
    }

    impl Card {
        fn new(queue_ms: u32) -> Self {
            Self {
                state: RenderState::new(&format(1000, queue_ms)),
                source: Counter { decoded: 0, taken: 0 },
                shared: EngineShared::new(false, 0.0, 0),
                telemetry: AudioTelemetry::default(),
                queue: vec![0; format(1000, queue_ms).block_frames()].into(),
                heard: Vec::new(),
            }
        }

        /// The card plays, and nobody looks after it.
        fn hold_up(&mut self, ms: usize) {
            for _ in 0..ms {
                self.heard.push(self.queue.pop_front().unwrap_or(0));
            }
        }

        fn look(&mut self) {
            let mut block = vec![0; self.state.block_frames];
            while self.state.next_block(
                self.queue.len(),
                &mut self.source,
                &mut block,
                &self.shared,
                &self.telemetry,
            ) {
                self.queue.extend(&block);
            }
        }

        fn run(&mut self, ms: usize) {
            for _ in 0..ms / 5 {
                self.hold_up(5);
                self.look();
            }
        }

        fn music(&self) -> Vec<u8> {
            self.heard.iter().copied().filter(|&v| v != 0).collect()
        }

        fn underruns(&self) -> u32 {
            self.telemetry.snapshot().4
        }

        fn has_ended(&self) -> bool {
            self.shared.ended_gen.load(Ordering::Acquire) == self.state.gen
        }
    }

    fn counted(from: usize, to: usize) -> Vec<u8> {
        (from..=to).map(|n| (n % 251) as u8 + 1).collect()
    }

    /// No driver should do this, but the sound must neither fail nor hang if one does.
    #[test]
    fn a_queue_much_shorter_than_asked_for_still_plays_everything() {
        for queue_ms in [10, 15, 20, 30, 45] {
            let mut card = Card::new(queue_ms);
            card.source.decoded = 2000;
            card.shared.eof_gen.store(0, Ordering::Release);
            for _ in 0..500 {
                card.run(5);
                assert!(card.queue.len() <= queue_ms as usize, "{queue_ms} ms");
            }
            assert!(card.music() == counted(1, 2000), "{queue_ms} ms");
            assert_eq!(card.underruns(), 0, "{queue_ms} ms");
            assert!(card.has_ended(), "{queue_ms} ms");
        }
    }

    #[test]
    fn a_held_up_render_thread_is_not_heard() {
        for queue_ms in [250, 145] {
            let mut card = Card::new(queue_ms);
            card.source.decoded = 5000;
            store_eof_if_current(&card.shared, 0);
            for _ in 0..10 {
                card.run(200);
                card.hold_up(100);
                card.look();
                assert!(card.queue.len() <= queue_ms as usize);
            }
            card.run(3000);
            assert_eq!(card.music(), counted(1, 5000));
            let first = card.heard.iter().position(|&v| v != 0).unwrap();
            assert!(card.heard[first..first + 5000].iter().all(|&v| v != 0));
            assert_eq!(card.underruns(), 0);
        }
    }

    #[test]
    fn a_hold_up_longer_than_the_queue_is_counted() {
        let mut card = Card::new(250);
        card.source.decoded = 5000;
        card.shared.bit_perfect_intact.store(true, Ordering::Release);
        card.run(500);
        assert_eq!(card.underruns(), 0);
        for count in 1..=3 {
            card.hold_up(200);
            card.run(300);
            assert_eq!(card.underruns(), count);
        }
        assert!(!card.shared.bit_perfect_intact.load(Ordering::Acquire));

        // Nothing is missing when that happens during a pause.
        card.shared.paused.store(true, Ordering::Release);
        card.hold_up(200);
        card.run(300);
        card.hold_up(200);
        card.shared.paused.store(false, Ordering::Release);
        card.run(300);
        assert_eq!(card.underruns(), 3);
    }

    #[test]
    fn the_end_is_reported_after_the_last_sound() {
        let mut card = Card::new(250);
        card.source.decoded = 510;
        store_eof_if_current(&card.shared, 0);
        while !card.has_ended() {
            card.run(5);
            assert!(card.heard.len() < 700);
            let position = card
                .shared
                .rendered_since_origin
                .load(Ordering::Acquire)
                .saturating_sub(card.shared.queued_frames.load(Ordering::Acquire));
            // The position was taken before the last look added something to the queue.
            assert_eq!(position as usize, card.music().len());
        }
        assert_eq!(card.music(), counted(1, 510));
        let silence = card.heard.iter().rev().take_while(|&&v| v == 0).count();
        assert!((20..=40).contains(&silence), "{silence} ms after the last sound");
        assert_eq!(card.underruns(), 0);
    }

    #[test]
    fn a_slow_decoder_is_only_heard_once_the_queue_is_empty() {
        let mut card = Card::new(250);
        card.source.decoded = 300;
        card.run(380);
        // 300 ms of music and 20 ms of silence at the start are over by now.
        assert_eq!(card.music(), counted(1, 300));
        assert_eq!(card.underruns(), 1);
        // Playing goes on once enough has been decoded again, not in scraps.
        card.source.decoded += 60;
        card.run(100);
        assert_eq!(card.music(), counted(1, 300));
        card.source.decoded += 200;
        card.run(600);
        assert_eq!(card.music(), counted(1, 560));
        assert_eq!(card.underruns(), 2);
    }

    #[test]
    fn pause_and_seek_go_by_the_music_that_is_still_queued() {
        let mut card = Card::new(250);
        card.source.decoded = 2000;
        card.run(500);
        card.shared.paused.store(true, Ordering::Release);
        card.run(500);
        let played = card.music().len();
        assert_eq!(card.music(), counted(1, played));
        let silence = card.heard.iter().rev().take_while(|&&v| v == 0).count();
        assert!((340..=420).contains(&silence), "stopped {} ms after the click", 500 - silence);

        card.shared.paused.store(false, Ordering::Release);
        card.run(100);
        assert!(card.music().len() >= played + 40, "came back too late");
        assert_eq!(card.underruns(), 0);

        // A seek waits for the decoder, throws the old samples away and plays the new ones.
        card.shared.seek_gen.store(1, Ordering::Release);
        card.run(100);
        assert_eq!(card.shared.render_flushed_gen.load(Ordering::Acquire), 0);
        card.shared.decoder_acked_gen.store(1, Ordering::Release);
        card.run(5);
        assert_eq!(card.shared.render_flushed_gen.load(Ordering::Acquire), 1);
        card.heard.clear();
        card.source.decoded += 500;
        card.run(300);
        let music = card.music();
        assert!(music.windows(200).any(|w| w == counted(2001, 2200)));
        assert_eq!(card.underruns(), 0);
    }

    #[test]
    fn bit_perfect_blocks_keep_every_sample() {
        let fmt = NegotiatedFormat {
            bits_per_container: 16,
            valid_bits: 16,
            quant: SampleQuantization::Pcm16,
            ..format(1000, 250)
        };
        let (mut ring, cons) = HeapRb::<i32>::new(1000).split();
        let mut source = BitPerfectSource::new(cons, &fmt, 1000, 16);
        let (shared, telemetry) = (EngineShared::new(false, 0.0, 0), AudioTelemetry::default());
        let samples: Vec<i32> = (0..50).map(|n| n * 1311 - 32768).collect();
        ring.push_slice(&samples);

        let mut bytes = Vec::new();
        let mut block = [1u8; 20 * 4];
        assert_eq!(source.fill(false, &mut block, &shared, &telemetry), Fill::Music(20));
        bytes.extend(block);
        // The other 5 frames have to wait until it is clear that no more will follow.
        assert_eq!(source.fill(false, &mut block, &shared, &telemetry), Fill::Wait);
        assert_eq!(source.fill(true, &mut block, &shared, &telemetry), Fill::Music(5));
        bytes.extend(block);
        assert_eq!(source.fill(true, &mut block, &shared, &telemetry), Fill::End);

        let (values, _) = bytes.as_chunks();
        let played: Vec<i32> = values.iter().map(|&b| i16::from_le_bytes(b) as i32).collect();
        assert_eq!(played[..50], samples[..]);
        assert!(played[50..].iter().all(|&v| v == 0));
    }

    #[test]
    fn the_dsp_source_plays_the_whole_track() {
        let (src_rate, out_rate) = (44_100, 48_000);
        let control = SharedDspControl::new(crate::dsp::DspSettings {
            volume_percent: 100.0,
            ..Default::default()
        });
        let (mut ring, cons) = HeapRb::<f64>::new(88_200).split();
        let fmt = format(out_rate, 250);
        let mut source = DspSource::new(cons, src_rate, &fmt, 88_200, control).unwrap();
        let (shared, telemetry) = (EngineShared::new(false, 0.0, 0), AudioTelemetry::default());
        ring.push_slice(&vec![0.25; 44_100]);

        let mut block = vec![0; source.block_frames * 8];
        let mut played = Vec::new();
        let mut eof = false;
        loop {
            match source.fill(eof, &mut block, &shared, &telemetry) {
                Fill::Music(frames) => {
                    let (values, _) = block[..frames * 8].as_chunks();
                    played.extend(values.iter().step_by(2).map(|&b| i32::from_le_bytes(b)));
                }
                Fill::Wait => eof = true,
                Fill::End => break,
            }
        }
        // Half a second of music comes out complete, behind the delay of the DSP.
        let loud = played.iter().filter(|v| v.abs() > i32::MAX / 16).count();
        assert!(loud.abs_diff(24_000) < 200, "{loud} frames of music");
        assert!(played.len() < 24_000 + source.dsp.latency_samples() * 2 + 2000);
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
