pub mod crossfeed;
pub mod fir_eq;
pub mod limiter;
pub mod resampler;
pub mod spectrum;

pub use spectrum::SPECTRUM_BINS;

use crossfeed::Bs2bCrossfeed;
use fir_eq::{
    build_mastering_tone_bands, estimate_auto_gain_db, EqBand, EqPreset, FirConvolver,
    FIR_BLOCK_SIZE, FIR_TAPS,
};
use limiter::TruePeakLimiter;
use parking_lot::Mutex;
use rand::{rngs::SmallRng, Rng, SeedableRng};
use resampler::StereoResampler;
use serde::{Deserialize, Serialize};
use spectrum::SpectrumAnalyzer;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    pub preamp_db: f64,
    pub custom_bands: Vec<EqBand>,
    pub custom_profile_name: Option<String>,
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
            self.preamp_db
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
        for i in 0..SPECTRUM_BINS {
            self.spectrum_bits[i].store(bins[i].to_bits(), Ordering::Relaxed);
        }
    }

    pub fn spectrum_snapshot(&self) -> [f32; SPECTRUM_BINS] {
        let mut out = [0.0_f32; SPECTRUM_BINS];
        for i in 0..SPECTRUM_BINS {
            out[i] = f32::from_bits(self.spectrum_bits[i].load(Ordering::Relaxed));
        }
        out
    }

    pub fn inc_xrun(&self) {
        self.xrun_count.fetch_add(1, Ordering::Relaxed);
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
        self.update(0.0, 0.0, 0.0, 0.0);
        self.xrun_count.store(0, Ordering::Relaxed);
        for slot in &self.spectrum_bits {
            slot.store(0, Ordering::Relaxed);
        }
    }
}

/// Thread-safe handle allowing the UI to push live parameter changes to the audio thread.
pub struct SharedDspControl {
    pub dirty: AtomicBool,
    pub settings: Mutex<DspSettings>,
    pub telemetry: AudioTelemetry,
}

impl SharedDspControl {
    pub fn new(initial: DspSettings) -> Arc<Self> {
        Arc::new(Self {
            dirty: AtomicBool::new(true),
            settings: Mutex::new(initial),
            telemetry: AudioTelemetry::default(),
        })
    }

    pub fn update_settings(&self, new_settings: DspSettings) {
        *self.settings.lock() = new_settings;
        self.dirty.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleQuantization {
    Pcm24In32,
    Pcm24Packed,
    Pcm32,
    Pcm16,
}

/// Exact latency (in samples) of `FirConvolver` for non-empty EQ bands:
/// `FIR_BLOCK_SIZE` input framing buffer + `FIR_TAPS / 2` symmetric linear-phase group delay.
const FIR_DELAY_SAMPLES: usize = FIR_BLOCK_SIZE + FIR_TAPS / 2;

/// Full 64-bit float (`f64`) audio processing pipeline.
/// Pre-allocates scratch buffers so `process_frames` performs zero heap allocations.
pub struct DspPipeline {
    capture_rate: u32,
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
    ab_bypass: bool,
    crossfeed_enabled: bool,
    limiter_enabled: bool,
    dither_enabled: bool,
    active_bands: Vec<EqBand>,
    preamp_lin: f64,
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
}

impl DspPipeline {
    pub fn new(capture_rate: u32, output_rate: u32, initial: &DspSettings) -> Self {
        let bands = initial.active_combined_bands();
        let preamp_db = initial.active_preamp_db();
        let xfade_total = ((capture_rate as usize) / 50).max(1); // 20 ms linear crossfade
        let ab_gain_lin = Self::compute_ab_gain_lin(
            initial.ab_bypass,
            initial.fir_eq_enabled,
            &bands,
            capture_rate as f64,
        );
        let ab_mix = if initial.ab_bypass { 1.0 } else { 0.0 };
        let pipe = Self {
            capture_rate,
            fir_active: FirConvolver::new(&bands, capture_rate as f64),
            fir_prev: FirConvolver::new(&[], capture_rate as f64),
            xfade_total,
            xfade_warmup: 0,
            xfade_remaining: 0,
            dry_delay_l: vec![0.0; FIR_DELAY_SAMPLES],
            dry_delay_r: vec![0.0; FIR_DELAY_SAMPLES],
            dry_delay_pos: 0,
            crossfeed: Bs2bCrossfeed::new(output_rate as f64, 700.0, 4.5),
            limiter: TruePeakLimiter::new(output_rate as f64, -0.3),
            resampler: StereoResampler::new(capture_rate, output_rate),
            dry_resampler: StereoResampler::new(capture_rate, output_rate),
            spectrum: SpectrumAnalyzer::new(output_rate as f64),
            spectrum_bins: [0.0_f32; SPECTRUM_BINS],
            rng: SmallRng::seed_from_u64(0x5EED_2026_CAFE_BABE),
            fir_enabled: initial.fir_eq_enabled,
            ab_bypass: initial.ab_bypass,
            crossfeed_enabled: initial.crossfeed_enabled,
            limiter_enabled: initial.limiter_enabled,
            dither_enabled: initial.dither_enabled,
            active_bands: bands,
            preamp_lin: 10.0_f64.powf(preamp_db / 20.0),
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
        };
        pipe
    }

    #[inline]
    fn compute_ab_gain_lin(
        ab_bypass: bool,
        fir_enabled: bool,
        bands: &[EqBand],
        sample_rate: f64,
    ) -> f64 {
        if ab_bypass && fir_enabled && !bands.is_empty() {
            let auto_db = estimate_auto_gain_db(bands, sample_rate);
            10.0_f64.powf(auto_db / 20.0)
        } else {
            1.0
        }
    }

    #[inline]
    pub fn percent_to_linear(percent: f32) -> f64 {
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
        let clamped = (boost_db as f64).clamp(0.0, 12.0);
        10.0_f64.powf(clamped / 20.0)
    }

    pub fn apply_settings(&mut self, settings: &DspSettings, force_kernel: bool) {
        self.fir_enabled = settings.fir_eq_enabled;
        self.ab_bypass = settings.ab_bypass;
        self.crossfeed_enabled = settings.crossfeed_enabled;
        self.limiter_enabled = settings.limiter_enabled;
        self.dither_enabled = settings.dither_enabled;
        self.target_volume_lin = Self::percent_to_linear(settings.volume_percent);
        self.target_boost_lin = Self::boost_db_to_linear(settings.gain_boost_db);
        self.target_ab_mix = if self.ab_bypass { 1.0 } else { 0.0 };

        let preamp_db = settings.active_preamp_db();
        self.preamp_lin = 10.0_f64.powf(preamp_db / 20.0);

        let bands = settings.active_combined_bands();
        if force_kernel || bands != self.active_bands {
            // Only swap fir_active into fir_prev when fir_active is already warm; if a rapid
            // update arrives during warmup, preserve the currently audible warm fir_prev.
            if self.xfade_warmup == 0 {
                std::mem::swap(&mut self.fir_active, &mut self.fir_prev);
            }
            let is_identity = bands.is_empty();
            self.fir_active
                .update_kernel(&bands, self.capture_rate as f64);
            self.active_bands = bands;
            self.xfade_warmup = if is_identity { 0 } else { FIR_DELAY_SAMPLES };
            self.xfade_remaining = self.xfade_total;
        }

        self.target_ab_gain_lin = Self::compute_ab_gain_lin(
            self.ab_bypass,
            self.fir_enabled,
            &self.active_bands,
            self.capture_rate as f64,
        );
    }

    /// Processes stereo `f32` interleaved frames captured from Windows into stereo `f64` frames
    /// at `output_rate`. Results are returned as slices `(&[f64], &[f64])` ready for quantization.
    pub fn process_frames<'a>(
        &'a mut self,
        interleaved_in: &[f32],
        telemetry: &AudioTelemetry,
    ) -> (&'a [f64], &'a [f64]) {
        let frames = interleaved_in.len() / 2;
        self.buf_l.clear();
        self.buf_r.clear();
        self.dry_buf_l.clear();
        self.dry_buf_r.clear();

        let align_dry_to_fir = self.fir_enabled && !self.active_bands.is_empty();

        for i in 0..frames {
            let raw_l = interleaved_in[i * 2] as f64;
            let raw_r = interleaved_in[i * 2 + 1] as f64;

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

            if align_dry_to_fir {
                self.dry_buf_l.push(delayed_l);
                self.dry_buf_r.push(delayed_r);
            } else {
                self.dry_buf_l.push(raw_l);
                self.dry_buf_r.push(raw_r);
            }

            // Keep the FIR pipeline running continuously even during A/B bypass so returning
            // to processed audio is instantaneous, phase-aligned, and dropout-free.
            let mut l = raw_l * self.preamp_lin;
            let mut r = raw_r * self.preamp_lin;

            if self.fir_enabled {
                if self.xfade_warmup > 0 {
                    // Fill fir_active's 4096-sample FIR pipeline while outputting 100% fir_prev.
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

        let mut peak_l = 0.0_f64;
        let mut peak_r = 0.0_f64;
        let mut sum_sq_l = 0.0_f64;
        let mut sum_sq_r = 0.0_f64;

        let out_frames = self.resamp_l.len().min(self.dry_resamp_l.len());
        for i in 0..out_frames {
            let mut proc_l = self.resamp_l[i];
            let mut proc_r = self.resamp_r[i];

            if self.crossfeed_enabled {
                (proc_l, proc_r) = self.crossfeed.process_sample(proc_l, proc_r);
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

            if self.limiter_enabled {
                (l, r) = self.limiter.process_sample(l, r);
            }

            self.resamp_l[i] = l;
            self.resamp_r[i] = r;

            peak_l = peak_l.max(l.abs());
            peak_r = peak_r.max(r.abs());
            sum_sq_l += l * l;
            sum_sq_r += r * r;
        }

        if out_frames > 0 {
            let inv = 1.0 / (out_frames as f64);
            let rms_l = (sum_sq_l * inv).sqrt() as f32;
            let rms_r = (sum_sq_r * inv).sqrt() as f32;
            telemetry.update(peak_l as f32, peak_r as f32, rms_l, rms_r);
            if self
                .spectrum
                .push_stereo(&self.resamp_l, &self.resamp_r, &mut self.spectrum_bins)
            {
                telemetry.update_spectrum(&self.spectrum_bins);
            }
        }

        (&self.resamp_l, &self.resamp_r)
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
    #[inline]
    pub fn quantize_24_in_32(&mut self, sample: f64) -> i32 {
        const SCALE: f64 = 8_388_607.0; // 2^23 - 1
        let dither = self.tpdf_noise();
        let scaled = (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-8_388_608.0, 8_388_607.0) as i32;
        scaled << 8
    }

    /// Quantizes one `f64` sample with TPDF dither into signed 24-bit integer in `[-8388608, 8388607]`.
    #[inline]
    pub fn quantize_24_raw(&mut self, sample: f64) -> i32 {
        const SCALE: f64 = 8_388_607.0;
        let dither = self.tpdf_noise();
        (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-8_388_608.0, 8_388_607.0) as i32
    }

    #[inline]
    pub fn quantize_32(&mut self, sample: f64) -> i32 {
        const SCALE: f64 = 2_147_483_647.0;
        let dither = self.tpdf_noise();
        (sample.clamp(-1.0, 1.0) * SCALE + dither)
            .round()
            .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32
    }

    #[inline]
    pub fn quantize_16(&mut self, sample: f64) -> i16 {
        const SCALE: f64 = 32_767.0;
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
        let mut settings = DspSettings::default();
        settings.volume_percent = 100.0;
        settings.preamp_db = 0.0;
        settings.fir_eq_enabled = false;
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
        let mut settings = DspSettings::default();
        settings.preset = EqPreset::Custom;
        settings.volume_percent = 100.0;
        settings.gain_boost_db = 6.0;
        settings.preamp_db = 0.0;
        settings.fir_eq_enabled = false;
        settings.limiter_enabled = true;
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

        // Now verify switching empty -> non-empty warms up fir_active for 4096 samples while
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
}
