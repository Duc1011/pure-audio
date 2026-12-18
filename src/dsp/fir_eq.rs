use rustfft::{num_complex::Complex, Fft, FftPlanner};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::sync::Arc;

pub const FIR_TAPS: usize = 4096;
pub const FIR_BLOCK_SIZE: usize = 2048;
pub const FIR_FFT_SIZE: usize = 8192; // Next power of two >= FIR_TAPS + FIR_BLOCK_SIZE - 1 (4096 + 2048 - 1 = 6143)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterType {
    Peaking,
    LowShelf,
    HighShelf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EqBand {
    pub freq_hz: f64,
    pub gain_db: f64,
    pub q: f64,
    pub filter_type: FilterType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EqPreset {
    PureReference,
    AudiophileDetail,
    WarmMusical,
    VocalAcoustic,
    Custom,
}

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
                preamp_db = val.clamp(-24.0, 6.0);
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
                        freq_hz = Some(v);
                    }
                    i += 2;
                }
                "GAIN" => {
                    if let Ok(v) = tokens[i + 1].parse::<f64>() {
                        gain_db = Some(v);
                    }
                    i += 2;
                }
                "Q" => {
                    if let Ok(v) = tokens[i + 1].parse::<f64>() {
                        q = Some(v.max(0.1));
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
                    gain_db: gain.clamp(-24.0, 24.0),
                    q: q_val.clamp(0.1, 20.0),
                    filter_type,
                });
            }
        }
    }

    (preamp_db, bands)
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
    /// RBJ Audio EQ Cookbook biquad design in f64.
    fn from_band(band: &EqBand, sample_rate: f64) -> Self {
        let fc = band.freq_hz.clamp(10.0, sample_rate * 0.49);
        let a = 10.0_f64.powf(band.gain_db / 40.0);
        let w0 = 2.0 * PI * fc / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = band.q.max(0.1);

        match band.filter_type {
            FilterType::Peaking => {
                let alpha = sin_w0 / (2.0 * q);
                Self {
                    b0: 1.0 + alpha * a,
                    b1: -2.0 * cos_w0,
                    b2: 1.0 - alpha * a,
                    a0: 1.0 + alpha / a,
                    a1: -2.0 * cos_w0,
                    a2: 1.0 - alpha / a,
                }
            }
            FilterType::LowShelf => {
                let alpha = sin_w0 / 2.0 * ((a + 1.0 / a) * (1.0 / q - 1.0) + 2.0).max(0.01).sqrt();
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
                let alpha = sin_w0 / 2.0 * ((a + 1.0 / a) * (1.0 / q - 1.0) + 2.0).max(0.01).sqrt();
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

    let biquads: Vec<BiquadCoeffs> = bands
        .iter()
        .map(|b| BiquadCoeffs::from_band(b, sample_rate))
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
    for i in 0..n {
        let src_idx = (i + half) % n;
        let val = spectrum[src_idx].re * inv_n;
        let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / ((n - 1) as f64)).cos());
        ir[i] = val * w;
    }

    ir
}

/// Stereo Linear-Phase FIR Convolver using Overlap-Add FFT in `f64` with zero allocations in `process_block`.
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
    is_bypass_identity: bool,
}

impl FirConvolver {
    pub fn new(bands: &[EqBand], sample_rate: f64) -> Self {
        let mut planner = FftPlanner::<f64>::new();
        let fft_forward = planner.plan_fft_forward(FIR_FFT_SIZE);
        let fft_inverse = planner.plan_fft_inverse(FIR_FFT_SIZE);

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
        self.fft_forward.process(&mut self.kernel_freq);
        self.reset_state();
    }

    pub fn reset_state(&mut self) {
        self.in_buf_l.fill(0.0);
        self.in_buf_r.fill(0.0);
        self.overlap_l.fill(0.0);
        self.overlap_r.fill(0.0);
        self.out_ready_l.fill(0.0);
        self.out_ready_r.fill(0.0);
        self.in_pos = 0;
        self.out_pos = 0;
    }

    #[inline]
    pub fn process_sample(&mut self, l: f64, r: f64) -> (f64, f64) {
        if self.is_bypass_identity {
            return (l, r);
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

        self.fft_forward.process(&mut self.fft_scratch_l);
        self.fft_forward.process(&mut self.fft_scratch_r);

        for i in 0..FIR_FFT_SIZE {
            self.fft_scratch_l[i] *= self.kernel_freq[i];
            self.fft_scratch_r[i] *= self.kernel_freq[i];
        }

        self.fft_inverse.process(&mut self.fft_scratch_l);
        self.fft_inverse.process(&mut self.fft_scratch_r);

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
    fn test_pure_reference_unity_preamp() {
        let (preamp_db, bands) = EqPreset::PureReference.bands_and_preamp();
        assert_eq!(preamp_db, 0.0);
        assert!(bands.is_empty());
    }
}
