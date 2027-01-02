use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::f64::consts::PI;
use std::sync::Arc;

pub const SPECTRUM_BINS: usize = 64;

const FFT_SIZE: usize = 1024;
const HALF_BINS: usize = FFT_SIZE / 2;
const HOP_SIZE: usize = 512;
const FREQ_MIN_HZ: f64 = 20.0;
const FREQ_MAX_HZ: f64 = 20000.0;
const DB_FLOOR: f64 = -60.0;
const ATTACK_ALPHA: f32 = 0.65;
const DECAY_ALPHA: f32 = 0.85;

/// Real-time 1024-point Hann-windowed FFT spectrum analyzer in `f64`.
/// Pre-allocates all working and scratch buffers so `push_stereo` performs zero heap allocations.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn Fft<f64>>,
    ring_buf: Vec<f64>,
    write_pos: usize,
    samples_since_fft: usize,
    window: Vec<f64>,
    window_norm: f64,
    fft_buf: Vec<Complex<f64>>,
    fft_scratch: Vec<Complex<f64>>,
    mags: Vec<f64>,
    bin_ranges: [(usize, usize); SPECTRUM_BINS],
    bin_centers: [f64; SPECTRUM_BINS],
    bin_above_nyquist: [bool; SPECTRUM_BINS],
    smoothed: [f32; SPECTRUM_BINS],
}

impl SpectrumAnalyzer {
    pub fn new(sample_rate: f64) -> Self {
        let sr = sample_rate.max(8000.0);
        let mut planner = FftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let scratch_len = fft.get_inplace_scratch_len();

        let mut window = Vec::with_capacity(FFT_SIZE);
        let mut window_sum = 0.0_f64;
        for i in 0..FFT_SIZE {
            let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / ((FFT_SIZE - 1) as f64)).cos());
            window.push(w);
            window_sum += w;
        }
        // Single-sided FFT peak magnitude of a unit-amplitude sine is 0.5 * window_sum.
        let window_norm = 2.0 / window_sum.max(1e-12);

        let df = sr / (FFT_SIZE as f64);
        let nyquist = sr * 0.5;
        let ratio = FREQ_MAX_HZ / FREQ_MIN_HZ;

        let mut bin_ranges = [(0usize, 0usize); SPECTRUM_BINS];
        let mut bin_centers = [0.0_f64; SPECTRUM_BINS];
        let mut bin_above_nyquist = [false; SPECTRUM_BINS];

        for b in 0..SPECTRUM_BINS {
            let t0 = (b as f64) / (SPECTRUM_BINS as f64);
            let t1 = ((b + 1) as f64) / (SPECTRUM_BINS as f64);
            let tc = ((b as f64) + 0.5) / (SPECTRUM_BINS as f64);

            let f_lo = FREQ_MIN_HZ * ratio.powf(t0);
            let f_hi = FREQ_MIN_HZ * ratio.powf(t1);
            let f_c = FREQ_MIN_HZ * ratio.powf(tc);

            if f_lo >= nyquist {
                bin_above_nyquist[b] = true;
                bin_ranges[b] = (1, 0);
                bin_centers[b] = 0.0;
                continue;
            }

            let k_lo = (f_lo / df).clamp(0.0, HALF_BINS as f64);
            let k_hi = (f_hi / df).clamp(0.0, HALF_BINS as f64);
            let k_c = (f_c / df).clamp(0.0, HALF_BINS as f64);

            let start = k_lo.ceil() as usize;
            let end = (k_hi.floor() as usize).min(HALF_BINS);
            bin_ranges[b] = (start, end);
            bin_centers[b] = k_c;
        }

        Self {
            fft,
            ring_buf: vec![0.0; FFT_SIZE],
            write_pos: 0,
            samples_since_fft: 0,
            window,
            window_norm,
            fft_buf: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            mags: vec![0.0; HALF_BINS + 1],
            bin_ranges,
            bin_centers,
            bin_above_nyquist,
            smoothed: [0.0; SPECTRUM_BINS],
        }
    }

    /// Forgets all buffered audio and temporal smoothing without allocating.
    pub fn reset(&mut self) {
        self.ring_buf.fill(0.0);
        self.write_pos = 0;
        self.samples_since_fft = 0;
        self.smoothed = [0.0; SPECTRUM_BINS];
    }

    /// Feeds stereo `f64` samples into the analyzer ring buffer.
    /// When a new FFT hop completes, updates `out_bins` with 64 logarithmically spaced
    /// normalized magnitudes in `[0.0, 1.0]` (`-60..0 dB`) with temporal smoothing and returns `true`.
    /// Performs zero heap allocations.
    pub fn push_stereo(
        &mut self,
        l: &[f64],
        r: &[f64],
        out_bins: &mut [f32; SPECTRUM_BINS],
    ) -> bool {
        let frames = l.len().min(r.len());
        let mut updated = false;

        for i in 0..frames {
            let mono = 0.5 * (l[i] + r[i]);
            self.ring_buf[self.write_pos] = mono;
            self.write_pos = (self.write_pos + 1) & (FFT_SIZE - 1);
            self.samples_since_fft += 1;

            if self.samples_since_fft >= HOP_SIZE {
                self.samples_since_fft = 0;
                self.compute_spectrum();
                updated = true;
            }
        }

        if updated {
            *out_bins = self.smoothed;
        }
        updated
    }

    fn compute_spectrum(&mut self) {
        let mask = FFT_SIZE - 1;
        for i in 0..FFT_SIZE {
            let sample = self.ring_buf[(self.write_pos + i) & mask];
            self.fft_buf[i] = Complex::new(sample * self.window[i], 0.0);
        }

        self.fft
            .process_with_scratch(&mut self.fft_buf, &mut self.fft_scratch);

        for k in 0..=HALF_BINS {
            self.mags[k] = self.fft_buf[k].norm();
        }

        for b in 0..SPECTRUM_BINS {
            let norm = if self.bin_above_nyquist[b] {
                0.0_f32
            } else {
                let (start, end) = self.bin_ranges[b];
                let mag = if start <= end {
                    self.mags[start..=end]
                        .iter()
                        .fold(0.0_f64, |peak, &m| peak.max(m))
                } else {
                    let kc = self.bin_centers[b];
                    let k0 = kc.floor() as usize;
                    let k1 = (k0 + 1).min(HALF_BINS);
                    let frac = kc - (k0 as f64);
                    self.mags[k0] * (1.0 - frac) + self.mags[k1] * frac
                };

                let db = 20.0 * (mag * self.window_norm).max(1e-6).log10();
                ((db - DB_FLOOR) / (-DB_FLOOR)).clamp(0.0, 1.0) as f32
            };

            let prev = self.smoothed[b];
            self.smoothed[b] = if norm > prev {
                ATTACK_ALPHA * norm + (1.0 - ATTACK_ALPHA) * prev
            } else {
                DECAY_ALPHA * prev + (1.0 - DECAY_ALPHA) * norm
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spectrum_1khz_sine_peaks_at_1khz_bin() {
        let sr = 48000.0_f64;
        let freq = 1000.0_f64;
        let mut analyzer = SpectrumAnalyzer::new(sr);
        let mut bins = [0.0_f32; SPECTRUM_BINS];

        let total_frames = 4096;
        let mut signal = Vec::with_capacity(total_frames);
        for i in 0..total_frames {
            signal.push(0.5 * (2.0 * PI * freq * (i as f64) / sr).sin());
        }

        let updated = analyzer.push_stereo(&signal, &signal, &mut bins);
        assert!(updated, "expected spectrum update after 4096 frames");

        let (peak_idx, &peak_val) = bins
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap();

        let expected_idx = (SPECTRUM_BINS as f64) * (freq / FREQ_MIN_HZ).ln()
            / (FREQ_MAX_HZ / FREQ_MIN_HZ).ln();
        assert!(
            ((peak_idx as f64) - expected_idx).abs() <= 1.5,
            "1 kHz sine peaked at bin {peak_idx}, expected near {expected_idx:.2}"
        );
        // 0.5 amplitude = -6 dBFS -> normalized ~0.90
        assert!(
            peak_val > 0.80 && peak_val <= 1.0,
            "unexpected 1 kHz peak amplitude: {peak_val}"
        );
        // All bins strictly in [0.0, 1.0]
        for (idx, &v) in bins.iter().enumerate() {
            assert!(
                (0.0..=1.0).contains(&v),
                "bin {idx} out of bounds: {v}"
            );
        }
    }

    #[test]
    fn test_spectrum_silence_stays_zero() {
        let mut analyzer = SpectrumAnalyzer::new(48000.0);
        let mut bins = [1.0_f32; SPECTRUM_BINS];
        let silence = vec![0.0_f64; 1024];
        assert!(analyzer.push_stereo(&silence, &silence, &mut bins));
        for &v in &bins {
            assert_eq!(v, 0.0);
        }
    }

    #[test]
    fn test_spectrum_reset_matches_a_fresh_analyzer() {
        let tone = |n: usize, freq: f64| -> Vec<f64> {
            (0..n)
                .map(|i| 0.5 * (2.0 * PI * freq * (i as f64) / 48000.0).sin())
                .collect()
        };
        let mut used = SpectrumAnalyzer::new(48000.0);
        let mut fresh = SpectrumAnalyzer::new(48000.0);
        let (mut used_bins, mut fresh_bins) = ([0.0_f32; SPECTRUM_BINS], [0.0_f32; SPECTRUM_BINS]);

        // Stop mid-hop so leftover samples and the hop counter must be cleared as well.
        let old = tone(4321, 200.0);
        used.push_stereo(&old, &old, &mut used_bins);
        used.reset();

        let next = tone(2048, 5000.0);
        assert!(used.push_stereo(&next, &next, &mut used_bins));
        assert!(fresh.push_stereo(&next, &next, &mut fresh_bins));
        assert_eq!(used_bins, fresh_bins);
    }
}
