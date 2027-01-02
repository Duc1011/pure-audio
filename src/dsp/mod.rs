pub mod crossfeed;
pub mod fir_eq;
pub mod limiter;
pub mod resampler;
pub mod spectrum;

pub use spectrum::SPECTRUM_BINS;

use crossfeed::Bs2bCrossfeed;
use fir_eq::{
    build_mastering_tone_bands, estimate_auto_gain_db, EqBand, EqPreset, FirConvolver,
    FIR_DELAY_SAMPLES,
};
use limiter::TruePeakLimiter;
use parking_lot::Mutex;
use rand::{rngs::SmallRng, Rng, SeedableRng};
use resampler::StereoResampler;
use serde::{Deserialize, Serialize};
use spectrum::SpectrumAnalyzer;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DspSettings {
    pub fir_eq_enabled: bool,
    pub crossfeed_enabled: bool,
    pub limiter_enabled: bool,
    pub dither_enabled: bool,
    pub volume_percent: f32, // 0..=100
    #[serde(default)]
    pub gain_boost_db: f32, // 0.0..=12.0
    #[serde(default)]
    pub bass_db: f32, // -6.0..=6.0
    #[serde(default)]
    pub vocal_db: f32, // -6.0..=6.0
    #[serde(default)]
    pub treble_db: f32, // -6.0..=6.0
    #[serde(default)]
    pub loudness_enabled: bool,
    #[serde(default)]
    pub ab_bypass: bool,
    #[serde(default)]
    pub use_autoeq: bool,
    #[serde(default)]
    pub preset: EqPreset,
    #[serde(deserialize_with = "deserialize_preamp")]
    pub preamp_db: f64,
    #[serde(default, deserialize_with = "deserialize_eq_bands")]
    pub custom_bands: Vec<EqBand>,
    pub custom_profile_name: Option<String>,
}

fn sanitize_preamp(db: f64) -> f64 {
    if db.is_finite() { db.clamp(-24.0, 6.0) } else { 0.0 }
}

fn deserialize_preamp<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    f64::deserialize(deserializer).map(sanitize_preamp)
}

fn deserialize_eq_bands<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<EqBand>, D::Error> {
    let raw = Vec::<EqBand>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter(|b| b.freq_hz.is_finite() && b.freq_hz > 5.0)
        .map(|b| b.normalized())
        .filter(|b| b.gain_db.abs() > 1e-6)
        .collect())
}

/// Computes the number of input frames to pull from the ring buffer so that
/// `deficit_out` output frames can be satisfied without starving an FFT resampler chunk.
/// Used identically by both Tab 1 (`wasapi_engine.rs`) and Mode D2 (`player/engine.rs`).
pub fn compute_pull_frames(
    deficit_out: usize,
    ratio: f64,
    resampler_need: usize,
    max_in_frames: usize,
) -> usize {
    let by_ratio = if ratio.is_finite() && ratio > 0.0 {
        ((deficit_out as f64) * ratio).ceil().max(16.0) as usize
    } else {
        deficit_out.max(16)
    };
    let desired = if resampler_need > 0 {
        by_ratio.max(resampler_need)
    } else {
        by_ratio
    };
    desired.min(max_in_frames)
}

impl Default for DspSettings {
    fn default() -> Self {
        Self {
            fir_eq_enabled: true,
            crossfeed_enabled: false,
            limiter_enabled: true,
            dither_enabled: true,
            volume_percent: 80.0,
            gain_boost_db: 0.0,
            bass_db: 0.0,
            vocal_db: 0.0,
            treble_db: 0.0,
            loudness_enabled: false,
            ab_bypass: false,
            use_autoeq: false,
            preset: EqPreset::PureReference,
            preamp_db: 0.0,
            custom_bands: Vec::new(),
            custom_profile_name: None,
        }
    }
}

impl DspSettings {
    pub fn active_preamp_db(&self) -> f64 {
        if self.use_autoeq && !self.custom_bands.is_empty() {
            sanitize_preamp(self.preamp_db)
        } else {
            0.0
        }
    }

    pub fn active_combined_bands(&self) -> Vec<EqBand> {
        let autoeq = if self.use_autoeq {
            self.custom_bands.as_slice()
        } else {
            &[]
        };
        build_mastering_tone_bands(
            self.bass_db as f64,
            self.vocal_db as f64,
            self.treble_db as f64,
            self.loudness_enabled,
            self.volume_percent,
            autoeq,
        )
    }

    #[allow(dead_code)]
    pub fn active_preamp_and_bands(&self) -> (f64, Vec<EqBand>) {
        (self.active_preamp_db(), self.active_combined_bands())
    }
}

/// Lock-free telemetry shared from the real-time audio render thread to the UI.
pub struct AudioTelemetry {
    peak_l_bits: AtomicU32,
    peak_r_bits: AtomicU32,
    rms_l_bits: AtomicU32,
    rms_r_bits: AtomicU32,
    xrun_count: AtomicU32,
    dropped_capture_frames: AtomicU32,
    inserted_silence_frames: AtomicU32,
    drift_trim_frames: AtomicU32,
    spectrum_bits: [AtomicU32; SPECTRUM_BINS],
}

impl Default for AudioTelemetry {
    fn default() -> Self {
        Self {
            peak_l_bits: AtomicU32::new(0),
            peak_r_bits: AtomicU32::new(0),
            rms_l_bits: AtomicU32::new(0),
            rms_r_bits: AtomicU32::new(0),
            xrun_count: AtomicU32::new(0),
            dropped_capture_frames: AtomicU32::new(0),
            inserted_silence_frames: AtomicU32::new(0),
            drift_trim_frames: AtomicU32::new(0),
            spectrum_bits: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }
}

impl AudioTelemetry {
    pub fn update(&self, peak_l: f32, peak_r: f32, rms_l: f32, rms_r: f32) {
        self.peak_l_bits.store(peak_l.to_bits(), Ordering::Relaxed);
        self.peak_r_bits.store(peak_r.to_bits(), Ordering::Relaxed);
        self.rms_l_bits.store(rms_l.to_bits(), Ordering::Relaxed);
        self.rms_r_bits.store(rms_r.to_bits(), Ordering::Relaxed);
    }

    pub fn update_spectrum(&self, bins: &[f32; SPECTRUM_BINS]) {
        for (slot, &bin) in self.spectrum_bits.iter().zip(bins.iter()) {
            slot.store(bin.to_bits(), Ordering::Relaxed);
        }
    }

    /// Zeroes the level meters and the spectrum when nothing is playing.
    /// The health counters keep their values.
    pub fn clear_live_meters(&self) {
        self.update(0.0, 0.0, 0.0, 0.0);
        for slot in &self.spectrum_bits {
            slot.store(0, Ordering::Relaxed);
        }
    }

    pub fn spectrum_snapshot(&self) -> [f32; SPECTRUM_BINS] {
        let mut out = [0.0_f32; SPECTRUM_BINS];
        for (slot, src) in out.iter_mut().zip(self.spectrum_bits.iter()) {
            *slot = f32::from_bits(src.load(Ordering::Relaxed));
        }
        out
    }

    pub fn inc_xrun(&self) {
        self.xrun_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_dropped_capture_frames(&self, frames: u32) {
        self.dropped_capture_frames
            .fetch_add(frames, Ordering::Relaxed);
    }

    pub fn add_inserted_silence_frames(&self, frames: u32) {
        self.inserted_silence_frames
            .fetch_add(frames, Ordering::Relaxed);
    }

    pub fn add_drift_trim_frames(&self, frames: u32) {
        self.drift_trim_frames.fetch_add(frames, Ordering::Relaxed);
    }

    pub fn health_snapshot(&self) -> (u32, u32, u32) {
        (
            self.dropped_capture_frames.load(Ordering::Relaxed),
            self.inserted_silence_frames.load(Ordering::Relaxed),
            self.drift_trim_frames.load(Ordering::Relaxed),
        )
    }

    pub fn snapshot(&self) -> (f32, f32, f32, f32, u32) {
        (
            f32::from_bits(self.peak_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.peak_r_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.rms_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.rms_r_bits.load(Ordering::Relaxed)),
            self.xrun_count.load(Ordering::Relaxed),
        )
    }

    pub fn reset(&self) {
        self.clear_live_meters();
        self.xrun_count.store(0, Ordering::Relaxed);
        self.dropped_capture_frames.store(0, Ordering::Relaxed);
        self.inserted_silence_frames.store(0, Ordering::Relaxed);
        self.drift_trim_frames.store(0, Ordering::Relaxed);
    }
}

/// Thread-safe handle allowing the UI to push live parameter changes to the audio thread.
pub struct SharedDspControl {
    version: AtomicU64,
    pub settings: Mutex<DspSettings>,
    pub telemetry: AudioTelemetry,
}

impl SharedDspControl {
    pub fn new(initial: DspSettings) -> Arc<Self> {
        Arc::new(Self {
            version: AtomicU64::new(1),
            settings: Mutex::new(initial),
            telemetry: AudioTelemetry::default(),
        })
    }

    pub fn update_settings(&self, new_settings: DspSettings) {
        let mut guard = self.settings.lock();
        *guard = new_settings;
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Blocking snapshot for startup before entering the real-time render loop.
    pub fn snapshot_blocking(&self) -> (DspSettings, u64) {
        let guard = self.settings.lock();
        let ver = self.version.load(Ordering::Acquire);
        (guard.clone(), ver)
    }

    /// Lock-free fast-path snapshot for the real-time render thread.
    /// Returns `Some(settings)` and updates `*last_version` only when a newer version is committed.
    pub fn snapshot_if_changed(&self, last_version: &mut u64) -> Option<DspSettings> {
        if self.version.load(Ordering::Acquire) == *last_version {
            return None;
        }
        if let Some(guard) = self.settings.try_lock() {
            let ver = self.version.load(Ordering::Acquire);
            if ver != *last_version {
                *last_version = ver;
                return Some(guard.clone());
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleQuantization {
    Pcm24In32,
    Pcm24Packed,
    Pcm32,
    Pcm16,
}

/// Full 64-bit float (`f64`) audio processing pipeline.
/// Pre-allocates scratch buffers so `process_frames` performs zero heap allocations.
pub struct DspPipeline {
    capture_rate: u32,
    output_rate: u32,
    fir_active: FirConvolver,
    fir_prev: FirConvolver,
    xfade_total: usize,
    xfade_warmup: usize,
    xfade_remaining: usize,
    dry_delay_l: Vec<f64>,
    dry_delay_r: Vec<f64>,
    dry_delay_pos: usize,
    crossfeed: Bs2bCrossfeed,
    limiter: TruePeakLimiter,
    resampler: StereoResampler,
    dry_resampler: StereoResampler,
    spectrum: SpectrumAnalyzer,
    spectrum_bins: [f32; SPECTRUM_BINS],
    rng: SmallRng,
    // Live parameters
    fir_enabled: bool,
    fir_latency_active: bool,
    ab_bypass: bool,
    crossfeed_enabled: bool,
    /// Share of crossfeed in the output: 0.0 = off, 1.0 = on, in between while switching.
    crossfeed_mix: f64,
    crossfeed_mix_step: f64,
    limiter_enabled: bool,
    limiter_latency_active: bool,
    dither_enabled: bool,
    active_bands: Vec<EqBand>,
    target_preamp_lin: f64,
    current_preamp_lin: f64,
    preamp_smooth_coeff: f64,
    target_volume_lin: f64,
    current_volume_lin: f64,
    target_boost_lin: f64,
    current_boost_lin: f64,
    target_ab_gain_lin: f64,
    current_ab_gain_lin: f64,
    target_ab_mix: f64,
    ab_mix: f64,
    vol_smooth_coeff: f64,
    // Pre-allocated scratch buffers
    buf_l: Vec<f64>,
    buf_r: Vec<f64>,
    dry_buf_l: Vec<f64>,
    dry_buf_r: Vec<f64>,
    resamp_l: Vec<f64>,
    resamp_r: Vec<f64>,
    dry_resamp_l: Vec<f64>,
    dry_resamp_r: Vec<f64>,
    flush_l: Vec<f64>,
    flush_r: Vec<f64>,
    flush_dry_l: Vec<f64>,
    flush_dry_r: Vec<f64>,
    total_in_frames: u64,
    total_out_frames: u64,
}

impl DspPipeline {
    pub fn try_new(capture_rate: u32, output_rate: u32, initial: &DspSettings) -> Result<Self, String> {
        let resampler = StereoResampler::try_new(capture_rate, output_rate)?;
        let dry_resampler = StereoResampler::try_new(capture_rate, output_rate)?;
        let effective_bands = if initial.fir_eq_enabled {
            initial.active_combined_bands()
        } else {
            Vec::new()
        };
        let effective_preamp_db = if initial.fir_eq_enabled {
            initial.active_preamp_db()
        } else {
            0.0
        };
        let xfade_total = ((capture_rate as usize) / 50).max(1); // 20 ms linear crossfade
        let ab_gain_lin = Self::compute_ab_gain_lin(
            initial.ab_bypass,
            initial.fir_eq_enabled,
            &effective_bands,
            effective_preamp_db,
            capture_rate as f64,
        );
        let ab_mix = if initial.ab_bypass { 1.0 } else { 0.0 };
        Ok(Self {
            capture_rate,
            output_rate,
            fir_active: FirConvolver::new(&effective_bands, capture_rate as f64),
            fir_prev: FirConvolver::new(&[], capture_rate as f64),
            xfade_total,
            xfade_warmup: 0,
            xfade_remaining: 0,
            dry_delay_l: vec![0.0; FIR_DELAY_SAMPLES],
            dry_delay_r: vec![0.0; FIR_DELAY_SAMPLES],
            dry_delay_pos: 0,
            crossfeed: Bs2bCrossfeed::new(output_rate as f64, 700.0, 4.5),
            limiter: TruePeakLimiter::new(output_rate as f64, -0.3),
            resampler,
            dry_resampler,
            spectrum: SpectrumAnalyzer::new(output_rate as f64),
            spectrum_bins: [0.0_f32; SPECTRUM_BINS],
            rng: SmallRng::seed_from_u64(0x5EED_2026_CAFE_BABE),
            fir_enabled: initial.fir_eq_enabled,
            fir_latency_active: initial.fir_eq_enabled,
            ab_bypass: initial.ab_bypass,
            crossfeed_enabled: initial.crossfeed_enabled,
            crossfeed_mix: if initial.crossfeed_enabled { 1.0 } else { 0.0 },
            crossfeed_mix_step: 1.0 / (((output_rate as usize) / 50).max(1) as f64), // 20 ms
            limiter_enabled: initial.limiter_enabled,
            limiter_latency_active: initial.limiter_enabled,
            dither_enabled: initial.dither_enabled,
            active_bands: effective_bands,
            target_preamp_lin: 10.0_f64.powf(effective_preamp_db / 20.0),
            current_preamp_lin: 10.0_f64.powf(effective_preamp_db / 20.0),
            preamp_smooth_coeff: (-1.0 / ((capture_rate.max(1) as f64) * 0.015)).exp(),
            target_volume_lin: Self::percent_to_linear(initial.volume_percent),
            current_volume_lin: Self::percent_to_linear(initial.volume_percent),
            target_boost_lin: Self::boost_db_to_linear(initial.gain_boost_db),
            current_boost_lin: Self::boost_db_to_linear(initial.gain_boost_db),
            target_ab_gain_lin: ab_gain_lin,
            current_ab_gain_lin: ab_gain_lin,
            target_ab_mix: ab_mix,
            ab_mix,
            vol_smooth_coeff: (-1.0 / ((output_rate as f64) * 0.015)).exp(),
            buf_l: Vec::with_capacity(4096),
            buf_r: Vec::with_capacity(4096),
            dry_buf_l: Vec::with_capacity(4096),
            dry_buf_r: Vec::with_capacity(4096),
            resamp_l: Vec::with_capacity(8192),
            resamp_r: Vec::with_capacity(8192),
            dry_resamp_l: Vec::with_capacity(8192),
            dry_resamp_r: Vec::with_capacity(8192),
            flush_l: Vec::with_capacity(16384),
            flush_r: Vec::with_capacity(16384),
            flush_dry_l: Vec::with_capacity(16384),
            flush_dry_r: Vec::with_capacity(16384),
            total_in_frames: 0,
            total_out_frames: 0,
        })
    }

    pub fn new(capture_rate: u32, output_rate: u32, initial: &DspSettings) -> Self {
        Self::try_new(capture_rate, output_rate, initial)
            .expect("Failed to initialize DspPipeline")
    }

    /// Fallible fixed-latency constructor that rejects unsafe SRC ratios before allocating.
    pub fn try_new_fixed_latency(
        capture_rate: u32,
        output_rate: u32,
        initial: &DspSettings,
    ) -> Result<Self, String> {
        let mut pipe = Self::try_new(capture_rate, output_rate, initial)?;
        pipe.fir_latency_active = true;
        pipe.limiter_latency_active = true;
        Ok(pipe)
    }

    /// Creates a pipeline with both FIR and limiter delay lines permanently latched active so
    /// interactive toggling never changes latency, duplicates impulses, or inserts silence gaps.
    #[allow(dead_code)]
    pub fn new_fixed_latency(capture_rate: u32, output_rate: u32, initial: &DspSettings) -> Self {
        Self::try_new_fixed_latency(capture_rate, output_rate, initial)
            .expect("Failed to initialize fixed-latency DspPipeline")
    }

    #[allow(dead_code)]
    pub fn latency_samples(&self) -> usize {
        let fir_out_delay = if self.fir_latency_active && self.capture_rate > 0 {
            ((FIR_DELAY_SAMPLES as f64) * (self.output_rate as f64) / (self.capture_rate as f64))
                .round() as usize
        } else if self.fir_latency_active {
            FIR_DELAY_SAMPLES
        } else {
            0
        };
        let resamp_delay = self.resampler.output_delay();
        let lim_delay = if self.limiter_latency_active {
            self.limiter.delay_samples()
        } else {
            0
        };
        fir_out_delay + resamp_delay + lim_delay
    }

    /// Most input frames that can be waiting inside the resampler (`0` when the rates match).
    pub fn resampler_held_frames(&self) -> usize {
        self.resampler.max_held_frames()
    }

    pub fn resampler_error_count(&self) -> u64 {
        self.resampler
            .error_count()
            .saturating_add(self.dry_resampler.error_count())
    }

    pub fn resampler_input_frames_needed(&self) -> usize {
        self.resampler.input_frames_needed()
    }

    /// Clears all internal DSP delay lines, filter states, resampler buffers, and frame counters
    /// (used when seeking in Direct DSP mode so no stale pre-seek tail leaks into post-seek audio).
    pub fn reset_state(&mut self) {
        self.fir_active.reset_state();
        self.fir_prev.reset_state();
        self.xfade_warmup = 0;
        self.xfade_remaining = 0;
        self.dry_delay_l.fill(0.0);
        self.dry_delay_r.fill(0.0);
        self.dry_delay_pos = 0;
        self.crossfeed.reset();
        self.crossfeed_mix = if self.crossfeed_enabled { 1.0 } else { 0.0 };
        self.limiter.reset();
        self.resampler.reset();
        self.dry_resampler.reset();
        self.spectrum.reset();
        self.spectrum_bins.fill(0.0);
        self.current_preamp_lin = self.target_preamp_lin;
        self.current_volume_lin = self.target_volume_lin;
        self.current_boost_lin = self.target_boost_lin;
        self.current_ab_gain_lin = self.target_ab_gain_lin;
        self.ab_mix = self.target_ab_mix;
        self.buf_l.clear();
        self.buf_r.clear();
        self.dry_buf_l.clear();
        self.dry_buf_r.clear();
        self.resamp_l.clear();
        self.resamp_r.clear();
        self.dry_resamp_l.clear();
        self.dry_resamp_r.clear();
        self.flush_l.clear();
        self.flush_r.clear();
        self.flush_dry_l.clear();
        self.flush_dry_r.clear();
        self.total_in_frames = 0;
        self.total_out_frames = 0;
    }

    #[inline]
    fn compute_ab_gain_lin(
        ab_bypass: bool,
        fir_enabled: bool,
        bands: &[EqBand],
        preamp_db: f64,
        sample_rate: f64,
    ) -> f64 {
        if ab_bypass && fir_enabled && !bands.is_empty() {
            let auto_db = estimate_auto_gain_db(bands, sample_rate);
            let safe_preamp = if preamp_db.is_finite() {
                preamp_db
            } else {
                0.0
            };
            10.0_f64.powf((auto_db + safe_preamp) / 20.0)
        } else {
            1.0
        }
    }

    #[inline]
    pub fn percent_to_linear(percent: f32) -> f64 {
        if !percent.is_finite() {
            return 0.0;
        }
        let p = (percent / 100.0).clamp(0.0, 1.0) as f64;
        if p <= 0.001 {
            0.0
        } else {
            // Smooth logarithmic curve (-60 dB to 0 dB)
            let db = -60.0 * (1.0 - p);
            10.0_f64.powf(db / 20.0)
        }
    }

    #[inline]
    pub fn boost_db_to_linear(boost_db: f32) -> f64 {
        if !boost_db.is_finite() {
            return 1.0;
        }
        let clamped = (boost_db as f64).clamp(0.0, 12.0);
        10.0_f64.powf(clamped / 20.0)
    }

    pub fn apply_settings(&mut self, settings: &DspSettings, force_kernel: bool) {
        let was_fir_latency_active = self.fir_latency_active;
        self.fir_enabled = settings.fir_eq_enabled;
        if self.fir_enabled {
            self.fir_latency_active = true;
        }
        self.ab_bypass = settings.ab_bypass;
        if settings.crossfeed_enabled && self.crossfeed_mix == 0.0 {
            // The filter stood still while crossfeed was off: start it clean, not from old audio.
            self.crossfeed.reset();
        }
        self.crossfeed_enabled = settings.crossfeed_enabled;
        self.limiter_enabled = settings.limiter_enabled;
        if self.limiter_enabled {
            self.limiter_latency_active = true;
        }
        self.dither_enabled = settings.dither_enabled;
        self.target_volume_lin = Self::percent_to_linear(settings.volume_percent);
        self.target_boost_lin = Self::boost_db_to_linear(settings.gain_boost_db);
        self.target_ab_mix = if self.ab_bypass { 1.0 } else { 0.0 };

        let effective_preamp_db = if self.fir_enabled {
            settings.active_preamp_db()
        } else {
            0.0
        };
        self.target_preamp_lin = 10.0_f64.powf(effective_preamp_db / 20.0);

        let effective_bands = if self.fir_enabled {
            settings.active_combined_bands()
        } else {
            Vec::new()
        };
        let bands_changed = force_kernel || effective_bands != self.active_bands;

        if !self.fir_latency_active {
            // Session has never enabled FIR: keep zero-latency passthrough.
            self.active_bands = effective_bands;
        } else if !was_fir_latency_active {
            // First time FIR turns on in a session that started with FIR off: prime fir_prev
            // from the continuously running dry delay ring to avoid stale audio replay.
            let sr = self.capture_rate as f64;
            self.fir_prev.update_kernel(&[], sr);
            self.fir_prev.prime_identity_delay(
                &self.dry_delay_l,
                &self.dry_delay_r,
                self.dry_delay_pos,
            );
            self.fir_active.update_kernel(&effective_bands, sr);
            if effective_bands.is_empty() {
                self.fir_active.prime_identity_delay(
                    &self.dry_delay_l,
                    &self.dry_delay_r,
                    self.dry_delay_pos,
                );
                self.xfade_warmup = 0;
                self.xfade_remaining = 0;
            } else {
                self.xfade_warmup = FIR_DELAY_SAMPLES;
                self.xfade_remaining = self.xfade_total;
            }
            self.active_bands = effective_bands;
        } else if bands_changed {
            // FIR latency domain is latched active: toggling fir_enabled false transitions
            // smoothly to a live identity path of the same length (never skips or drops/duplicates
            // impulses), and toggling back true crossfades back into the active FIR kernel.
            if self.xfade_warmup == 0 {
                std::mem::swap(&mut self.fir_active, &mut self.fir_prev);
            }
            let is_identity = effective_bands.is_empty();
            self.fir_active
                .update_kernel(&effective_bands, self.capture_rate as f64);
            if is_identity {
                // Pre-fill identity delay ring from dry delay ring so active -> identity is
                // instantly phase-locked with zero warmup silence and zero comb filtering.
                self.fir_active.prime_identity_delay(
                    &self.dry_delay_l,
                    &self.dry_delay_r,
                    self.dry_delay_pos,
                );
                // dry_delay holds un-preamped samples, so match newly pushed identity inputs immediately.
                self.current_preamp_lin = self.target_preamp_lin;
                self.xfade_warmup = 0;
            } else {
                self.xfade_warmup = FIR_DELAY_SAMPLES;
            }
            self.active_bands = effective_bands;
            self.xfade_remaining = self.xfade_total;
        }

        self.target_ab_gain_lin = Self::compute_ab_gain_lin(
            self.ab_bypass,
            self.fir_enabled,
            &self.active_bands,
            effective_preamp_db,
            self.capture_rate as f64,
        );
    }

    #[inline]
    fn push_input_sample(&mut self, raw_l: f64, raw_r: f64) {
        // Advance the pre-allocated stereo dry delay ring every sample so A/B bypass
        // toggles stay warm and exactly time-aligned with the FIR path.
        let delayed_l = self.dry_delay_l[self.dry_delay_pos];
        let delayed_r = self.dry_delay_r[self.dry_delay_pos];
        self.dry_delay_l[self.dry_delay_pos] = raw_l;
        self.dry_delay_r[self.dry_delay_pos] = raw_r;
        self.dry_delay_pos += 1;
        if self.dry_delay_pos == FIR_DELAY_SAMPLES {
            self.dry_delay_pos = 0;
        }

        if self.fir_latency_active {
            self.dry_buf_l.push(delayed_l);
            self.dry_buf_r.push(delayed_r);
        } else {
            self.dry_buf_l.push(raw_l);
            self.dry_buf_r.push(raw_r);
        }

        // Keep the FIR pipeline running continuously even during A/B bypass so returning
        // to processed audio is instantaneous, phase-aligned, and dropout-free.
        self.current_preamp_lin = self.preamp_smooth_coeff * self.current_preamp_lin
            + (1.0 - self.preamp_smooth_coeff) * self.target_preamp_lin;
        let mut l = raw_l * self.current_preamp_lin;
        let mut r = raw_r * self.current_preamp_lin;

        if self.fir_latency_active {
            if self.xfade_warmup > 0 {
                // Fill fir_active's FIR pipeline while outputting 100% fir_prev.
                let (prev_l, prev_r) = self.fir_prev.process_sample(l, r);
                let _ = self.fir_active.process_sample(l, r);
                l = prev_l;
                r = prev_r;
                self.xfade_warmup -= 1;
            } else if self.xfade_remaining > 0 {
                let (act_l, act_r) = self.fir_active.process_sample(l, r);
                let (prev_l, prev_r) = self.fir_prev.process_sample(l, r);
                let t = 1.0 - (self.xfade_remaining as f64) / (self.xfade_total as f64);
                l = prev_l * (1.0 - t) + act_l * t;
                r = prev_r * (1.0 - t) + act_r * t;
                self.xfade_remaining -= 1;
            } else {
                (l, r) = self.fir_active.process_sample(l, r);
            }
        }
        self.buf_l.push(l);
        self.buf_r.push(r);
    }

    fn run_post_resampler<'a>(
        &'a mut self,
        telemetry: &AudioTelemetry,
    ) -> (&'a [f64], &'a [f64]) {
        let mut peak_l = 0.0_f64;
        let mut peak_r = 0.0_f64;
        let mut sum_sq_l = 0.0_f64;
        let mut sum_sq_r = 0.0_f64;

        let out_frames = self.resamp_l.len().min(self.dry_resamp_l.len());
        for i in 0..out_frames {
            let mut proc_l = self.resamp_l[i];
            let mut proc_r = self.resamp_r[i];

            // Blend crossfeed in and out over 20 ms: switching it in one sample is an audible click.
            self.crossfeed_mix = if self.crossfeed_enabled {
                (self.crossfeed_mix + self.crossfeed_mix_step).min(1.0)
            } else {
                (self.crossfeed_mix - self.crossfeed_mix_step).max(0.0)
            };
            if self.crossfeed_mix > 0.0 {
                let (wet_l, wet_r) = self.crossfeed.process_sample(proc_l, proc_r);
                if self.crossfeed_mix < 1.0 {
                    proc_l = proc_l * (1.0 - self.crossfeed_mix) + wet_l * self.crossfeed_mix;
                    proc_r = proc_r * (1.0 - self.crossfeed_mix) + wet_r * self.crossfeed_mix;
                } else {
                    (proc_l, proc_r) = (wet_l, wet_r);
                }
            }

            // Smooth exponential volume + gain boost + A/B auto-gain + A/B dry/wet mix ramp
            self.current_volume_lin = self.vol_smooth_coeff * self.current_volume_lin
                + (1.0 - self.vol_smooth_coeff) * self.target_volume_lin;
            self.current_boost_lin = self.vol_smooth_coeff * self.current_boost_lin
                + (1.0 - self.vol_smooth_coeff) * self.target_boost_lin;
            self.current_ab_gain_lin = self.vol_smooth_coeff * self.current_ab_gain_lin
                + (1.0 - self.vol_smooth_coeff) * self.target_ab_gain_lin;
            self.ab_mix = self.vol_smooth_coeff * self.ab_mix
                + (1.0 - self.vol_smooth_coeff) * self.target_ab_mix;

            let dry_l = self.dry_resamp_l[i] * self.current_ab_gain_lin;
            let dry_r = self.dry_resamp_r[i] * self.current_ab_gain_lin;

            let mut l = proc_l * (1.0 - self.ab_mix) + dry_l * self.ab_mix;
            let mut r = proc_r * (1.0 - self.ab_mix) + dry_r * self.ab_mix;

            let gain = self.current_volume_lin * self.current_boost_lin;
            l *= gain;
            r *= gain;

            if self.limiter_latency_active {
                (l, r) = self
                    .limiter
                    .process_sample_with_bypass(l, r, self.limiter_enabled);
            }

            self.resamp_l[i] = l;
            self.resamp_r[i] = r;

            peak_l = peak_l.max(l.abs());
            peak_r = peak_r.max(r.abs());
            sum_sq_l += l * l;
            sum_sq_r += r * r;
        }

        if out_frames > 0 {
            self.total_out_frames = self.total_out_frames.saturating_add(out_frames as u64);
            let inv = 1.0 / (out_frames as f64);
            let rms_l = (sum_sq_l * inv).sqrt() as f32;
            let rms_r = (sum_sq_r * inv).sqrt() as f32;
            telemetry.update(peak_l as f32, peak_r as f32, rms_l, rms_r);
            if self.spectrum.push_stereo(
                &self.resamp_l[..out_frames],
                &self.resamp_r[..out_frames],
                &mut self.spectrum_bins,
            ) {
                telemetry.update_spectrum(&self.spectrum_bins);
            }
        }

        (&self.resamp_l[..out_frames], &self.resamp_r[..out_frames])
    }

    fn run_resampler_and_post<'a>(
        &'a mut self,
        telemetry: &AudioTelemetry,
    ) -> (&'a [f64], &'a [f64]) {
        if self.resampler.is_passthrough() {
            self.resamp_l.clear();
            self.resamp_r.clear();
            self.resamp_l.extend_from_slice(&self.buf_l);
            self.resamp_r.extend_from_slice(&self.buf_r);
            self.dry_resamp_l.clear();
            self.dry_resamp_r.clear();
            self.dry_resamp_l.extend_from_slice(&self.dry_buf_l);
            self.dry_resamp_r.extend_from_slice(&self.dry_buf_r);
        } else {
            self.resampler
                .process_stereo(&self.buf_l, &self.buf_r, &mut self.resamp_l, &mut self.resamp_r);
            self.dry_resampler.process_stereo(
                &self.dry_buf_l,
                &self.dry_buf_r,
                &mut self.dry_resamp_l,
                &mut self.dry_resamp_r,
            );
        }

        self.run_post_resampler(telemetry)
    }

    /// Processes stereo `f32` interleaved frames captured from Windows into stereo `f64` frames
    /// at `output_rate`. Results are returned as slices `(&[f64], &[f64])` ready for quantization.
    pub fn process_frames<'a>(
        &'a mut self,
        interleaved_in: &[f32],
        telemetry: &AudioTelemetry,
    ) -> (&'a [f64], &'a [f64]) {
        self.buf_l.clear();
        self.buf_r.clear();
        self.dry_buf_l.clear();
        self.dry_buf_r.clear();

        let pairs = interleaved_in.as_chunks::<2>().0;
        self.total_in_frames = self.total_in_frames.saturating_add(pairs.len() as u64);
        for pair in pairs {
            self.push_input_sample(pair[0] as f64, pair[1] as f64);
        }

        self.run_resampler_and_post(telemetry)
    }

    /// Processes native stereo `f64` frames directly without `f64 -> f32 -> f64` precision loss.
    /// Pre-allocated scratch buffers ensure zero heap allocations in steady state.
    pub fn process_frames_f64<'a>(
        &'a mut self,
        in_l: &[f64],
        in_r: &[f64],
        telemetry: &AudioTelemetry,
    ) -> (&'a [f64], &'a [f64]) {
        self.buf_l.clear();
        self.buf_r.clear();
        self.dry_buf_l.clear();
        self.dry_buf_r.clear();

        let frames = in_l.len().min(in_r.len());
        self.total_in_frames = self.total_in_frames.saturating_add(frames as u64);
        for (&l, &r) in in_l.iter().zip(in_r.iter()) {
            self.push_input_sample(l, r);
        }

        self.run_resampler_and_post(telemetry)
    }

    /// Flushes all 3 latency stages (FIR -> resampler -> limiter) cleanly at EOF and runs
    /// post-resampler stages (crossfeed, volume/A-B ramp, limiter, telemetry), trimming any
    /// excess trailing padding beyond `expected_total_out`.
    pub fn flush_tail<'a>(
        &'a mut self,
        telemetry: &AudioTelemetry,
    ) -> (&'a [f64], &'a [f64]) {
        if self.total_in_frames == 0 {
            self.resamp_l.clear();
            self.resamp_r.clear();
            return (&self.resamp_l, &self.resamp_r);
        }

        self.flush_l.clear();
        self.flush_r.clear();
        self.flush_dry_l.clear();
        self.flush_dry_r.clear();

        // Stage (a): Drain FIR delay line (if active) through resampler into flush buffers.
        if self.fir_latency_active {
            self.buf_l.clear();
            self.buf_r.clear();
            self.dry_buf_l.clear();
            self.dry_buf_r.clear();
            for _ in 0..FIR_DELAY_SAMPLES {
                self.push_input_sample(0.0, 0.0);
            }
            if self.resampler.is_passthrough() {
                self.flush_l.extend_from_slice(&self.buf_l);
                self.flush_r.extend_from_slice(&self.buf_r);
                self.flush_dry_l.extend_from_slice(&self.dry_buf_l);
                self.flush_dry_r.extend_from_slice(&self.dry_buf_r);
            } else {
                self.resampler.process_stereo(
                    &self.buf_l,
                    &self.buf_r,
                    &mut self.resamp_l,
                    &mut self.resamp_r,
                );
                self.dry_resampler.process_stereo(
                    &self.dry_buf_l,
                    &self.dry_buf_r,
                    &mut self.dry_resamp_l,
                    &mut self.dry_resamp_r,
                );
                self.flush_l.extend_from_slice(&self.resamp_l);
                self.flush_r.extend_from_slice(&self.resamp_r);
                self.flush_dry_l.extend_from_slice(&self.dry_resamp_l);
                self.flush_dry_r.extend_from_slice(&self.dry_resamp_r);
            }
        }

        // Stage (b): Drain resampler & dry_resampler internal overlap buffers.
        self.resampler.flush(&mut self.resamp_l, &mut self.resamp_r);
        self.dry_resampler
            .flush(&mut self.dry_resamp_l, &mut self.dry_resamp_r);
        self.flush_l.extend_from_slice(&self.resamp_l);
        self.flush_r.extend_from_slice(&self.resamp_r);
        self.flush_dry_l.extend_from_slice(&self.dry_resamp_l);
        self.flush_dry_r.extend_from_slice(&self.dry_resamp_r);

        // Stage (c): Drain limiter lookahead delay line (if active).
        if self.limiter_latency_active {
            let lim_delay = self.limiter.delay_samples();
            self.flush_l
                .resize(self.flush_l.len().saturating_add(lim_delay), 0.0);
            self.flush_r
                .resize(self.flush_r.len().saturating_add(lim_delay), 0.0);
            self.flush_dry_l
                .resize(self.flush_dry_l.len().saturating_add(lim_delay), 0.0);
            self.flush_dry_r
                .resize(self.flush_dry_r.len().saturating_add(lim_delay), 0.0);
        }

        // Stage (e): Trim excess trailing padding beyond expected_total_out.
        let expected_total_out = if self.capture_rate > 0 {
            ((self.total_in_frames as f64) * (self.output_rate as f64)
                / (self.capture_rate as f64))
                .round() as u64
        } else {
            self.total_in_frames
        } + (self.latency_samples() as u64);
        let max_tail = expected_total_out.saturating_sub(self.total_out_frames) as usize;
        let avail = self
            .flush_l
            .len()
            .min(self.flush_r.len())
            .min(self.flush_dry_l.len())
            .min(self.flush_dry_r.len());
        let keep = avail.min(max_tail);

        // Stage (d): Copy trimmed flush buffers into resamp buffers and run post-resampler stages.
        self.resamp_l.clear();
        self.resamp_r.clear();
        self.dry_resamp_l.clear();
        self.dry_resamp_r.clear();
        self.resamp_l.extend_from_slice(&self.flush_l[..keep]);
        self.resamp_r.extend_from_slice(&self.flush_r[..keep]);
        self.dry_resamp_l
            .extend_from_slice(&self.flush_dry_l[..keep]);
        self.dry_resamp_r
            .extend_from_slice(&self.flush_dry_r[..keep]);
        self.run_post_resampler(telemetry)
    }

    #[inline]
    fn tpdf_noise(&mut self) -> f64 {
        if !self.dither_enabled {
            return 0.0;
        }
        let r1: f64 = self.rng.gen();
        let r2: f64 = self.rng.gen();
        r1 - r2
    }

    /// Quantizes one `f64` sample in `[-1.0, 1.0]` with TPDF dither into a signed 24-bit integer
    /// (range `[-8388608, 8388607]`) stored inside `i32` shifted left by 8 bits (24-in-32 WASAPI PCM).
    /// Scales by `2^23 = 8_388_608.0` to match standard signed-integer normalization.
    #[inline]
    pub fn quantize_24_in_32(&mut self, sample: f64) -> i32 {
        const SCALE: f64 = 8_388_608.0; // 2^23
        let dither = self.tpdf_noise();
        let scaled = (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-8_388_608.0, 8_388_607.0) as i32;
        scaled << 8
    }

    /// Quantizes one `f64` sample with TPDF dither into signed 24-bit integer in `[-8388608, 8388607]`.
    #[inline]
    pub fn quantize_24_raw(&mut self, sample: f64) -> i32 {
        const SCALE: f64 = 8_388_608.0; // 2^23
        let dither = self.tpdf_noise();
        (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-8_388_608.0, 8_388_607.0) as i32
    }

    #[inline]
    pub fn quantize_32(&mut self, sample: f64) -> i32 {
        const SCALE: f64 = 2_147_483_648.0; // 2^31
        let dither = self.tpdf_noise();
        (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32
    }

    #[inline]
    pub fn quantize_16(&mut self, sample: f64) -> i16 {
        const SCALE: f64 = 32_768.0; // 2^15
        let dither = self.tpdf_noise();
        (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-32_768.0, 32_767.0) as i16
    }

    /// Writes `frames` stereo samples from `out_l`/`out_r` into `dst_bytes` according to `quant`.
    pub fn write_pcm_bytes(
        &mut self,
        out_l: &[f64],
        out_r: &[f64],
        quant: SampleQuantization,
        dst_bytes: &mut [u8],
    ) {
        let frames = out_l.len().min(out_r.len());
        match quant {
            SampleQuantization::Pcm24In32 => {
                for i in 0..frames {
                    let ql = self.quantize_24_in_32(out_l[i]).to_le_bytes();
                    let qr = self.quantize_24_in_32(out_r[i]).to_le_bytes();
                    let off = i * 8;
                    dst_bytes[off..off + 4].copy_from_slice(&ql);
                    dst_bytes[off + 4..off + 8].copy_from_slice(&qr);
                }
            }
            SampleQuantization::Pcm24Packed => {
                for i in 0..frames {
                    let ql = self.quantize_24_raw(out_l[i]).to_le_bytes();
                    let qr = self.quantize_24_raw(out_r[i]).to_le_bytes();
                    let off = i * 6;
                    dst_bytes[off..off + 3].copy_from_slice(&ql[0..3]);
                    dst_bytes[off + 3..off + 6].copy_from_slice(&qr[0..3]);
                }
            }
            SampleQuantization::Pcm32 => {
                for i in 0..frames {
                    let ql = self.quantize_32(out_l[i]).to_le_bytes();
                    let qr = self.quantize_32(out_r[i]).to_le_bytes();
                    let off = i * 8;
                    dst_bytes[off..off + 4].copy_from_slice(&ql);
                    dst_bytes[off + 4..off + 8].copy_from_slice(&qr);
                }
            }
            SampleQuantization::Pcm16 => {
                for i in 0..frames {
                    let ql = self.quantize_16(out_l[i]).to_le_bytes();
                    let qr = self.quantize_16(out_r[i]).to_le_bytes();
                    let off = i * 4;
                    dst_bytes[off..off + 2].copy_from_slice(&ql);
                    dst_bytes[off + 2..off + 4].copy_from_slice(&qr);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tpdf_dither_24_in_32_bounds() {
        let settings = DspSettings::default();
        let mut pipe = DspPipeline::new(48000, 48000, &settings);

        for &sample in &[-1.5_f64, -1.0, -0.5, 0.0, 0.5, 1.0, 1.5] {
            for _ in 0..200 {
                let q = pipe.quantize_24_in_32(sample);
                assert_eq!(q & 0xFF, 0, "Lower 8 bits must be zero for 24-in-32 PCM");
                let top24 = q >> 8;
                assert!((-8_388_608..=8_388_607).contains(&top24));
            }
        }
    }

    #[test]
    fn test_full_pipeline_passthrough_and_telemetry() {
        let settings = DspSettings {
            volume_percent: 100.0,
            preamp_db: 0.0,
            fir_eq_enabled: false,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        let input: Vec<f32> = (0..1024).flat_map(|_| [0.5_f32, -0.5_f32]).collect();
        let (out_l, out_r) = pipe.process_frames(&input, &telem);
        assert_eq!(out_l.len(), 1024);
        assert_eq!(out_r.len(), 1024);
        let (pl, pr, _, _, _) = telem.snapshot();
        assert!(pl > 0.4 && pr > 0.4);
    }

    #[test]
    fn test_gain_boost_amplifies_quiet_and_limiter_clamps_loud() {
        let settings = DspSettings {
            preset: EqPreset::Custom,
            volume_percent: 100.0,
            gain_boost_db: 6.0,
            preamp_db: 0.0,
            fir_eq_enabled: false,
            limiter_enabled: true,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        // Quiet -20 dBFS (0.1 amplitude) boosted by +6 dB (~2x => ~0.1995)
        let quiet_in: Vec<f32> = (0..1024).flat_map(|_| [0.1_f32, -0.1_f32]).collect();
        let (ql, qr) = pipe.process_frames(&quiet_in, &telem);
        let max_q = ql
            .iter()
            .chain(qr.iter())
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            (max_q - 0.1995).abs() < 0.02,
            "Expected +6dB quiet boost ~0.1995, got {max_q}"
        );

        // Loud 0.8 amplitude boosted by +6 dB (~1.6) must be clamped below -0.3 dBTP (~0.966)
        let ceiling = 10.0_f64.powf(-0.3 / 20.0);
        let loud_in: Vec<f32> = (0..2048).flat_map(|_| [0.8_f32, -0.8_f32]).collect();
        let (ll, lr) = pipe.process_frames(&loud_in, &telem);
        let max_l = ll
            .iter()
            .chain(lr.iter())
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            max_l <= ceiling + 1e-9,
            "Limiter failed to clamp boosted loud signal: max_l={max_l}, ceiling={ceiling}"
        );
    }

    #[test]
    fn test_apply_settings_volume_boost_toggle_preserves_fir_state() {
        let sr = 48000.0_f64;
        let mut settings = DspSettings {
            bass_db: 2.0,
            vocal_db: 1.5,
            treble_db: 1.5,
            fir_eq_enabled: true,
            crossfeed_enabled: false,
            limiter_enabled: true,
            dither_enabled: false,
            volume_percent: 80.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        let mut sample_idx = 0usize;
        let mut make_sine_block = |frames: usize| -> Vec<f32> {
            let mut out = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                let s = (0.5 * (2.0 * std::f64::consts::PI * 1000.0 * (sample_idx as f64) / sr).sin()) as f32;
                out.push(s);
                out.push(s);
                sample_idx += 1;
            }
            out
        };

        // Prime 4096-tap FIR convolver into steady state (16 blocks x 512 frames = 8192 frames)
        for _ in 0..16 {
            let block = make_sine_block(512);
            let _ = pipe.process_frames(&block, &telem);
        }

        // Update volume, gain boost, and non-EQ toggles without changing tone/EQ bands
        settings.volume_percent = 95.0;
        settings.gain_boost_db = 3.0;
        settings.crossfeed_enabled = true;
        settings.limiter_enabled = false;
        settings.dither_enabled = true;
        pipe.apply_settings(&settings, false);

        // If FIR state had been reset, the next 2048 samples (4 blocks) would output strictly 0.0.
        for block_idx in 0..8 {
            let block = make_sine_block(512);
            let (out_l, out_r) = pipe.process_frames(&block, &telem);
            let max_abs = out_l
                .iter()
                .chain(out_r.iter())
                .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            let rms = (out_l.iter().map(|&v| v * v).sum::<f64>() / (out_l.len() as f64)).sqrt();
            assert!(
                max_abs > 0.05 && rms > 0.03,
                "Unexpected FIR dropout on block {block_idx}: max_abs={max_abs}, rms={rms}"
            );
        }
    }

    #[test]
    fn test_zero_click_fir_crossfade() {
        let sr = 48000.0_f64;
        let mut settings = DspSettings {
            bass_db: 4.0,
            vocal_db: 2.0,
            treble_db: 2.0,
            fir_eq_enabled: true,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        let mut sample_idx = 0usize;
        let mut make_sine_block = |frames: usize| -> Vec<f32> {
            let mut out = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                let s = (0.4 * (2.0 * std::f64::consts::PI * 1000.0 * (sample_idx as f64) / sr).sin()) as f32;
                out.push(s);
                out.push(s);
                sample_idx += 1;
            }
            out
        };

        // Prime active FIR convolver into steady state and record steady-state RMS
        let mut prev_last = 0.0_f64;
        let mut steady_rms = 0.0_f64;
        for _ in 0..16 {
            let block = make_sine_block(512);
            let (out_l, _) = pipe.process_frames(&block, &telem);
            prev_last = *out_l.last().unwrap();
            steady_rms = (out_l.iter().map(|&v| v * v).sum::<f64>() / (out_l.len() as f64)).sqrt();
        }
        assert!(steady_rms > 0.2, "Expected steady-state RMS > 0.2, got {steady_rms}");

        // Switch from boosted tone to flat (identity) — no warmup needed, crossfade over 20ms (960 samples)
        settings.bass_db = 0.0;
        settings.vocal_db = 0.0;
        settings.treble_db = 0.0;
        pipe.apply_settings(&settings, false);
        assert_eq!(pipe.xfade_warmup, 0);
        assert_eq!(pipe.xfade_remaining, 960);

        let mut max_delta = 0.0_f64;
        let mut last_sample = prev_last;
        for block_idx in 0..4 {
            let block = make_sine_block(512);
            let (out_l, out_r) = pipe.process_frames(&block, &telem);
            assert_eq!(out_l.len(), out_r.len());
            let block_rms = (out_l.iter().map(|&v| v * v).sum::<f64>() / (out_l.len() as f64)).sqrt();
            assert!(
                block_rms >= 0.5 * steady_rms,
                "Silence gap detected during non-empty->empty crossfade on block {block_idx}: rms={block_rms}, steady={steady_rms}"
            );
            for &s in out_l {
                assert!(s.is_finite(), "Non-finite sample during crossfade on block {block_idx}");
                let delta = (s - last_sample).abs();
                if delta > max_delta {
                    max_delta = delta;
                }
                last_sample = s;
            }
            steady_rms = block_rms;
        }
        assert_eq!(pipe.xfade_remaining, 0);
        assert!(
            max_delta < 0.15,
            "Click detected during FIR crossfade: max_delta={max_delta}"
        );

        // Now verify switching empty -> non-empty warms up fir_active for its whole latency while
        // outputting 100% fir_prev, then crossfades with zero silence gap and zero click.
        settings.bass_db = -3.0;
        settings.treble_db = 3.0;
        pipe.apply_settings(&settings, false);
        assert_eq!(pipe.xfade_warmup, FIR_DELAY_SAMPLES);
        assert_eq!(pipe.xfade_remaining, 960);

        let mut max_delta2 = 0.0_f64;
        for block_idx in 0..12 {
            let block = make_sine_block(512);
            let (out_l, _) = pipe.process_frames(&block, &telem);
            let block_rms = (out_l.iter().map(|&v| v * v).sum::<f64>() / (out_l.len() as f64)).sqrt();
            assert!(
                block_rms >= 0.5 * steady_rms,
                "Silence gap detected during empty->non-empty crossfade on block {block_idx}: rms={block_rms}, steady={steady_rms}"
            );
            for &s in out_l {
                assert!(s.is_finite());
                let delta = (s - last_sample).abs();
                if delta > max_delta2 {
                    max_delta2 = delta;
                }
                last_sample = s;
            }
        }
        assert_eq!(pipe.xfade_warmup, 0);
        assert_eq!(pipe.xfade_remaining, 0);
        assert!(
            max_delta2 < 0.15,
            "Click detected during empty->non-empty FIR crossfade: max_delta2={max_delta2}"
        );

        // Finally verify switching non-empty -> non-empty warms up phase-aligned with zero gap/click.
        let mut prev_steady_rms = 0.0_f64;
        for _ in 0..4 {
            let block = make_sine_block(512);
            let (out_l, _) = pipe.process_frames(&block, &telem);
            last_sample = *out_l.last().unwrap();
            prev_steady_rms = (out_l.iter().map(|&v| v * v).sum::<f64>() / (out_l.len() as f64)).sqrt();
        }
        settings.bass_db = 4.0;
        settings.vocal_db = 1.5;
        settings.treble_db = 2.0;
        pipe.apply_settings(&settings, false);
        assert_eq!(pipe.xfade_warmup, FIR_DELAY_SAMPLES);
        assert_eq!(pipe.xfade_remaining, 960);

        let mut max_delta3 = 0.0_f64;
        for block_idx in 0..12 {
            let block = make_sine_block(512);
            let (out_l, _) = pipe.process_frames(&block, &telem);
            let block_rms = (out_l.iter().map(|&v| v * v).sum::<f64>() / (out_l.len() as f64)).sqrt();
            assert!(
                block_rms >= 0.5 * prev_steady_rms,
                "Silence gap detected during non-empty->non-empty crossfade on block {block_idx}: rms={block_rms}, steady={prev_steady_rms}"
            );
            for &s in out_l {
                assert!(s.is_finite());
                let delta = (s - last_sample).abs();
                if delta > max_delta3 {
                    max_delta3 = delta;
                }
                last_sample = s;
            }
        }
        assert_eq!(pipe.xfade_warmup, 0);
        assert_eq!(pipe.xfade_remaining, 0);
        assert!(
            max_delta3 < 0.15,
            "Click detected during non-empty->non-empty FIR crossfade: max_delta3={max_delta3}"
        );
    }

    #[test]
    fn test_dynamic_loudness_iso226_low_vs_high_volume() {
        let mut low = DspSettings {
            loudness_enabled: true,
            volume_percent: 25.0,
            ..DspSettings::default()
        };
        let low_bands = low.active_combined_bands();
        assert_eq!(low_bands.len(), 2, "Expected LowShelf + HighShelf ISO 226 bands at low volume");
        assert!(low_bands[0].gain_db > 0.0 && low_bands[1].gain_db > 0.0);

        // Lower volume should apply strictly stronger compensation
        low.volume_percent = 60.0;
        let mid_bands = low.active_combined_bands();
        assert_eq!(mid_bands.len(), 2);
        assert!(low_bands[0].gain_db > mid_bands[0].gain_db);
        assert!(low_bands[1].gain_db > mid_bands[1].gain_db);

        // High volume (>= 85%) should apply zero ISO 226 loudness compensation
        low.volume_percent = 90.0;
        let high_bands = low.active_combined_bands();
        assert!(
            high_bands.is_empty(),
            "Expected no ISO 226 bands at high volume, got {high_bands:?}"
        );

        // Disabled loudness must remain flat even at low volume
        low.loudness_enabled = false;
        low.volume_percent = 20.0;
        assert!(low.active_combined_bands().is_empty());
    }

    #[test]
    fn test_ab_bypass_auto_gain() {
        let mut settings = DspSettings {
            bass_db: 6.0,
            vocal_db: 4.0,
            treble_db: 4.0,
            fir_eq_enabled: true,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let bands = settings.active_combined_bands();
        let expected_db = estimate_auto_gain_db(&bands, 48000.0);
        assert!(
            expected_db > 0.5,
            "Expected positive auto-gain for boosted tone bands, got {expected_db}"
        );
        let expected_lin = 10.0_f64.powf(expected_db / 20.0);

        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        // Enable A/B bypass: FIR must be skipped and auto-gain smoothly ramped to expected_lin
        settings.ab_bypass = true;
        pipe.apply_settings(&settings, false);
        assert!((pipe.target_ab_gain_lin - expected_lin).abs() < 1e-9);

        let input: Vec<f32> = (0..4096).flat_map(|_| [0.1_f32, -0.1_f32]).collect();
        let _ = pipe.process_frames(&input, &telem);
        let (out_l, out_r) = pipe.process_frames(&input, &telem);
        let peak_l = out_l.iter().fold(0.0_f64, |a, &b| a.max(b.abs()));
        let peak_r = out_r.iter().fold(0.0_f64, |a, &b| a.max(b.abs()));
        let expected_peak = 0.1 * expected_lin;
        assert!(
            (peak_l - expected_peak).abs() < 0.01 && (peak_r - expected_peak).abs() < 0.01,
            "Expected bypassed peak ~{expected_peak}, got L={peak_l}, R={peak_r}"
        );

        // Disable A/B bypass: target_ab_gain_lin resets to 1.0
        settings.ab_bypass = false;
        pipe.apply_settings(&settings, false);
        assert!((pipe.target_ab_gain_lin - 1.0).abs() < 1e-9);
    }

    #[test]
    fn test_ab_bypass_bypasses_crossfeed_and_is_time_aligned() {
        let sr = 48000.0_f64;

        // 1. Verify Bs2bCrossfeed is completely bypassed when ab_bypass = true
        let mut settings = DspSettings {
            bass_db: 4.0,
            fir_eq_enabled: true,
            crossfeed_enabled: true,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        let mut sample_idx = 0usize;
        let mut make_hard_left_block = |frames: usize| -> Vec<f32> {
            let mut out = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                let l = (0.5 * (2.0 * std::f64::consts::PI * 500.0 * (sample_idx as f64) / sr).sin()) as f32;
                out.push(l);
                out.push(0.0);
                sample_idx += 1;
            }
            out
        };

        // Prime processed path (FIR + crossfeed)
        let mut proc_rms_r = 0.0_f64;
        for _ in 0..16 {
            let block = make_hard_left_block(512);
            let (_, out_r) = pipe.process_frames(&block, &telem);
            proc_rms_r = (out_r.iter().map(|&v| v * v).sum::<f64>() / (out_r.len() as f64)).sqrt();
        }
        assert!(
            proc_rms_r > 0.02,
            "Expected audible crossfeed bleed on R channel before A/B bypass, got rms_r={proc_rms_r}"
        );

        // Engage A/B bypass and allow 15ms ab_mix ramp to fully settle (~213 ms = 20 x 512 frames)
        settings.ab_bypass = true;
        pipe.apply_settings(&settings, false);
        let mut bypass_peak_l = 0.0_f64;
        let mut bypass_peak_r = 0.0_f64;
        for _ in 0..20 {
            let block = make_hard_left_block(512);
            let (out_l, out_r) = pipe.process_frames(&block, &telem);
            bypass_peak_l = out_l.iter().fold(0.0_f64, |a, &b| a.max(b.abs()));
            bypass_peak_r = out_r.iter().fold(0.0_f64, |a, &b| a.max(b.abs()));
        }
        assert!(
            bypass_peak_l > 0.3,
            "Expected strong L channel during A/B bypass, got {bypass_peak_l}"
        );
        assert!(
            bypass_peak_r < 1e-4,
            "Expected crossfeed to be bypassed on R channel during A/B bypass, got peak_r={bypass_peak_r}"
        );

        // 2. Verify exact time alignment between FIR path and A/B bypassed dry delay ring
        let impulse_settings = DspSettings {
            fir_eq_enabled: true,
            use_autoeq: true,
            custom_bands: vec![EqBand {
                freq_hz: 1000.0,
                gain_db: 3.0,
                q: 1.0,
                filter_type: fir_eq::FilterType::Peaking,
            }],
            preamp_db: 0.0,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let mut bypassed_settings = impulse_settings.clone();
        bypassed_settings.ab_bypass = true;

        let mut pipe_wet = DspPipeline::new(48000, 48000, &impulse_settings);
        let mut pipe_dry = DspPipeline::new(48000, 48000, &bypassed_settings);

        let impulse_pos = 500usize;
        let total_frames = 8192usize;
        let mut wet_out = Vec::with_capacity(total_frames);
        let mut dry_out = Vec::with_capacity(total_frames);
        let mut pos = 0usize;
        while pos < total_frames {
            let chunk = 512.min(total_frames - pos);
            let mut input = vec![0.0_f32; chunk * 2];
            if impulse_pos >= pos && impulse_pos < pos + chunk {
                let off = (impulse_pos - pos) * 2;
                input[off] = 0.5;
                input[off + 1] = 0.5;
            }
            let (wl, _) = pipe_wet.process_frames(&input, &telem);
            let (dl, _) = pipe_dry.process_frames(&input, &telem);
            wet_out.extend_from_slice(wl);
            dry_out.extend_from_slice(dl);
            pos += chunk;
        }

        let wet_peak_idx = wet_out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
            .unwrap()
            .0;
        let dry_peak_idx = dry_out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
            .unwrap()
            .0;

        assert_eq!(
            dry_peak_idx,
            impulse_pos + FIR_DELAY_SAMPLES,
            "Dry delay ring peak misaligned: expected {}, got {}",
            impulse_pos + FIR_DELAY_SAMPLES,
            dry_peak_idx
        );
        assert_eq!(
            wet_peak_idx, dry_peak_idx,
            "A/B bypass not time-aligned with FIR path: wet_peak_idx={wet_peak_idx}, dry_peak_idx={dry_peak_idx}"
        );
    }

    #[test]
    fn test_loudness_85_percent_crossing_no_dip() {
        // Exact Codex repro: 48 kHz, 1001.953125 Hz AND 997 Hz, volume 85% -> 84.99% and back,
        // Loudness + FIR ON, limiter/crossfeed/dither OFF. Verify min 2ms RMS drop < 0.5 dB.
        let sr = 48000.0_f64;
        for &freq in &[1001.953125_f64, 997.0_f64] {
            for &(start_vol, end_vol) in &[(85.0_f32, 84.99_f32), (84.99_f32, 85.0_f32)] {
                let mut settings = DspSettings {
                    loudness_enabled: true,
                    fir_eq_enabled: true,
                    crossfeed_enabled: false,
                    limiter_enabled: false,
                    dither_enabled: false,
                    volume_percent: start_vol,
                    gain_boost_db: 0.0,
                    ..DspSettings::default()
                };
                let mut pipe = DspPipeline::new(48000, 48000, &settings);
                let telem = AudioTelemetry::default();
                let mut all_out = Vec::with_capacity(64000);
                let mut pos = 0usize;

                while pos < 48000 {
                    let chunk = 512.min(48000 - pos);
                    let mut input = Vec::with_capacity(chunk * 2);
                    for k in 0..chunk {
                        let s = (0.5 * (2.0 * std::f64::consts::PI * freq * ((pos + k) as f64) / sr).sin()) as f32;
                        input.push(s);
                        input.push(s);
                    }
                    let (ol, _) = pipe.process_frames(&input, &telem);
                    all_out.extend_from_slice(ol);
                    pos += chunk;
                }

                let ref_rms = (all_out[36000..48000].iter().map(|&v| v * v).sum::<f64>() / 12000.0).sqrt();

                settings.volume_percent = end_vol;
                pipe.apply_settings(&settings, false);

                while pos < 60000 {
                    let chunk = 512.min(60000 - pos);
                    let mut input = Vec::with_capacity(chunk * 2);
                    for k in 0..chunk {
                        let s = (0.5 * (2.0 * std::f64::consts::PI * freq * ((pos + k) as f64) / sr).sin()) as f32;
                        input.push(s);
                        input.push(s);
                    }
                    let (ol, _) = pipe.process_frames(&input, &telem);
                    all_out.extend_from_slice(ol);
                    pos += chunk;
                }

                // Measure minimum 2 ms (96-sample) RMS window after crossing 85%
                let mut min_rms = f64::MAX;
                for win in all_out[48000..60000].as_chunks::<96>().0 {
                    let r = (win.iter().map(|&v| v * v).sum::<f64>() / 96.0).sqrt();
                    if r < min_rms {
                        min_rms = r;
                    }
                }
                let dip_db = 20.0 * (min_rms / ref_rms).max(1e-12).log10();
                assert!(
                    dip_db > -0.5,
                    "Dip detected crossing {start_vol}%->{end_vol}% at {freq} Hz: {dip_db:+.2} dB"
                );
            }
        }
    }

    #[test]
    fn test_pcm24_random_null_exact_zero_lsb() {
        let settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);

        // Deterministic PRNG covering 96,000 random signed 24-bit codes + boundary cases
        let mut rng = SmallRng::seed_from_u64(45);
        let mut mismatches = 0usize;
        for i in 0..96000 {
            let code: i32 = match i {
                0 => -8_388_608,
                1 => 8_388_607,
                2 => 0,
                3 => 1,
                4 => -1,
                _ => rng.gen_range(-8_388_608..=8_388_607),
            };
            let normalized = (code as f64) / 8_388_608.0;
            let q24_in_32 = pipe.quantize_24_in_32(normalized) >> 8;
            let q24_raw = pipe.quantize_24_raw(normalized);
            if q24_in_32 != code || q24_raw != code {
                mismatches += 1;
            }
        }
        assert_eq!(
            mismatches, 0,
            "PCM24 quantization round-trip had {mismatches}/96000 mismatched samples"
        );

        // Also check PCM16 & PCM32 boundary saturation
        assert_eq!(pipe.quantize_16(-1.0), -32_768);
        assert_eq!(pipe.quantize_16(1.0), 32_767);
        assert_eq!(pipe.quantize_16(0.0), 0);
        assert_eq!(pipe.quantize_32(-1.0), i32::MIN);
        assert_eq!(pipe.quantize_32(1.0), i32::MAX);
        assert_eq!(pipe.quantize_32(0.0), 0);
    }

    #[test]
    fn test_fir_toggle_off_silence_on_no_stale_replay() {
        let sr = 48000.0_f64;
        let freq = 997.0_f64;
        let mut settings = DspSettings {
            bass_db: 3.0,
            fir_eq_enabled: true,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        // 1. Feed 48000 samples (1.0 s) of 997 Hz tone at amplitude 0.5 with bass +3 dB.
        let mut pos = 0usize;
        let mut tone_rms = 0.0_f64;
        while pos < 48000 {
            let chunk = 512.min(48000 - pos);
            let mut input = Vec::with_capacity(chunk * 2);
            for k in 0..chunk {
                let s = (0.5 * (2.0 * std::f64::consts::PI * freq * ((pos + k) as f64) / sr).sin()) as f32;
                input.push(s);
                input.push(s);
            }
            let (ol, _) = pipe.process_frames(&input, &telem);
            tone_rms = (ol.iter().map(|&v| v * v).sum::<f64>() / (ol.len() as f64)).sqrt();
            pos += chunk;
        }
        assert!(tone_rms > 0.2, "Expected active tone output, got rms={tone_rms}");

        // 2. Switch to silence and disable FIR for 14400 samples (0.3 s).
        settings.fir_eq_enabled = false;
        pipe.apply_settings(&settings, false);
        let mut silence_pos = 0usize;
        let silence_block = vec![0.0_f32; 512 * 2];
        while silence_pos < 14400 {
            let chunk = 512.min(14400 - silence_pos);
            let _ = pipe.process_frames(&silence_block[..chunk * 2], &telem);
            silence_pos += chunk;
        }

        // 3. Re-enable FIR while still feeding silence for 16384 samples -> zero stale replay.
        settings.fir_eq_enabled = true;
        pipe.apply_settings(&settings, false);
        let mut peak_after_reenable = 0.0_f64;
        let mut check_pos = 0usize;
        while check_pos < 16384 {
            let chunk = 512.min(16384 - check_pos);
            let (ol, or) = pipe.process_frames(&silence_block[..chunk * 2], &telem);
            for &v in ol.iter().chain(or.iter()) {
                assert!(v.is_finite(), "Non-finite sample after FIR re-enable on silence");
                peak_after_reenable = peak_after_reenable.max(v.abs());
            }
            check_pos += chunk;
        }
        assert!(
            peak_after_reenable < 1e-6,
            "Stale FIR audio replayed after silence: peak={peak_after_reenable}"
        );

        // 4. Toggling FIR off->on during continuous tone produces no NaN, explosion, or dropout.
        let mut tone_pipe = DspPipeline::new(48000, 48000, &settings);
        let mut sample_idx = 0usize;
        let mut make_tone = |frames: usize| -> Vec<f32> {
            let mut buf = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                let s = (0.5 * (2.0 * std::f64::consts::PI * freq * (sample_idx as f64) / sr).sin()) as f32;
                buf.push(s);
                buf.push(s);
                sample_idx += 1;
            }
            buf
        };
        for _ in 0..16 {
            let block = make_tone(512);
            let _ = tone_pipe.process_frames(&block, &telem);
        }
        settings.fir_eq_enabled = false;
        tone_pipe.apply_settings(&settings, false);
        for _ in 0..8 {
            let block = make_tone(512);
            let _ = tone_pipe.process_frames(&block, &telem);
        }
        settings.fir_eq_enabled = true;
        tone_pipe.apply_settings(&settings, false);
        let mut max_peak = 0.0_f64;
        let mut final_rms = 0.0_f64;
        for _ in 0..32 {
            let block = make_tone(512);
            let (ol, or) = tone_pipe.process_frames(&block, &telem);
            for &v in ol.iter().chain(or.iter()) {
                assert!(v.is_finite(), "Non-finite sample during live FIR off->on toggle");
                max_peak = max_peak.max(v.abs());
            }
            final_rms = (ol.iter().map(|&v| v * v).sum::<f64>() / (ol.len() as f64)).sqrt();
        }
        assert!(
            max_peak < 1.5,
            "Unexpected peak explosion during live FIR off->on toggle: max_peak={max_peak}"
        );
        assert!(
            final_rms > 0.2,
            "Unexpected low RMS after live FIR off->on toggle: final_rms={final_rms}"
        );
    }

    #[test]
    fn test_shared_dsp_control_version_no_lost_update() {
        let initial = DspSettings {
            volume_percent: 0.0,
            ..DspSettings::default()
        };
        let ctrl = SharedDspControl::new(initial);

        let (snap0, mut last_ver) = ctrl.snapshot_blocking();
        assert_eq!(last_ver, 1);
        assert_eq!(snap0.volume_percent, 0.0);
        assert!(ctrl.snapshot_if_changed(&mut last_ver).is_none());

        // Single update advances version and is visible via snapshot_if_changed.
        let s1 = DspSettings {
            volume_percent: 42.0,
            ..DspSettings::default()
        };
        ctrl.update_settings(s1);
        let got1 = ctrl.snapshot_if_changed(&mut last_ver).expect("expected update");
        assert_eq!(got1.volume_percent, 42.0);
        assert_eq!(last_ver, 2);
        assert!(ctrl.snapshot_if_changed(&mut last_ver).is_none());

        // Rapid updates while reader is busy coalesce cleanly to the latest value.
        for v in [10.0_f32, 20.0_f32, 77.0_f32] {
            ctrl.update_settings(DspSettings {
                volume_percent: v,
                ..DspSettings::default()
            });
        }
        let got2 = ctrl.snapshot_if_changed(&mut last_ver).expect("expected coalesced update");
        assert_eq!(got2.volume_percent, 77.0);
        assert_eq!(last_ver, 5);
        assert!(ctrl.snapshot_if_changed(&mut last_ver).is_none());

        // Concurrent writer/reader stress: reader never observes stale/regressing values and
        // always observes the final update after the writer completes.
        let ctrl_w = Arc::clone(&ctrl);
        let writer = std::thread::spawn(move || {
            for i in 1..=200 {
                ctrl_w.update_settings(DspSettings {
                    volume_percent: i as f32,
                    ..DspSettings::default()
                });
            }
        });

        let mut prev_vol = 0.0_f32;
        while !writer.is_finished() {
            if let Some(cfg) = ctrl.snapshot_if_changed(&mut last_ver) {
                assert!(
                    cfg.volume_percent >= prev_vol,
                    "Observed regressed setting: {} < {}",
                    cfg.volume_percent,
                    prev_vol
                );
                prev_vol = cfg.volume_percent;
            }
            std::thread::yield_now();
        }
        writer.join().unwrap();

        if let Some(cfg) = ctrl.snapshot_if_changed(&mut last_ver) {
            prev_vol = cfg.volume_percent;
        }
        assert_eq!(prev_vol, 200.0, "Lost final concurrent DSP setting update");
        assert_eq!(last_ver, 205);
        assert!(ctrl.snapshot_if_changed(&mut last_ver).is_none());
    }

    #[test]
    fn test_fir_toggle_impulse_no_duplicate_or_drop() {
        let mut settings = DspSettings {
            bass_db: 3.0,
            fir_eq_enabled: true,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        let total = 80000usize;
        // Goes in before the first toggle and comes out a while after its crossfade.
        let impulse1 = 50096 - FIR_DELAY_SAMPLES;
        let impulse2 = 60000usize;
        let mut out = Vec::with_capacity(total);

        let mut pos = 0usize;
        while pos < total {
            if pos == 48000 {
                settings.fir_eq_enabled = false;
                pipe.apply_settings(&settings, false);
            } else if pos == 62400 {
                settings.fir_eq_enabled = true;
                pipe.apply_settings(&settings, false);
            }

            // Split blocks cleanly at toggle points (48000, 62400) and chunk <= 512.
            let next_boundary = if pos < 48000 {
                48000
            } else if pos < 62400 {
                62400
            } else {
                total
            };
            let chunk = 512.min(next_boundary - pos);
            let mut input = vec![0.0_f32; chunk * 2];
            for imp in [impulse1, impulse2] {
                if imp >= pos && imp < pos + chunk {
                    let off = (imp - pos) * 2;
                    input[off] = 0.5;
                    input[off + 1] = 0.5;
                }
            }
            let (ol, _) = pipe.process_frames(&input, &telem);
            out.extend_from_slice(ol);
            pos += chunk;
        }

        let expected1 = impulse1 + FIR_DELAY_SAMPLES;
        let expected2 = impulse2 + FIR_DELAY_SAMPLES;

        assert!(
            (out[expected1] - 0.5).abs() < 1e-4,
            "Impulse 1 dropped or shifted: expected ~0.5 at {expected1}, got {}",
            out[expected1]
        );
        assert!(
            (out[expected2] - 0.5).abs() < 1e-4,
            "Impulse 2 dropped or shifted: expected ~0.5 at {expected2}, got {}",
            out[expected2]
        );

        let zero_lat_peak = out[impulse2 - 64..impulse2 + 512]
            .iter()
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            zero_lat_peak < 1e-6,
            "Duplicate zero-latency impulse leaked near {impulse2}: peak={zero_lat_peak}"
        );

        // No stray peaks anywhere outside the two exact delayed impulse positions.
        for (idx, &v) in out.iter().enumerate() {
            if idx != expected1 && idx != expected2 {
                assert!(
                    v.abs() < 1e-4,
                    "Unexpected stray peak at sample {idx}: {v} (expected only {expected1} and {expected2})"
                );
            }
        }
    }

    #[test]
    fn test_limiter_toggle_off_silence_on_no_stale_replay() {
        let sr = 48000.0_f64;
        let freq = 997.0_f64;
        let mut settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: true,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        // 1. Feed 48000 samples of 997 Hz amp 0.5 with limiter ON.
        let mut pos = 0usize;
        let mut tone_rms = 0.0_f64;
        while pos < 48000 {
            let chunk = 512.min(48000 - pos);
            let mut input = Vec::with_capacity(chunk * 2);
            for k in 0..chunk {
                let s = (0.5 * (2.0 * std::f64::consts::PI * freq * ((pos + k) as f64) / sr).sin()) as f32;
                input.push(s);
                input.push(s);
            }
            let (ol, _) = pipe.process_frames(&input, &telem);
            tone_rms = (ol.iter().map(|&v| v * v).sum::<f64>() / (ol.len() as f64)).sqrt();
            pos += chunk;
        }
        assert!(tone_rms > 0.2, "Expected active tone output, got rms={tone_rms}");

        // 2. Switch to silence and disable limiter for 14400 samples (0.3 s).
        settings.limiter_enabled = false;
        pipe.apply_settings(&settings, false);
        let silence_block = vec![0.0_f32; 512 * 2];
        let mut s_pos = 0usize;
        while s_pos < 14400 {
            let chunk = 512.min(14400 - s_pos);
            let _ = pipe.process_frames(&silence_block[..chunk * 2], &telem);
            s_pos += chunk;
        }

        // 3. Re-enable limiter while still silent -> zero stale 109-sample replay.
        settings.limiter_enabled = true;
        pipe.apply_settings(&settings, false);
        let mut peak_after_reenable = 0.0_f64;
        let mut c_pos = 0usize;
        while c_pos < 4096 {
            let chunk = 512.min(4096 - c_pos);
            let (ol, or) = pipe.process_frames(&silence_block[..chunk * 2], &telem);
            for &v in ol.iter().chain(or.iter()) {
                assert!(v.is_finite());
                peak_after_reenable = peak_after_reenable.max(v.abs());
            }
            c_pos += chunk;
        }
        assert!(
            peak_after_reenable < 1e-6,
            "Stale limiter audio replayed after silence: peak={peak_after_reenable}"
        );

        // 4. Impulse single-peak check across limiter off->on transition.
        let mut imp_settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: true,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut imp_pipe = DspPipeline::new(48000, 48000, &imp_settings);
        let total = 4096usize;
        let impulse_pos = 1000usize;
        let mut out = Vec::with_capacity(total);
        let mut ip = 0usize;
        while ip < total {
            if ip == 950 {
                imp_settings.limiter_enabled = false;
                imp_pipe.apply_settings(&imp_settings, false);
            } else if ip == 1050 {
                imp_settings.limiter_enabled = true;
                imp_pipe.apply_settings(&imp_settings, false);
            }
            let next_boundary = if ip < 950 {
                950
            } else if ip < 1050 {
                1050
            } else {
                total
            };
            let chunk = 256.min(next_boundary - ip);
            let mut input = vec![0.0_f32; chunk * 2];
            if impulse_pos >= ip && impulse_pos < ip + chunk {
                let off = (impulse_pos - ip) * 2;
                input[off] = 0.5;
                input[off + 1] = 0.5;
            }
            let (ol, _) = imp_pipe.process_frames(&input, &telem);
            out.extend_from_slice(ol);
            ip += chunk;
        }

        let peaks: Vec<usize> = out
            .iter()
            .enumerate()
            .filter_map(|(idx, &v)| (v.abs() > 0.1).then_some(idx))
            .collect();
        assert_eq!(
            peaks.len(),
            1,
            "Expected exactly 1 delayed impulse across limiter off->on, got peaks at {peaks:?}"
        );
        let delay = peaks[0] - impulse_pos;
        assert!(
            delay == 109,
            "Expected constant 109-sample limiter delay at 48 kHz, got {delay}"
        );
    }

    #[test]
    fn test_fixed_latency_first_enable_fir_and_limiter_no_jump() {
        let telem = AudioTelemetry::default();

        // 1. FIR starts false (flat EQ), impulse 0.5 at 60000, FIR enabled at 62400 ->
        //    single peak at 60000 + latency_samples(), NOT duplicated at 60000.
        let mut fir_settings = DspSettings {
            bass_db: 3.0,
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut fir_pipe = DspPipeline::new_fixed_latency(48000, 48000, &fir_settings);
        let lat = fir_pipe.latency_samples();
        assert_eq!(lat, FIR_DELAY_SAMPLES + 109);

        let total = 72000usize;
        let impulse_pos = 60000usize;
        let mut fir_out = Vec::with_capacity(total);
        let mut pos = 0usize;
        while pos < total {
            if pos == 62400 {
                fir_settings.fir_eq_enabled = true;
                fir_pipe.apply_settings(&fir_settings, false);
            }
            let next_boundary = if pos < 62400 { 62400 } else { total };
            let chunk = 512.min(next_boundary - pos);
            let mut input = vec![0.0_f32; chunk * 2];
            if impulse_pos >= pos && impulse_pos < pos + chunk {
                let off = (impulse_pos - pos) * 2;
                input[off] = 0.5;
                input[off + 1] = 0.5;
            }
            let (ol, _) = fir_pipe.process_frames(&input, &telem);
            fir_out.extend_from_slice(ol);
            pos += chunk;
        }

        let expected = impulse_pos + lat;
        assert!(
            (fir_out[expected] - 0.5).abs() < 1e-4,
            "Expected single impulse ~0.5 at {expected}, got {}",
            fir_out[expected]
        );
        let dup_peak = fir_out[impulse_pos - 64..impulse_pos + 512]
            .iter()
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            dup_peak < 1e-6,
            "Duplicate zero-latency impulse leaked near {impulse_pos}: peak={dup_peak}"
        );
        let peaks: Vec<usize> = fir_out
            .iter()
            .enumerate()
            .filter_map(|(idx, &v)| (v.abs() > 0.1).then_some(idx))
            .collect();
        assert_eq!(
            peaks,
            vec![expected],
            "Expected strictly 1 peak at {expected}, got {peaks:?}"
        );

        // 2. Limiter starts false, constant 0.2, limiter enabled at 62400 ->
        //    0 silent frames after 62400 (no 109-sample zero gap).
        let mut lim_settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let mut lim_pipe = DspPipeline::new_fixed_latency(48000, 48000, &lim_settings);
        let dc_block = vec![0.2_f32; 512 * 2];
        let mut lp = 0usize;
        while lp < 62400 {
            let chunk = 512.min(62400 - lp);
            let _ = lim_pipe.process_frames(&dc_block[..chunk * 2], &telem);
            lp += chunk;
        }
        lim_settings.limiter_enabled = true;
        lim_pipe.apply_settings(&lim_settings, false);
        let mut after_pos = 0usize;
        while after_pos < 8192 {
            let chunk = 512.min(8192 - after_pos);
            let (ol, or) = lim_pipe.process_frames(&dc_block[..chunk * 2], &telem);
            for (i, (&vl, &vr)) in ol.iter().zip(or.iter()).enumerate() {
                assert!(
                    (vl - 0.2).abs() < 1e-6 && (vr - 0.2).abs() < 1e-6,
                    "Discontinuity or zero gap at offset {} after enabling limiter: L={vl}, R={vr}",
                    after_pos + i
                );
            }
            after_pos += chunk;
        }
    }

    #[test]
    fn test_fixed_latency_mixed_sample_rates_matches_measured_impulse() {
        let settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ..DspSettings::default()
        };
        let cases: [(u32, u32, usize); 4] = [
            (48000, 48000, 2669),
            (44100, 48000, 3215),
            (48000, 96000, 5837),
            (192000, 48000, 1005),
        ];
        for (in_rate, out_rate, expected_formula) in cases {
            let mut pipe = DspPipeline::new_fixed_latency(in_rate, out_rate, &settings);
            assert_eq!(
                pipe.latency_samples(),
                expected_formula,
                "latency_samples mismatch for {in_rate}->{out_rate}"
            );
            let telem = AudioTelemetry::default();
            let impulse_in = (in_rate as usize) / 4; // well past initial chunk boundary
            let total_in = impulse_in + (in_rate as usize) / 2;
            let mut out = Vec::with_capacity((total_in as f64 * out_rate as f64 / in_rate as f64) as usize + 4096);
            let mut pos = 0usize;
            while pos < total_in {
                let chunk = 512.min(total_in - pos);
                let mut block = vec![0.0_f32; chunk * 2];
                for i in 0..chunk {
                    if pos + i == impulse_in {
                        block[i * 2] = 0.5;
                        block[i * 2 + 1] = 0.5;
                    }
                }
                let (ol, _) = pipe.process_frames(&block, &telem);
                out.extend_from_slice(ol);
                pos += chunk;
            }
            let (peak_idx, peak_val) = out
                .iter()
                .enumerate()
                .fold((0usize, 0.0_f64), |(bi, bv), (i, &v)| {
                    if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
                });
            assert!(
                peak_val > 0.05,
                "no impulse peak found for {in_rate}->{out_rate} (peak_val={peak_val})"
            );
            let expected_out_idx =
                ((impulse_in as f64) * (out_rate as f64) / (in_rate as f64)).round() as isize
                    + pipe.latency_samples() as isize;
            let diff = (peak_idx as isize - expected_out_idx).abs();
            assert!(
                diff <= 2,
                "{in_rate}->{out_rate}: measured peak at {peak_idx}, expected {expected_out_idx} (diff={diff})"
            );
        }
    }

    #[test]
    fn test_process_frames_f64_24bit_exact_zero_lsb() {
        let settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(48000, 48000, &settings);
        let telem = AudioTelemetry::default();

        let mut rng = SmallRng::seed_from_u64(0x24B1_77E5_7000_0001);
        let total = 96_000usize;
        let mut codes_l = Vec::with_capacity(total);
        let mut codes_r = Vec::with_capacity(total);
        for i in 0..total {
            let (cl, cr): (i32, i32) = match i {
                0 => (-8_388_608, 8_388_607),
                1 => (8_388_607, -8_388_608),
                2 => (0, 0),
                3 => (1, -1),
                4 => (-1, 1),
                5 => (8_388_606, -8_388_607),
                _ => (
                    rng.gen_range(-8_388_608..=8_388_607),
                    rng.gen_range(-8_388_608..=8_388_607),
                ),
            };
            codes_l.push(cl);
            codes_r.push(cr);
        }

        const SCALE: f64 = 8_388_608.0;
        let mut in_l = Vec::with_capacity(512);
        let mut in_r = Vec::with_capacity(512);
        let mut out_l_all = Vec::with_capacity(total);
        let mut out_r_all = Vec::with_capacity(total);

        let mut pos = 0usize;
        while pos < total {
            let end = (pos + 512).min(total);
            in_l.clear();
            in_r.clear();
            for i in pos..end {
                in_l.push((codes_l[i] as f64) / SCALE);
                in_r.push((codes_r[i] as f64) / SCALE);
            }
            let (ol, or) = pipe.process_frames_f64(&in_l, &in_r, &telem);
            assert_eq!(ol.len(), end - pos);
            assert_eq!(or.len(), end - pos);
            out_l_all.extend_from_slice(ol);
            out_r_all.extend_from_slice(or);
            pos = end;
        }

        let mut mismatches = 0usize;
        for i in 0..total {
            let ql_in32 = pipe.quantize_24_in_32(out_l_all[i]) >> 8;
            let qr_in32 = pipe.quantize_24_in_32(out_r_all[i]) >> 8;
            let ql_raw = pipe.quantize_24_raw(out_l_all[i]);
            let qr_raw = pipe.quantize_24_raw(out_r_all[i]);
            if ql_in32 != codes_l[i]
                || qr_in32 != codes_r[i]
                || ql_raw != codes_l[i]
                || qr_raw != codes_r[i]
            {
                mismatches += 1;
            }
        }
        assert_eq!(
            mismatches, 0,
            "process_frames_f64 24-bit round-trip had {mismatches}/{total} LSB errors"
        );

        // Verify exact f64 bit preservation (no hidden f64 -> f32 -> f64 downcast)
        let f64_l = [0.25_f64 + 1e-12_f64, -0.5_f64 + 1e-12_f64];
        let f64_r = [-0.25_f64 + 1e-12_f64, 0.5_f64 - 1e-12_f64];
        let (fl, fr) = pipe.process_frames_f64(&f64_l, &f64_r, &telem);
        assert!((fl[0] - f64_l[0]).abs() < 1e-15);
        assert!((fl[1] - f64_l[1]).abs() < 1e-15);
        assert!((fr[0] - f64_r[0]).abs() < 1e-15);
        assert!((fr[1] - f64_r[1]).abs() < 1e-15);
    }

    #[test]
    fn test_flush_tail_drains_resampler_eof() {
        let settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new(96000, 48000, &settings);
        let telem = AudioTelemetry::default();

        // Feed an impulse near the end of an odd-length input that does not fill a chunk
        let mut in_l = vec![0.0_f64; 3000];
        let mut in_r = vec![0.0_f64; 3000];
        in_l[2999] = 0.75;
        in_r[2999] = -0.75;

        let mut all_l = Vec::new();
        let mut all_r = Vec::new();
        let (ol, or) = pipe.process_frames_f64(&in_l, &in_r, &telem);
        all_l.extend_from_slice(ol);
        all_r.extend_from_slice(or);

        let (fl, fr) = pipe.flush_tail(&telem);
        assert!(!fl.is_empty() && fl.len() == fr.len());
        all_l.extend_from_slice(fl);
        all_r.extend_from_slice(fr);

        let peak_l = all_l.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        let peak_r = all_r.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            peak_l > 0.15 && peak_r > 0.15,
            "flush_tail lost EOF impulse: peak_l={peak_l:.6}, peak_r={peak_r:.6}"
        );

        // Passthrough flush_tail must return empty cleanly without panicking
        let mut pass_pipe = DspPipeline::new(48000, 48000, &settings);
        let (pl, pr) = pass_pipe.flush_tail(&telem);
        assert!(pl.is_empty() && pr.is_empty());
    }

    #[test]
    fn test_fixed_latency_flush_tail_preserves_end_impulse() {
        let settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let cases: [(u32, u32, f64); 3] = [
            (44100, 44100, 0.15),
            (96000, 96000, 0.15),
            (96000, 48000, 0.08),
        ];

        for (in_rate, out_rate, min_peak) in cases {
            let mut pipe = DspPipeline::new_fixed_latency(in_rate, out_rate, &settings);
            let telem = AudioTelemetry::default();
            let total_in = 8192usize;
            let mut in_l = vec![0.0_f64; total_in];
            let mut in_r = vec![0.0_f64; total_in];
            in_l[total_in - 1] = 0.5;
            in_r[total_in - 1] = -0.5;

            let mut all_l = Vec::new();
            let mut all_r = Vec::new();
            let (ol, or) = pipe.process_frames_f64(&in_l, &in_r, &telem);
            all_l.extend_from_slice(ol);
            all_r.extend_from_slice(or);

            let (fl, fr) = pipe.flush_tail(&telem);
            assert!(!fl.is_empty() && fl.len() == fr.len());
            all_l.extend_from_slice(fl);
            all_r.extend_from_slice(fr);

            let peak_l = all_l.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            let peak_r = all_r.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            assert!(
                peak_l > min_peak && peak_r > min_peak,
                "({in_rate}->{out_rate}) fixed-latency flush_tail lost end impulse: peak_l={peak_l:.6}, peak_r={peak_r:.6}, min={min_peak}"
            );

            let expected_total_out = ((total_in as f64) * (out_rate as f64) / (in_rate as f64))
                .round() as usize
                + pipe.latency_samples();
            assert_eq!(
                all_l.len(),
                expected_total_out,
                "({in_rate}->{out_rate}) unexpected total output length after flush_tail"
            );
        }
    }

    #[test]
    fn test_reset_state_on_seek_eliminates_stale_dsp_tail() {
        let settings = DspSettings {
            fir_eq_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let cases: [(u32, u32); 3] = [(44100, 44100), (96000, 96000), (96000, 48000)];

        for (in_rate, out_rate) in cases {
            let mut pipe = DspPipeline::new_fixed_latency(in_rate, out_rate, &settings);
            let telem = AudioTelemetry::default();

            let tone_l = vec![0.25_f64; 8192];
            let tone_r = vec![-0.25_f64; 8192];
            let _ = pipe.process_frames_f64(&tone_l, &tone_r, &telem);

            pipe.reset_state();

            let zero_l = vec![0.0_f64; 8192];
            let zero_r = vec![0.0_f64; 8192];
            let (ol, or) = pipe.process_frames_f64(&zero_l, &zero_r, &telem);
            let stale_count = ol
                .iter()
                .chain(or.iter())
                .filter(|&&v| v.abs() > 1e-6)
                .count();
            assert_eq!(
                stale_count, 0,
                "({in_rate}->{out_rate}) reset_state leaked {stale_count} stale samples > 1e-6"
            );
        }
    }

    #[test]
    fn test_non_finite_gain_and_preamp_sanitized() {
        assert_eq!(DspPipeline::percent_to_linear(f32::NAN), 0.0);
        assert_eq!(DspPipeline::percent_to_linear(f32::INFINITY), 0.0);
        assert_eq!(DspPipeline::percent_to_linear(f32::NEG_INFINITY), 0.0);
        assert_eq!(DspPipeline::boost_db_to_linear(f32::NAN), 1.0);
        assert_eq!(DspPipeline::boost_db_to_linear(f32::INFINITY), 1.0);
        assert_eq!(DspPipeline::boost_db_to_linear(f32::NEG_INFINITY), 1.0);

        let settings = DspSettings {
            use_autoeq: true,
            preamp_db: f64::NAN,
            custom_bands: vec![EqBand {
                freq_hz: 1000.0,
                gain_db: 1.0,
                q: 1.0,
                filter_type: fir_eq::FilterType::Peaking,
            }],
            volume_percent: f32::NAN,
            gain_boost_db: f32::NAN,
            ..DspSettings::default()
        };
        assert_eq!(settings.active_preamp_db(), 0.0);

        // Zero capture rate must not panic in new(), latency_samples(), or flush_tail()
        let mut pipe = DspPipeline::new_fixed_latency(0, 48000, &settings);
        let telem = AudioTelemetry::default();
        assert_eq!(pipe.resampler_error_count(), 0);
        let _ = pipe.latency_samples();
        let (fl, fr) = pipe.flush_tail(&telem);
        assert!(fl.is_empty() && fr.is_empty());
    }

    #[test]
    fn test_src_pull_chunk_aware_zero_underfills_all_review54_cases() {
        let cases: &[(u32, u32, usize)] = &[
            (48_000, 44_100, 896),
            (44_100, 48_000, 1024),
            (48_000, 96_000, 1936),
            (96_000, 48_000, 976),
            (44_100, 48_000, 976),
            (48_000, 48_000, 976),
            (8_000, 48_000, 960),
            (44_100, 96_000, 1920),
            (48_000, 44_100, 888),
        ];

        for &(src_rate, out_rate, block_frames) in cases {
            let settings = DspSettings {
                limiter_enabled: false,
                ..DspSettings::default()
            };
            let mut dsp = DspPipeline::new_fixed_latency(src_rate, out_rate, &settings);
            let tel = AudioTelemetry::default();
            let ratio = (src_rate as f64) / (out_rate as f64);
            let max_in_frames = block_frames * 4 + 512;
            let in_l = vec![0.1_f64; max_in_frames];
            let in_r = vec![0.1_f64; max_in_frames];
            let mut out_q_l: Vec<f64> = Vec::new();
            let mut out_q_r: Vec<f64> = Vec::new();

            let mut underfills = 0usize;
            for _ in 0..55 {
                let mut guard = 0;
                while out_q_l.len() < block_frames && guard < 16 {
                    guard += 1;
                    let deficit_out = block_frames - out_q_l.len();
                    let need = compute_pull_frames(
                        deficit_out,
                        ratio,
                        dsp.resampler_input_frames_needed(),
                        max_in_frames,
                    );
                    let (pl, pr) = dsp.process_frames_f64(&in_l[..need], &in_r[..need], &tel);
                    out_q_l.extend_from_slice(pl);
                    out_q_r.extend_from_slice(pr);
                }
                if out_q_l.len() < block_frames {
                    underfills += 1;
                } else {
                    out_q_l.drain(..block_frames);
                    out_q_r.drain(..block_frames);
                }
            }
            assert_eq!(
                underfills, 0,
                "unexpected SRC underfill for {src_rate}->{out_rate} block={block_frames}"
            );
        }

        // Fragmented small-burst source (256 frames available per step) also converges cleanly.
        let settings = DspSettings {
            limiter_enabled: false,
            ..DspSettings::default()
        };
        let mut dsp = DspPipeline::new_fixed_latency(44_100, 48_000, &settings);
        let tel = AudioTelemetry::default();
        let ratio = 44_100.0 / 48_000.0;
        let mut q_len = 0usize;
        let src_burst = vec![0.05_f64; 256];
        for _ in 0..16 {
            let need = compute_pull_frames(
                976usize.saturating_sub(q_len),
                ratio,
                dsp.resampler_input_frames_needed(),
                4096,
            );
            let take = need.min(src_burst.len());
            let (pl, _) = dsp.process_frames_f64(&src_burst[..take], &src_burst[..take], &tel);
            q_len += pl.len();
            if q_len >= 976 {
                break;
            }
        }
        assert!(
            q_len >= 976,
            "fragmented bursts must fill 976-frame block, got {q_len}"
        );
    }

    #[test]
    fn test_json_custom_eq_band_bounds_match_autoeq() {
        let json = r#"{
            "fir_eq_enabled": true,
            "crossfeed_enabled": false,
            "limiter_enabled": false,
            "dither_enabled": false,
            "volume_percent": 100.0,
            "use_autoeq": true,
            "preamp_db": 0.0,
            "custom_bands": [
                { "freq_hz": 1000.0, "gain_db": 60.0, "q": 0.707, "filter_type": "Peaking" },
                { "freq_hz": 2000.0, "gain_db": 10000.0, "q": 1000.0, "filter_type": "Peaking" },
                { "freq_hz": 100.0, "gain_db": -999.0, "q": 0.001, "filter_type": "LowShelf" },
                { "freq_hz": 2.0, "gain_db": 12.0, "q": 1.0, "filter_type": "Peaking" }
            ]
        }"#;
        let parsed: DspSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.custom_bands.len(), 3);
        assert_eq!(parsed.custom_bands[0].gain_db, 24.0);
        assert_eq!(parsed.custom_bands[1].gain_db, 24.0);
        assert_eq!(parsed.custom_bands[1].q, 20.0);
        assert_eq!(parsed.custom_bands[2].gain_db, -24.0);
        assert_eq!(parsed.custom_bands[2].q, 0.1);

        // Runtime peak parity: +60 dB and +10000 dB single 1 kHz band must match +24 dB exactly.
        let measure_peak = |gain_db: f64| -> f64 {
            let s = DspSettings {
                fir_eq_enabled: true,
                crossfeed_enabled: false,
                limiter_enabled: false,
                dither_enabled: false,
                volume_percent: 100.0,
                use_autoeq: true,
                preamp_db: 0.0,
                custom_bands: vec![EqBand {
                    freq_hz: 1000.0,
                    gain_db,
                    q: 0.707,
                    filter_type: fir_eq::FilterType::Peaking,
                }],
                ..DspSettings::default()
            };
            let mut dsp = DspPipeline::new_fixed_latency(48_000, 48_000, &s);
            let tel = AudioTelemetry::default();
            let n = 32_768usize;
            let sig: Vec<f64> = (0..n)
                .map(|i| 0.001 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin())
                .collect();
            let (out_l, _) = dsp.process_frames_f64(&sig, &sig, &tel);
            out_l[16_384..]
                .iter()
                .map(|v| v.abs())
                .fold(0.0_f64, f64::max)
        };
        let p24 = measure_peak(24.0);
        let p60 = measure_peak(60.0);
        let p10k = measure_peak(10_000.0);
        assert!((p60 - p24).abs() < 1e-12, "p60={p60} != p24={p24}");
        assert!((p10k - p24).abs() < 1e-12, "p10k={p10k} != p24={p24}");
    }

    #[test]
    fn test_try_new_fixed_latency_rejects_extreme_ratio() {
        let err = DspPipeline::try_new_fixed_latency(1, 48_000, &DspSettings::default())
            .err()
            .expect("1 Hz -> 48 kHz must be rejected before allocating FFT resampler");
        assert!(err.contains("không an toàn"), "{err}");
    }

    #[test]
    fn test_ab_bypass_auto_gain_includes_autoeq_preamp() {
        let mut settings = DspSettings {
            fir_eq_enabled: true,
            use_autoeq: true,
            preamp_db: -6.0,
            custom_bands: vec![EqBand {
                freq_hz: 1000.0,
                gain_db: 4.0,
                q: 1.0,
                filter_type: fir_eq::FilterType::Peaking,
            }],
            ab_bypass: true,
            ..DspSettings::default()
        };
        let expected_db = estimate_auto_gain_db(&settings.active_combined_bands(), 48_000.0) - 6.0;
        let expected_lin = 10.0_f64.powf(expected_db / 20.0);

        let mut pipe = DspPipeline::new_fixed_latency(48_000, 48_000, &settings);
        assert!(
            (pipe.target_ab_gain_lin - expected_lin).abs() < 1e-12,
            "initial target_ab_gain_lin={} != expected={expected_lin}",
            pipe.target_ab_gain_lin
        );

        settings.ab_bypass = false;
        pipe.apply_settings(&settings, false);
        assert!((pipe.target_ab_gain_lin - 1.0).abs() < 1e-12);

        settings.ab_bypass = true;
        pipe.apply_settings(&settings, false);
        assert!(
            (pipe.target_ab_gain_lin - expected_lin).abs() < 1e-12,
            "updated target_ab_gain_lin={} != expected={expected_lin}",
            pipe.target_ab_gain_lin
        );
    }

    #[test]
    fn test_fir_off_with_autoeq_preamp_no_delayed_dip() {
        let mut settings = DspSettings {
            fir_eq_enabled: true,
            use_autoeq: true,
            preamp_db: -6.0,
            custom_bands: vec![EqBand {
                freq_hz: 1000.0,
                gain_db: 3.0,
                q: 1.0,
                filter_type: fir_eq::FilterType::Peaking,
            }],
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            volume_percent: 100.0,
            gain_boost_db: 0.0,
            ab_bypass: false,
            ..DspSettings::default()
        };
        let mut pipe = DspPipeline::new_fixed_latency(48_000, 48_000, &settings);
        let telem = AudioTelemetry::default();
        let dc = vec![0.2_f64; 512];

        for _ in 0..16 {
            let _ = pipe.process_frames_f64(&dc, &dc, &telem);
        }

        settings.fir_eq_enabled = false;
        pipe.apply_settings(&settings, false);
        assert!((pipe.current_preamp_lin - 1.0).abs() < 1e-12);

        let mut after = Vec::with_capacity(8192);
        for _ in 0..16 {
            let (ol, _) = pipe.process_frames_f64(&dc, &dc, &telem);
            after.extend_from_slice(ol);
        }

        // Skip past 960-sample crossfade + 109-sample fixed limiter latency @ 48 kHz.
        for (i, &v) in after.iter().enumerate().skip(1200) {
            assert!(
                (v - 0.2).abs() < 1e-6,
                "delayed preamp dip/step at sample {i} after FIR off: {v}"
            );
        }
    }

    #[test]
    fn test_crossfeed_switch_does_not_click() {
        // Bass in one channel only is where crossfeed changes the signal the most.
        const BLOCK: usize = 512;
        let settings = |crossfeed_enabled: bool| DspSettings {
            crossfeed_enabled,
            volume_percent: 100.0,
            dither_enabled: false,
            ..DspSettings::default()
        };
        let tone = |n: usize| {
            (0.5 * (2.0 * std::f64::consts::PI * 100.0 * (n as f64) / 48000.0).sin()) as f32
        };
        let largest_step =
            |x: &[f64]| x.windows(2).fold(0.0_f64, |m, w| m.max((w[1] - w[0]).abs()));

        for starts_on in [true, false] {
            // Switch at eight different points of the 480-sample wave.
            for phase in 0..8 {
                let mut pipe = DspPipeline::new_fixed_latency(48000, 48000, &settings(starts_on));
                let telemetry = AudioTelemetry::default();
                let (mut left, mut right) = (Vec::new(), Vec::new());
                for block in 0..24 {
                    if block == 16 {
                        pipe.apply_settings(&settings(!starts_on), false);
                    }
                    let start = phase * 60 + block * BLOCK;
                    let input: Vec<f32> =
                        (start..start + BLOCK).flat_map(|n| [tone(n), 0.0]).collect();
                    let (l, r) = pipe.process_frames(&input, &telemetry);
                    left.extend_from_slice(l);
                    right.extend_from_slice(r);
                }
                for (name, x) in [("left", &left), ("right", &right)] {
                    let steady = largest_step(&x[12 * BLOCK..16 * BLOCK])
                        .max(largest_step(&x[20 * BLOCK..]));
                    let switching = largest_step(&x[16 * BLOCK..20 * BLOCK]);
                    assert!(
                        switching <= steady * 1.1,
                        "{name}, starts_on={starts_on}, phase {phase}: step {switching} vs {steady}"
                    );
                }
                // The switch must really have happened: only crossfeed puts sound on the right.
                let right_level = right[20 * BLOCK..].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                assert_eq!(right_level > 0.05, !starts_on, "right level {right_level}");
                assert!(!starts_on || right_level < 1e-9, "right level {right_level}");
            }
        }
    }

    #[test]
    fn test_clear_live_meters_keeps_health_counters() {
        let telemetry = AudioTelemetry::default();
        telemetry.update(0.5, 0.4, 0.3, 0.2);
        telemetry.update_spectrum(&[0.7; SPECTRUM_BINS]);
        telemetry.inc_xrun();
        telemetry.add_inserted_silence_frames(960);
        telemetry.add_drift_trim_frames(10);

        telemetry.clear_live_meters();
        assert_eq!(telemetry.snapshot(), (0.0, 0.0, 0.0, 0.0, 1));
        assert_eq!(telemetry.spectrum_snapshot(), [0.0; SPECTRUM_BINS]);
        assert_eq!(telemetry.health_snapshot(), (0, 960, 10));
    }
}

#[test]
fn preamp_limits_apply_to_config_and_live_updates() {
    let (_, bands) = fir_eq::parse_autoeq_txt("Filter 1: ON PK Fc 1000 Hz Gain 1 dB Q 1");
    for (input, expected) in [(60., 6.), (10000., 6.), (-100., -24.), (-3., -3.)] {
        let mut cfg = DspSettings {
            preamp_db: input, use_autoeq: true, custom_bands: bands.clone(), ..Default::default()
        };
        assert_eq!(cfg.active_preamp_db(), expected);
        let saved = serde_json::to_string(&cfg).unwrap();
        assert_eq!(serde_json::from_str::<DspSettings>(&saved).unwrap().preamp_db, expected);
        cfg.preamp_db = f64::NAN;
        assert_eq!(cfg.active_preamp_db(), 0.0);
    }
}
