use rustfft::{num_complex::Complex, Fft, FftPlanner};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::sync::Arc;

pub const FIR_TAPS: usize = 4096;
/// Input frames convolved at a time. All of them have to arrive first, so this adds to the latency.
pub const FIR_BLOCK_SIZE: usize = 512;
/// Shortest length that is fast to transform (2^9 * 9) and holds FIR_TAPS + FIR_BLOCK_SIZE - 1.
pub const FIR_FFT_SIZE: usize = 4608;
const _: () = assert!(FIR_FFT_SIZE >= FIR_TAPS + FIR_BLOCK_SIZE - 1);
pub const FIR_DELAY_SAMPLES: usize = FIR_BLOCK_SIZE + FIR_TAPS / 2; // 2560 exact constant latency

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterType {
    Peaking,
    LowShelf,
    HighShelf,
}

pub const EQ_MIN_GAIN_DB: f64 = -24.0;
pub const EQ_MAX_GAIN_DB: f64 = 24.0;
pub const EQ_MIN_Q: f64 = 0.1;
pub const EQ_MAX_Q: f64 = 20.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EqBand {
    pub freq_hz: f64,
    pub gain_db: f64,
    pub q: f64,
    pub filter_type: FilterType,
}

impl EqBand {
    /// Normalizes a band to the same safe finite bounds enforced by `parse_autoeq_txt`.
    pub fn normalized(&self) -> Self {
        let freq_hz = if self.freq_hz.is_finite() {
            self.freq_hz.max(5.0)
        } else {
            1000.0
        };
        let gain_db = if self.gain_db.is_finite() {
            self.gain_db.clamp(EQ_MIN_GAIN_DB, EQ_MAX_GAIN_DB)
        } else {
            0.0
        };
        let q = if self.q.is_finite() {
            self.q.clamp(EQ_MIN_Q, EQ_MAX_Q)
        } else {
            0.707
        };
        Self {
            freq_hz,
            gain_db,
            q,
            filter_type: self.filter_type,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EqPreset {
    #[default]
    PureReference,
    AudiophileDetail,
    WarmMusical,
    VocalAcoustic,
    Custom,
}

#[allow(dead_code)]
impl EqPreset {
    pub fn label_vi(&self) -> &'static str {
        match self {
            EqPreset::PureReference => "Pure Reference (Phẳng / Bit-Clean)",
            EqPreset::AudiophileDetail => "Audiophile Detail (Chi tiết & Thoáng)",
            EqPreset::WarmMusical => "Warm & Musical (Ấm áp & Dày dặn)",
            EqPreset::VocalAcoustic => "Vocal & Acoustic (Giọng hát & Nhạc cụ)",
            EqPreset::Custom => "Custom AutoEq (.txt)",
        }
    }

    pub fn preamp_db(&self) -> f64 {
        match self {
            EqPreset::PureReference => 0.0,
            EqPreset::AudiophileDetail => -3.0,
            EqPreset::WarmMusical => -4.0,
            EqPreset::VocalAcoustic => -3.2,
            EqPreset::Custom => -1.0,
        }
    }

    pub fn bands_and_preamp(&self) -> (f64, Vec<EqBand>) {
        let bands = match self {
            EqPreset::PureReference => Vec::new(),
            EqPreset::AudiophileDetail => vec![
                EqBand { freq_hz: 45.0, gain_db: 1.5, q: 0.71, filter_type: FilterType::LowShelf },
                EqBand { freq_hz: 220.0, gain_db: -1.0, q: 1.2, filter_type: FilterType::Peaking },
                EqBand { freq_hz: 3200.0, gain_db: 1.8, q: 1.4, filter_type: FilterType::Peaking },
                EqBand { freq_hz: 8500.0, gain_db: 2.0, q: 0.9, filter_type: FilterType::HighShelf },
            ],
            EqPreset::WarmMusical => vec![
                EqBand { freq_hz: 85.0, gain_db: 3.0, q: 0.71, filter_type: FilterType::LowShelf },
                EqBand { freq_hz: 350.0, gain_db: 1.0, q: 1.0, filter_type: FilterType::Peaking },
                EqBand { freq_hz: 4500.0, gain_db: -1.2, q: 1.4, filter_type: FilterType::Peaking },
                EqBand { freq_hz: 10000.0, gain_db: -1.0, q: 0.71, filter_type: FilterType::HighShelf },
            ],
            EqPreset::VocalAcoustic => vec![
                EqBand { freq_hz: 90.0, gain_db: -1.2, q: 0.71, filter_type: FilterType::LowShelf },
                EqBand { freq_hz: 1200.0, gain_db: 1.5, q: 1.1, filter_type: FilterType::Peaking },
                EqBand { freq_hz: 2800.0, gain_db: 2.2, q: 1.3, filter_type: FilterType::Peaking },
                EqBand { freq_hz: 11000.0, gain_db: 1.2, q: 0.8, filter_type: FilterType::HighShelf },
            ],
            EqPreset::Custom => Vec::new(),
        };
        (self.preamp_db(), bands)
    }
}

/// Parses a standard AutoEq ParametricEQ `.txt` file.
/// Supports lines like:
/// `Preamp: -6.2 dB`
/// `Filter 1: ON PK Fc 105 Hz Gain 3.4 dB Q 0.71`
/// Also supports `LSC`/`LS` (LowShelf) and `HSC`/`HS` (HighShelf), and `OFF` filters (ignored).
pub fn parse_autoeq_txt(content: &str) -> (f64, Vec<EqBand>) {
    let mut preamp_db = -1.0;
    let mut bands = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(rest) = line.strip_prefix("Preamp:") {
            let num_str = rest
                .trim()
                .trim_end_matches("dB")
                .trim_end_matches("db")
                .trim();
            if let Ok(val) = num_str.parse::<f64>() {
                if val.is_finite() {
                    preamp_db = val.clamp(-24.0, 6.0);
                }
            }
            continue;
        }

        if !line.starts_with("Filter") {
            continue;
        }

        let Some((_, rhs)) = line.split_once(':') else {
            continue;
        };
        let tokens: Vec<&str> = rhs.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        if !tokens[0].eq_ignore_ascii_case("ON") {
            continue;
        }

        let filter_type = match tokens[1].to_ascii_uppercase().as_str() {
            "PK" | "PEQ" => FilterType::Peaking,
            "LSC" | "LS" => FilterType::LowShelf,
            "HSC" | "HS" => FilterType::HighShelf,
            _ => continue,
        };

        let mut freq_hz = None;
        let mut gain_db = None;
        let mut q = Some(0.707);

        let mut i = 2;
        while i + 1 < tokens.len() {
            match tokens[i].to_ascii_uppercase().as_str() {
                "FC" => {
                    if let Ok(v) = tokens[i + 1].parse::<f64>() {
                        if v.is_finite() {
                            freq_hz = Some(v);
                        }
                    }
                    i += 2;
                }
                "GAIN" => {
                    if let Ok(v) = tokens[i + 1].parse::<f64>() {
                        if v.is_finite() {
                            gain_db = Some(v);
                        }
                    }
                    i += 2;
                }
                "Q" => {
                    if let Ok(v) = tokens[i + 1].parse::<f64>() {
                        if v.is_finite() {
                            q = Some(v.max(0.1));
                        } else {
                            q = None;
                        }
                    }
                    i += 2;
                }
                _ => {
                    i += 1;
                }
            }
        }

        if let (Some(fc), Some(gain), Some(q_val)) = (freq_hz, gain_db, q) {
            if fc > 5.0 && gain.abs() > 1e-6 {
                bands.push(EqBand {
                    freq_hz: fc,
                    gain_db: gain.clamp(EQ_MIN_GAIN_DB, EQ_MAX_GAIN_DB),
                    q: q_val.clamp(EQ_MIN_Q, EQ_MAX_Q),
                    filter_type,
                });
            }
        }
    }

    (preamp_db, bands)
}

/// Builds the combined mastering EQ band stack:
/// - BASS: LowShelf @ 85 Hz, Q 0.71 (if |bass_db| > 0.05, clamped -6..=6 dB)
/// - VOCAL: Peaking @ 2200 Hz, Q 0.90 (if |vocal_db| > 0.05, clamped -6..=6 dB)
/// - TREBLE: HighShelf @ 9500 Hz, Q 0.71 (if |treble_db| > 0.05, clamped -6..=6 dB)
/// - Dynamic Loudness ISO 226 when `loudness_enabled && volume_percent < 85.0`:
///   `factor = ((85.0 - volume_percent.clamp(10.0, 85.0)) / 75.0) as f64`
///   -> LowShelf @ 65 Hz Q 0.65 gain `4.5 * factor` + HighShelf @ 10500 Hz Q 0.65 gain `2.2 * factor`
/// - Followed by `autoeq_bands`.
pub fn build_mastering_tone_bands(
    bass_db: f64,
    vocal_db: f64,
    treble_db: f64,
    loudness_enabled: bool,
    volume_percent: f32,
    autoeq_bands: &[EqBand],
) -> Vec<EqBand> {
    let mut bands = Vec::with_capacity(5 + autoeq_bands.len());

    let bass = bass_db.clamp(-6.0, 6.0);
    if bass.abs() > 0.05 {
        bands.push(EqBand {
            freq_hz: 85.0,
            gain_db: bass,
            q: 0.71,
            filter_type: FilterType::LowShelf,
        });
    }

    let vocal = vocal_db.clamp(-6.0, 6.0);
    if vocal.abs() > 0.05 {
        bands.push(EqBand {
            freq_hz: 2200.0,
            gain_db: vocal,
            q: 0.90,
            filter_type: FilterType::Peaking,
        });
    }

    let treble = treble_db.clamp(-6.0, 6.0);
    if treble.abs() > 0.05 {
        bands.push(EqBand {
            freq_hz: 9500.0,
            gain_db: treble,
            q: 0.71,
            filter_type: FilterType::HighShelf,
        });
    }

    if loudness_enabled && volume_percent < 85.0 {
        let factor = ((85.0 - volume_percent.clamp(10.0, 85.0)) / 75.0) as f64;
        if factor > 0.0 {
            bands.push(EqBand {
                freq_hz: 65.0,
                gain_db: 4.5 * factor,
                q: 0.65,
                filter_type: FilterType::LowShelf,
            });
            bands.push(EqBand {
                freq_hz: 10500.0,
                gain_db: 2.2 * factor,
                q: 0.65,
                filter_type: FilterType::HighShelf,
            });
        }
    }

    for b in autoeq_bands {
        if b.freq_hz.is_finite() && b.freq_hz > 5.0 {
            let norm = b.normalized();
            if norm.gain_db.abs() > 1e-6 {
                bands.push(norm);
            }
        }
    }
    bands
}

/// Estimates average EQ gain (in dB) across 24 log-spaced frequencies from 100 Hz to 8000 Hz,
/// clamped to `[-6.0, 6.0]`, for loudness-matched A/B comparison.
pub fn estimate_auto_gain_db(bands: &[EqBand], sample_rate: f64) -> f64 {
    if bands.is_empty() {
        return 0.0;
    }
    const N: usize = 24;
    let f_min = 100.0_f64;
    let f_max = 8000.0_f64;
    let log_min = f_min.ln();
    let log_span = f_max.ln() - log_min;

    let mut freqs = [0.0_f64; N];
    for (i, slot) in freqs.iter_mut().enumerate() {
        let t = (i as f64) / ((N - 1) as f64);
        *slot = (log_min + t * log_span).exp();
    }

    let curve = compute_eq_curve_db(bands, sample_rate, &freqs);
    let avg_db = curve.iter().sum::<f64>() / (N as f64);
    avg_db.clamp(-6.0, 6.0)
}

#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a0: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    /// RBJ Audio EQ Cookbook biquad design in f64 (using Q for peaking and shelves).
    fn from_band(band: &EqBand, sample_rate: f64) -> Self {
        let sr = if sample_rate.is_finite() {
            sample_rate.max(8000.0)
        } else {
            48000.0
        };
        let norm = band.normalized();
        let fc = norm.freq_hz.clamp(10.0, sr * 0.49);
        let gain_db = norm.gain_db;
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = norm.q;
        let alpha = sin_w0 / (2.0 * q);

        match band.filter_type {
            FilterType::Peaking => Self {
                b0: 1.0 + alpha * a,
                b1: -2.0 * cos_w0,
                b2: 1.0 - alpha * a,
                a0: 1.0 + alpha / a,
                a1: -2.0 * cos_w0,
                a2: 1.0 - alpha / a,
            },
            FilterType::LowShelf => {
                let sqrt_a2_alpha = 2.0 * a.sqrt() * alpha;
                Self {
                    b0: a * ((a + 1.0) - (a - 1.0) * cos_w0 + sqrt_a2_alpha),
                    b1: 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                    b2: a * ((a + 1.0) - (a - 1.0) * cos_w0 - sqrt_a2_alpha),
                    a0: (a + 1.0) + (a - 1.0) * cos_w0 + sqrt_a2_alpha,
                    a1: -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                    a2: (a + 1.0) + (a - 1.0) * cos_w0 - sqrt_a2_alpha,
                }
            }
            FilterType::HighShelf => {
                let sqrt_a2_alpha = 2.0 * a.sqrt() * alpha;
                Self {
                    b0: a * ((a + 1.0) + (a - 1.0) * cos_w0 + sqrt_a2_alpha),
                    b1: -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                    b2: a * ((a + 1.0) + (a - 1.0) * cos_w0 - sqrt_a2_alpha),
                    a0: (a + 1.0) - (a - 1.0) * cos_w0 + sqrt_a2_alpha,
                    a1: 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                    a2: (a + 1.0) - (a - 1.0) * cos_w0 - sqrt_a2_alpha,
                }
            }
        }
    }

    /// Evaluates |H(e^{j*omega})| at angular frequency omega in [0, pi].
    #[inline]
    fn magnitude_at(&self, omega: f64) -> f64 {
        let z1 = Complex::new(omega.cos(), -omega.sin());
        let z2 = z1 * z1;
        let num = Complex::new(self.b0, 0.0) + z1 * self.b1 + z2 * self.b2;
        let den = Complex::new(self.a0, 0.0) + z1 * self.a1 + z2 * self.a2;
        (num / den).norm()
    }
}

/// Evaluates the combined EQ magnitude response (in dB) across `freqs` (Hz)
/// using the exact `BiquadCoeffs` model used to synthesize the Linear-Phase FIR kernel.
pub fn compute_eq_curve_db(bands: &[EqBand], sample_rate: f64, freqs: &[f64]) -> Vec<f64> {
    if bands.is_empty() {
        return vec![0.0; freqs.len()];
    }
    let sr = sample_rate.max(8000.0);
    let biquads: Vec<BiquadCoeffs> = bands.iter().map(|b| BiquadCoeffs::from_band(b, sr)).collect();

    freqs
        .iter()
        .map(|&f| {
            let omega = (2.0 * PI * f / sr).clamp(0.0, PI);
            let mut mag = 1.0_f64;
            for bq in &biquads {
                mag *= bq.magnitude_at(omega);
            }
            20.0 * mag.max(1e-6).log10()
        })
        .collect()
}

/// Synthesizes a symmetric (zero-phase / linear-phase) FIR kernel of length `FIR_TAPS`.
/// Returns an impulse response centered at `FIR_TAPS / 2` with Hann windowing.
pub fn synthesize_linear_phase_fir(bands: &[EqBand], sample_rate: f64) -> Vec<f64> {
    if bands.is_empty() {
        let mut ir = vec![0.0; FIR_TAPS];
        ir[FIR_TAPS / 2] = 1.0;
        return ir;
    }

    let sr = if sample_rate.is_finite() {
        sample_rate.max(8000.0)
    } else {
        48000.0
    };
    let biquads: Vec<BiquadCoeffs> = bands
        .iter()
        .map(|b| BiquadCoeffs::from_band(b, sr))
        .collect();

    let n = FIR_TAPS;
    let mut spectrum = vec![Complex::new(0.0, 0.0); n];

    // Evaluate combined magnitude response at each FFT bin (real-even => zero-phase after centering)
    for k in 0..=n / 2 {
        let omega = 2.0 * PI * (k as f64) / (n as f64);
        let mut mag = 1.0_f64;
        for bq in &biquads {
            mag *= bq.magnitude_at(omega);
        }
        spectrum[k] = Complex::new(mag, 0.0);
        if k > 0 && k < n / 2 {
            spectrum[n - k] = Complex::new(mag, 0.0);
        }
    }

    let mut planner = FftPlanner::<f64>::new();
    let ifft = planner.plan_fft_inverse(n);
    ifft.process(&mut spectrum);

    let inv_n = 1.0 / (n as f64);
    let half = n / 2;
    let mut ir = vec![0.0; n];

    // Circular shift by half to center the impulse, then apply Hann window
    for (i, slot) in ir.iter_mut().enumerate() {
        let src_idx = (i + half) % n;
        let val = spectrum[src_idx].re * inv_n;
        let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / ((n - 1) as f64)).cos());
        *slot = val * w;
    }

    ir
}

/// Stereo Linear-Phase FIR Convolver using Overlap-Add FFT in `f64` with zero allocations in `process_sample`.
/// Keeps an exact constant latency of `FIR_DELAY_SAMPLES` even in identity (flat) mode so switching
/// between flat and active EQ never causes phase cancellation or comb filtering.
pub struct FirConvolver {
    fft_forward: Arc<dyn Fft<f64>>,
    fft_inverse: Arc<dyn Fft<f64>>,
    kernel_freq: Vec<Complex<f64>>,
    in_buf_l: Vec<f64>,
    in_buf_r: Vec<f64>,
    in_pos: usize,
    overlap_l: Vec<f64>,
    overlap_r: Vec<f64>,
    out_ready_l: Vec<f64>,
    out_ready_r: Vec<f64>,
    out_pos: usize,
    fft_scratch_l: Vec<Complex<f64>>,
    fft_scratch_r: Vec<Complex<f64>>,
    fft_work_scratch: Vec<Complex<f64>>,
    id_delay_l: Vec<f64>,
    id_delay_r: Vec<f64>,
    id_delay_pos: usize,
    is_bypass_identity: bool,
}

impl FirConvolver {
    pub fn new(bands: &[EqBand], sample_rate: f64) -> Self {
        let mut planner = FftPlanner::<f64>::new();
        let fft_forward = planner.plan_fft_forward(FIR_FFT_SIZE);
        let fft_inverse = planner.plan_fft_inverse(FIR_FFT_SIZE);
        let work_len = fft_forward
            .get_inplace_scratch_len()
            .max(fft_inverse.get_inplace_scratch_len());

        let mut convolver = Self {
            fft_forward,
            fft_inverse,
            kernel_freq: vec![Complex::new(0.0, 0.0); FIR_FFT_SIZE],
            in_buf_l: vec![0.0; FIR_BLOCK_SIZE],
            in_buf_r: vec![0.0; FIR_BLOCK_SIZE],
            in_pos: 0,
            overlap_l: vec![0.0; FIR_TAPS - 1],
            overlap_r: vec![0.0; FIR_TAPS - 1],
            out_ready_l: vec![0.0; FIR_BLOCK_SIZE],
            out_ready_r: vec![0.0; FIR_BLOCK_SIZE],
            out_pos: 0,
            fft_scratch_l: vec![Complex::new(0.0, 0.0); FIR_FFT_SIZE],
            fft_scratch_r: vec![Complex::new(0.0, 0.0); FIR_FFT_SIZE],
            fft_work_scratch: vec![Complex::new(0.0, 0.0); work_len],
            id_delay_l: vec![0.0; FIR_DELAY_SAMPLES],
            id_delay_r: vec![0.0; FIR_DELAY_SAMPLES],
            id_delay_pos: 0,
            is_bypass_identity: true,
        };
        convolver.update_kernel(bands, sample_rate);
        convolver
    }

    pub fn update_kernel(&mut self, bands: &[EqBand], sample_rate: f64) {
        self.is_bypass_identity = bands.is_empty();
        if self.is_bypass_identity {
            self.reset_state();
            return;
        }

        let ir = synthesize_linear_phase_fir(bands, sample_rate);
        for c in &mut self.kernel_freq {
            *c = Complex::new(0.0, 0.0);
        }
        for (i, &v) in ir.iter().enumerate() {
            self.kernel_freq[i] = Complex::new(v, 0.0);
        }
        self.fft_forward
            .process_with_scratch(&mut self.kernel_freq, &mut self.fft_work_scratch);
        self.reset_state();
    }

    /// Pre-fills the identity delay ring from an external circular delay buffer of length
    /// `FIR_DELAY_SAMPLES` so switching from active FIR -> identity is instantly phase-aligned.
    pub fn prime_identity_delay(&mut self, ring_l: &[f64], ring_r: &[f64], pos: usize) {
        let len = FIR_DELAY_SAMPLES;
        if ring_l.len() == len && ring_r.len() == len {
            self.id_delay_l.copy_from_slice(ring_l);
            self.id_delay_r.copy_from_slice(ring_r);
            self.id_delay_pos = pos % len;
        }
    }

    pub fn reset_state(&mut self) {
        self.in_buf_l.fill(0.0);
        self.in_buf_r.fill(0.0);
        self.overlap_l.fill(0.0);
        self.overlap_r.fill(0.0);
        self.out_ready_l.fill(0.0);
        self.out_ready_r.fill(0.0);
        self.id_delay_l.fill(0.0);
        self.id_delay_r.fill(0.0);
        self.id_delay_pos = 0;
        self.in_pos = 0;
        self.out_pos = 0;
    }

    #[inline]
    pub fn process_sample(&mut self, l: f64, r: f64) -> (f64, f64) {
        if self.is_bypass_identity {
            let out_l = self.id_delay_l[self.id_delay_pos];
            let out_r = self.id_delay_r[self.id_delay_pos];
            self.id_delay_l[self.id_delay_pos] = l;
            self.id_delay_r[self.id_delay_pos] = r;
            self.id_delay_pos += 1;
            if self.id_delay_pos == FIR_DELAY_SAMPLES {
                self.id_delay_pos = 0;
            }
            return (out_l, out_r);
        }

        self.in_buf_l[self.in_pos] = l;
        self.in_buf_r[self.in_pos] = r;
        let out_l = self.out_ready_l[self.out_pos];
        let out_r = self.out_ready_r[self.out_pos];

        self.in_pos += 1;
        self.out_pos += 1;

        if self.in_pos == FIR_BLOCK_SIZE {
            self.convolve_block();
            self.in_pos = 0;
            self.out_pos = 0;
        }

        (out_l, out_r)
    }

    fn convolve_block(&mut self) {
        // Zero-pad input blocks into FFT scratch buffers
        for i in 0..FIR_BLOCK_SIZE {
            self.fft_scratch_l[i] = Complex::new(self.in_buf_l[i], 0.0);
            self.fft_scratch_r[i] = Complex::new(self.in_buf_r[i], 0.0);
        }
        for i in FIR_BLOCK_SIZE..FIR_FFT_SIZE {
            self.fft_scratch_l[i] = Complex::new(0.0, 0.0);
            self.fft_scratch_r[i] = Complex::new(0.0, 0.0);
        }

        self.fft_forward
            .process_with_scratch(&mut self.fft_scratch_l, &mut self.fft_work_scratch);
        self.fft_forward
            .process_with_scratch(&mut self.fft_scratch_r, &mut self.fft_work_scratch);

        for i in 0..FIR_FFT_SIZE {
            self.fft_scratch_l[i] *= self.kernel_freq[i];
            self.fft_scratch_r[i] *= self.kernel_freq[i];
        }

        self.fft_inverse
            .process_with_scratch(&mut self.fft_scratch_l, &mut self.fft_work_scratch);
        self.fft_inverse
            .process_with_scratch(&mut self.fft_scratch_r, &mut self.fft_work_scratch);

        let inv_n = 1.0 / (FIR_FFT_SIZE as f64);
        let overlap_len = FIR_TAPS - 1;

        // First FIR_BLOCK_SIZE samples go to out_ready (+ prior overlap)
        for i in 0..FIR_BLOCK_SIZE {
            let ov_l = if i < overlap_len { self.overlap_l[i] } else { 0.0 };
            let ov_r = if i < overlap_len { self.overlap_r[i] } else { 0.0 };
            self.out_ready_l[i] = self.fft_scratch_l[i].re * inv_n + ov_l;
            self.out_ready_r[i] = self.fft_scratch_r[i].re * inv_n + ov_r;
        }

        // Remaining overlap_len samples shift + accumulate into overlap buffer
        for i in 0..overlap_len {
            let tail_l = if i + FIR_BLOCK_SIZE < FIR_FFT_SIZE {
                self.fft_scratch_l[i + FIR_BLOCK_SIZE].re * inv_n
            } else {
                0.0
            };
            let tail_r = if i + FIR_BLOCK_SIZE < FIR_FFT_SIZE {
                self.fft_scratch_r[i + FIR_BLOCK_SIZE].re * inv_n
            } else {
                0.0
            };
            let prev_l = if i + FIR_BLOCK_SIZE < overlap_len {
                self.overlap_l[i + FIR_BLOCK_SIZE]
            } else {
                0.0
            };
            let prev_r = if i + FIR_BLOCK_SIZE < overlap_len {
                self.overlap_r[i + FIR_BLOCK_SIZE]
            } else {
                0.0
            };
            self.overlap_l[i] = tail_l + prev_l;
            self.overlap_r[i] = tail_r + prev_r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_autoeq_txt() {
        let sample = "\
Preamp: -6.4 dB
Filter 1: ON PK Fc 105 Hz Gain 3.4 dB Q 0.71
Filter 2: ON LSC Fc 105 Hz Gain 2.0 dB Q 0.70
Filter 3: OFF PK Fc 500 Hz Gain -3.0 dB Q 1.0
Filter 4: ON HSC Fc 8000 Hz Gain -1.5 dB Q 0.8
";
        let (preamp, bands) = parse_autoeq_txt(sample);
        assert!((preamp - (-6.4)).abs() < 1e-6);
        assert_eq!(bands.len(), 3);
        assert_eq!(bands[0].filter_type, FilterType::Peaking);
        assert_eq!(bands[1].filter_type, FilterType::LowShelf);
        assert_eq!(bands[2].filter_type, FilterType::HighShelf);
    }

    #[test]
    fn test_flat_fir_preserves_sine_amplitude() {
        let sr = 48000.0;
        let mut convolver = FirConvolver::new(&[], sr);
        let mut max_out = 0.0_f64;
        for i in 0..8192 {
            let s = (2.0 * PI * 1000.0 * (i as f64) / sr).sin();
            let (ol, _) = convolver.process_sample(s, s);
            if i > 4096 {
                max_out = max_out.max(ol.abs());
            }
        }
        assert!((max_out - 1.0).abs() < 1e-3, "max_out={max_out}");
    }

    #[test]
    fn test_linear_phase_fir_convolver_with_eq_bands() {
        let sr = 48000.0;
        let bands = vec![EqBand {
            freq_hz: 1000.0,
            gain_db: 6.0,
            q: 1.0,
            filter_type: FilterType::Peaking,
        }];
        let mut convolver = FirConvolver::new(&bands, sr);
        let mut max_out = 0.0_f64;
        // Feed 1 kHz sine (expect ~+6 dB => ~2.0x amplitude) after latency settles
        for i in 0..16384 {
            let s = 0.25 * (2.0 * PI * 1000.0 * (i as f64) / sr).sin();
            let (ol, _) = convolver.process_sample(s, s);
            if i > 8192 {
                max_out = max_out.max(ol.abs());
            }
        }
        let expected = 0.25 * 10.0_f64.powf(6.0 / 20.0); // ~0.4988
        assert!(
            (max_out - expected).abs() < 0.03,
            "expected ~{expected}, got {max_out}"
        );
    }

    #[test]
    fn convolver_matches_a_direct_convolution() {
        let (_, bands) = EqPreset::WarmMusical.bands_and_preamp();
        let ir = synthesize_linear_phase_fir(&bands, 48000.0);
        let mut convolver = FirConvolver::new(&bands, 48000.0);
        // Every sample is different, so a wrong offset or a missing block cannot go unnoticed.
        let side = |n: usize, step: usize| ((n * step % 2003) as f64) / 1001.0 - 1.0;
        let total = FIR_TAPS + 3 * FIR_BLOCK_SIZE + 7;
        let out: Vec<_> =
            (0..total).map(|n| convolver.process_sample(side(n, 937), side(n, 461))).collect();

        assert!(out[..FIR_BLOCK_SIZE].iter().all(|&o| o == (0.0, 0.0)));
        for (n, &(l, r)) in out[FIR_BLOCK_SIZE..].iter().enumerate().step_by(37) {
            let direct = |step: usize| -> f64 {
                (0..FIR_TAPS.min(n + 1)).map(|k| ir[k] * side(n - k, step)).sum()
            };
            assert!((l - direct(937)).abs() < 1e-12, "left {n}: {l} instead of {}", direct(937));
            assert!((r - direct(461)).abs() < 1e-12, "right {n}: {r} instead of {}", direct(461));
        }
    }

    #[test]
    fn test_pure_reference_unity_preamp() {
        let (preamp_db, bands) = EqPreset::PureReference.bands_and_preamp();
        assert_eq!(preamp_db, 0.0);
        assert!(bands.is_empty());
    }

    #[test]
    fn test_eq_preset_default_is_pure_reference() {
        assert_eq!(EqPreset::default(), EqPreset::PureReference);
    }

    #[test]
    fn test_build_mastering_tone_bands() {
        // Deadzone skips tiny adjustments, loudness disabled at 80%
        let empty = build_mastering_tone_bands(0.02, -0.05, 0.0, false, 80.0, &[]);
        assert!(empty.is_empty());

        // All 3 tone bands + clamping + loudness at 10% (factor = 1.0) + AutoEq suffix
        let autoeq = vec![EqBand {
            freq_hz: 1000.0,
            gain_db: -2.0,
            q: 2.0,
            filter_type: FilterType::Peaking,
        }];
        let bands = build_mastering_tone_bands(9.0, -3.5, -8.0, true, 10.0, &autoeq);
        assert_eq!(bands.len(), 6);
        assert_eq!(bands[0].filter_type, FilterType::LowShelf);
        assert!((bands[0].freq_hz - 85.0).abs() < 1e-6);
        assert!((bands[0].gain_db - 6.0).abs() < 1e-6);
        assert!((bands[0].q - 0.71).abs() < 1e-6);

        assert_eq!(bands[1].filter_type, FilterType::Peaking);
        assert!((bands[1].freq_hz - 2200.0).abs() < 1e-6);
        assert!((bands[1].gain_db - (-3.5)).abs() < 1e-6);
        assert!((bands[1].q - 0.90).abs() < 1e-6);

        assert_eq!(bands[2].filter_type, FilterType::HighShelf);
        assert!((bands[2].freq_hz - 9500.0).abs() < 1e-6);
        assert!((bands[2].gain_db - (-6.0)).abs() < 1e-6);
        assert!((bands[2].q - 0.71).abs() < 1e-6);

        assert_eq!(bands[3].filter_type, FilterType::LowShelf);
        assert!((bands[3].freq_hz - 65.0).abs() < 1e-6);
        assert!((bands[3].gain_db - 4.5).abs() < 1e-6);
        assert!((bands[3].q - 0.65).abs() < 1e-6);

        assert_eq!(bands[4].filter_type, FilterType::HighShelf);
        assert!((bands[4].freq_hz - 10500.0).abs() < 1e-6);
        assert!((bands[4].gain_db - 2.2).abs() < 1e-6);
        assert!((bands[4].q - 0.65).abs() < 1e-6);

        assert_eq!(bands[5], autoeq[0]);

        // Loudness off at >= 85%
        let no_loud = build_mastering_tone_bands(0.0, 0.0, 0.0, true, 85.0, &[]);
        assert!(no_loud.is_empty());

        // Loudness mid factor at 47.5% (factor = 0.5)
        let mid_loud = build_mastering_tone_bands(0.0, 0.0, 0.0, true, 47.5, &[]);
        assert_eq!(mid_loud.len(), 2);
        assert!((mid_loud[0].gain_db - 2.25).abs() < 1e-6);
        assert!((mid_loud[1].gain_db - 1.1).abs() < 1e-6);
    }

    #[test]
    fn test_estimate_auto_gain_db() {
        assert_eq!(estimate_auto_gain_db(&[], 48000.0), 0.0);

        let boost = vec![EqBand {
            freq_hz: 1000.0,
            gain_db: 6.0,
            q: 0.7,
            filter_type: FilterType::Peaking,
        }];
        let g = estimate_auto_gain_db(&boost, 48000.0);
        assert!(g > 0.5 && g <= 6.0, "expected positive auto-gain, got {g}");

        // Huge boost clamps at +6.0 dB
        let huge = vec![
            EqBand {
                freq_hz: 1000.0,
                gain_db: 18.0,
                q: 0.2,
                filter_type: FilterType::Peaking,
            },
        ];
        assert!((estimate_auto_gain_db(&huge, 48000.0) - 6.0).abs() < 1e-6);

        // Huge cut clamps at -6.0 dB
        let cut = vec![
            EqBand {
                freq_hz: 1000.0,
                gain_db: -18.0,
                q: 0.2,
                filter_type: FilterType::Peaking,
            },
        ];
        assert!((estimate_auto_gain_db(&cut, 48000.0) - (-6.0)).abs() < 1e-6);
    }

    #[test]
    fn test_parse_autoeq_rejects_non_finite_values() {
        let sample = "\
Preamp: NaN dB
Filter 1: ON PK Fc inf Hz Gain 3.0 dB Q 1.0
Filter 2: ON PK Fc 1000 Hz Gain NaN dB Q 1.0
Filter 3: ON PK Fc 1000 Hz Gain 3.0 dB Q NaN
Filter 4: ON PK Fc 1000 Hz Gain 3.0 dB Q inf
Filter 5: ON LSC Fc 100 Hz Gain 2.0 dB Q 0.71
";
        let (preamp, bands) = parse_autoeq_txt(sample);
        assert!(preamp.is_finite() && (preamp - (-1.0)).abs() < 1e-9);
        assert_eq!(bands.len(), 1, "Expected only valid finite band, got {bands:?}");
        assert!((bands[0].freq_hz - 100.0).abs() < 1e-6);
    }

    #[test]
    fn test_high_q_shelf_stability() {
        let bands = vec![
            EqBand {
                freq_hz: 85.0,
                gain_db: 24.0,
                q: 2.0,
                filter_type: FilterType::LowShelf,
            },
            EqBand {
                freq_hz: 9500.0,
                gain_db: 24.0,
                q: 2.0,
                filter_type: FilterType::HighShelf,
            },
        ];
        // Tiny sample rate must clamp safely instead of panicking in f64::clamp
        let ir = synthesize_linear_phase_fir(&bands, 10.0);
        assert_eq!(ir.len(), FIR_TAPS);
        assert!(ir.iter().all(|v| v.is_finite()));

        // Verify true-Q shelf (Q=2.0, +24 dB => ~28.0 dB resonant peak, not the ~44 dB Q=10 spike
        // produced when substituting Q into RBJ slope S and clamping at 0.01).
        let bq = BiquadCoeffs::from_band(&bands[0], 48000.0);
        let peak_mag = (0..=512)
            .map(|k| bq.magnitude_at(PI * (k as f64) / 512.0))
            .fold(0.0_f64, f64::max);
        let peak_db = 20.0 * peak_mag.log10();
        assert!(
            peak_db.is_finite() && peak_db < 29.0,
            "Unexpected high-Q LowShelf spike: {peak_db:.2} dB"
        );
    }
}
