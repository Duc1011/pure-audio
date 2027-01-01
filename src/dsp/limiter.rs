use std::f64::consts::PI;

const OVERSAMPLE: usize = 8;
const TAPS_PER_PHASE: usize = 24;
// Polyphase detector center tap k = 11 aligns phase 0 with an 11-sample delay relative to newest input.
const DETECTOR_DELAY_SAMPLES: usize = 11;
// Small 0.15 dB detector guard covers worst-case 16x reconstruction beyond 8x (ITU-R BS.1770 practice)
const DETECTOR_GUARD_DB: f64 = 0.15;

/// 8x Oversampled True-Peak Limiter in 64-bit float (`f64`).
/// Uses an ITU-R BS.1770-4 style 8x polyphase Blackman-windowed sinc FIR peak detector
/// (24 taps per phase = 192-tap prototype) driving a lookahead sliding-window minimum
/// gain hold + boxcar moving-average attack envelope with smooth exponential release.
/// Zero heap allocations in `process_sample()`.
pub struct TruePeakLimiter {
    ceiling_lin: f64,
    detector_ceiling_lin: f64,
    env_gain: f64,
    release_coeff: f64,
    // Precomputed 8-phase x 24-tap windowed-sinc FIR interpolation coefficients
    polyphase_coeffs: [[f64; TAPS_PER_PHASE]; OVERSAMPLE],
    // 24-sample circular history per channel for 8x polyphase peak estimation
    hist_l: [f64; TAPS_PER_PHASE],
    hist_r: [f64; TAPS_PER_PHASE],
    hist_idx: usize,
    // Lookahead audio delay line aligned with detector delay + envelope ramp
    delay_l: Vec<f64>,
    delay_r: Vec<f64>,
    delay_idx: usize,
    // Sliding-window minimum gain hold covering the entire lookahead + sinc footprint
    hold_ring: Vec<f64>,
    hold_idx: usize,
    // Boxcar moving-average FIR smoothing for zero-overshoot, click-free attack
    avg_ring: Vec<f64>,
    avg_idx: usize,
    inv_avg_len: f64,
}

impl TruePeakLimiter {
    fn build_polyphase_coeffs() -> [[f64; TAPS_PER_PHASE]; OVERSAMPLE] {
        let mut coeffs = [[0.0_f64; TAPS_PER_PHASE]; OVERSAMPLE];
        let half_width = (TAPS_PER_PHASE / 2) as f64; // 12.0

        for (p, phase) in coeffs.iter_mut().enumerate() {
            let frac = (p as f64) / (OVERSAMPLE as f64);
            let mut sum = 0.0_f64;
            for (k, tap) in phase.iter_mut().enumerate() {
                // Center tap k = 11 aligns with fractional delay p / 8
                let t = (k as f64 - DETECTOR_DELAY_SAMPLES as f64) - frac;
                let sinc = if t.abs() < 1e-12 {
                    1.0
                } else {
                    let pt = PI * t;
                    pt.sin() / pt
                };
                // Zero-phase Blackman window across [-12, +12]
                let window = if t.abs() >= half_width {
                    0.0
                } else {
                    let wt = PI * t / half_width;
                    0.42 + 0.5 * wt.cos() + 0.08 * (2.0 * wt).cos()
                };
                let h = sinc * window;
                *tap = h;
                sum += h;
            }
            // Normalize each phase to exact unity DC gain
            if sum.abs() > 1e-12 {
                let inv_sum = 1.0 / sum;
                for tap in phase.iter_mut() {
                    *tap *= inv_sum;
                }
            }
        }
        coeffs
    }

    pub fn new(sample_rate: f64, ceiling_db: f64) -> Self {
        let sr = sample_rate.max(8000.0);
        // 2.0 ms lookahead ramp guarantees zero-overshoot gain reduction before transient arrives
        let lookahead_samples = ((sr * 0.002).round() as usize).clamp(32, 512);
        // Hold minimum gain across full lookahead + 32 samples (24-sample sinc footprint)
        let hold_len = lookahead_samples + 32;
        // Delay audio by lookahead + detector group delay (+2 samples safety margin)
        let delay_len = lookahead_samples + DETECTOR_DELAY_SAMPLES + 2;
        let release_coeff = (-1.0 / (sr * 0.080)).exp();
        let ceiling_lin = 10.0_f64.powf(ceiling_db.min(-0.05) / 20.0);
        let detector_ceiling_lin = ceiling_lin * 10.0_f64.powf(-DETECTOR_GUARD_DB / 20.0);

        Self {
            ceiling_lin,
            detector_ceiling_lin,
            env_gain: 1.0,
            release_coeff,
            polyphase_coeffs: Self::build_polyphase_coeffs(),
            hist_l: [0.0; TAPS_PER_PHASE],
            hist_r: [0.0; TAPS_PER_PHASE],
            hist_idx: 0,
            delay_l: vec![0.0; delay_len],
            delay_r: vec![0.0; delay_len],
            delay_idx: 0,
            hold_ring: vec![1.0; hold_len],
            hold_idx: 0,
            avg_ring: vec![1.0; lookahead_samples],
            avg_idx: 0,
            inv_avg_len: 1.0 / (lookahead_samples as f64),
        }
    }

    #[allow(dead_code)]
    pub fn set_sample_rate(&mut self, sample_rate: f64) {
        let ceiling_db = 20.0 * self.ceiling_lin.log10();
        *self = Self::new(sample_rate, ceiling_db);
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.env_gain = 1.0;
        self.hist_l = [0.0; TAPS_PER_PHASE];
        self.hist_r = [0.0; TAPS_PER_PHASE];
        self.hist_idx = 0;
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.delay_idx = 0;
        self.hold_ring.fill(1.0);
        self.hold_idx = 0;
        self.avg_ring.fill(1.0);
        self.avg_idx = 0;
    }

    #[inline]
    pub fn delay_samples(&self) -> usize {
        self.delay_l.len()
    }

    #[inline]
    fn estimate_8x_peak(&self, hist: &[f64; TAPS_PER_PHASE]) -> f64 {
        // Phase 0 matches the exact sample instant at center tap k = 11
        let mut center = self.hist_idx + DETECTOR_DELAY_SAMPLES;
        if center >= TAPS_PER_PHASE {
            center -= TAPS_PER_PHASE;
        }
        let mut peak = hist[center].abs();

        // Phases 1..7 evaluate fractional inter-sample instants p / 8 (0.125 .. 0.875)
        for phase in &self.polyphase_coeffs[1..] {
            let mut acc = 0.0_f64;
            let mut pos = self.hist_idx;
            for &coeff in phase {
                acc += coeff * hist[pos];
                pos += 1;
                if pos == TAPS_PER_PHASE {
                    pos = 0;
                }
            }
            peak = peak.max(acc.abs());
        }
        peak
    }

    #[allow(dead_code)]
    #[inline]
    pub fn process_sample(&mut self, l: f64, r: f64) -> (f64, f64) {
        self.process_sample_with_bypass(l, r, true)
    }

    #[inline]
    pub fn process_sample_with_bypass(&mut self, mut l: f64, mut r: f64, enabled: bool) -> (f64, f64) {
        if !l.is_finite() {
            l = 0.0;
        }
        if !r.is_finite() {
            r = 0.0;
        }
        self.hist_l[self.hist_idx] = l;
        self.hist_r[self.hist_idx] = r;
        self.hist_idx += 1;
        if self.hist_idx == TAPS_PER_PHASE {
            self.hist_idx = 0;
        }

        // Always advance detector history, gain envelope, and audio delay every sample
        // so bypass keeps constant latency and never replays stale audio on re-enable.
        // When bypassed, feed raw_gain = 1.0 so gain smoothly ramps back to unity.
        let raw_gain = if enabled {
            let tp_l = self.estimate_8x_peak(&self.hist_l);
            let tp_r = self.estimate_8x_peak(&self.hist_r);
            let peak = tp_l.max(tp_r);

            // Compute required instantaneous gain reduction for the detected true peak
            if peak > self.detector_ceiling_lin {
                self.detector_ceiling_lin / peak
            } else {
                1.0
            }
        } else {
            1.0
        };

        // Hold the minimum gain across the full lookahead + sinc reconstruction footprint
        self.hold_ring[self.hold_idx] = raw_gain;
        self.hold_idx += 1;
        if self.hold_idx == self.hold_ring.len() {
            self.hold_idx = 0;
        }
        let mut held_gain = 1.0_f64;
        for &g in &self.hold_ring {
            if g < held_gain {
                held_gain = g;
            }
        }

        // Instant drop to held minimum, smooth exponential release otherwise
        if held_gain < self.env_gain {
            self.env_gain = held_gain;
        } else {
            self.env_gain =
                self.release_coeff * self.env_gain + (1.0 - self.release_coeff) * held_gain;
        }

        // Boxcar moving-average smoothing over lookahead_samples (exact sum, zero float drift)
        self.avg_ring[self.avg_idx] = self.env_gain;
        self.avg_idx += 1;
        if self.avg_idx == self.avg_ring.len() {
            self.avg_idx = 0;
        }
        let mut sum = 0.0_f64;
        for &g in &self.avg_ring {
            sum += g;
        }
        let gain = sum * self.inv_avg_len;

        // Read time-aligned delayed sample and push current sample
        let dl = self.delay_l[self.delay_idx];
        let dr = self.delay_r[self.delay_idx];
        self.delay_l[self.delay_idx] = l;
        self.delay_r[self.delay_idx] = r;
        self.delay_idx += 1;
        if self.delay_idx == self.delay_l.len() {
            self.delay_idx = 0;
        }

        // Pure envelope gain limiting — no hard per-sample clipper needed to enforce true peak
        (dl * gain, dr * gain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfft::{num_complex::Complex, FftPlanner};

    fn measure_16x_fft_true_peak_db(signal: &[f64]) -> f64 {
        let n = signal.len();
        let os = 16usize;
        let m = n * os;
        let mut planner = FftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(m);

        let mut buf: Vec<Complex<f64>> = signal.iter().map(|&v| Complex::new(v, 0.0)).collect();
        fwd.process(&mut buf);

        let mut up = vec![Complex::new(0.0, 0.0); m];
        let half = n / 2;
        up[0] = buf[0];
        for k in 1..half {
            up[k] = buf[k];
            up[m - k] = buf[n - k];
        }
        // Split Nyquist bin symmetrically
        up[half] = buf[half] * 0.5;
        up[m - half] = buf[half] * 0.5;

        inv.process(&mut up);
        let scale = 1.0 / (n as f64);
        let max_tp = up
            .iter()
            .fold(0.0_f64, |acc, c| acc.max((c.re * scale).abs()));
        20.0 * max_tp.max(1e-12).log10()
    }

    #[test]
    fn test_limiter_clamps_hot_signal_below_ceiling() {
        let mut lim = TruePeakLimiter::new(48000.0, -0.3);
        let ceiling = 10.0_f64.powf(-0.3 / 20.0);
        let mut max_out = 0.0_f64;

        for i in 0..2000 {
            let s = 2.5 * (2.0 * PI * 440.0 * (i as f64) / 48000.0).sin();
            let (ol, or) = lim.process_sample(s, -s);
            max_out = max_out.max(ol.abs()).max(or.abs());
        }

        assert!(
            max_out <= ceiling + 1e-3,
            "Limiter exceeded ceiling: max_out={max_out}, ceiling={ceiling}"
        );
        assert!(max_out > ceiling * 0.7, "Limiter over-attenuated signal: {max_out}");
    }

    #[test]
    fn test_true_peak_bs1770_fs4_accuracy() {
        let sr = 48000.0;
        let freq = 12000.0; // fs / 4
        let true_amp = 0.966_f64;
        let mut lim = TruePeakLimiter::new(sr, -0.1);
        let mut max_tp = 0.0_f64;

        for i in 0..200 {
            let s = true_amp * (2.0 * PI * freq * (i as f64) / sr + PI / 4.0).sin();
            lim.hist_l[lim.hist_idx] = s;
            lim.hist_idx = (lim.hist_idx + 1) % TAPS_PER_PHASE;
            if i >= 48 {
                let tp = lim.estimate_8x_peak(&lim.hist_l);
                max_tp = max_tp.max(tp);
            }
        }

        let err_db = 20.0 * (max_tp / true_amp).log10();
        assert!(
            err_db.abs() <= 0.15,
            "True peak estimation error too large: max_tp={max_tp:.6}, exact={true_amp:.6}, err_db={err_db:+.4}"
        );
    }

    #[test]
    fn test_limiter_two_sample_impulse_pair_16x_fft_true_peak() {
        // Exact Codex repro: 48 kHz, every 600 samples put [0.96, 0.96], rest 0.0.
        // Previously produced -0.420 dBFS sample peak but +1.379 dBTP on 16x FFT!
        let n = 4096usize;
        let mut lim = TruePeakLimiter::new(48000.0, -0.3);
        let mut out_f64 = Vec::with_capacity(n);
        let mut out_pcm24 = Vec::with_capacity(n);

        for i in 0..(n + 2048) {
            let s = if (100..).contains(&i) && ((i - 100) % 600 == 0 || (i - 100) % 600 == 1) {
                0.96
            } else {
                0.0
            };
            let (ol, _) = lim.process_sample(s, s);
            if i >= 1024 && out_f64.len() < n {
                out_f64.push(ol);
                let q = (ol.clamp(-1.0, 1.0) * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0)
                    / 8_388_608.0;
                out_pcm24.push(q);
            }
        }

        let tp_f64 = measure_16x_fft_true_peak_db(&out_f64);
        let tp_pcm24 = measure_16x_fft_true_peak_db(&out_pcm24);
        assert!(
            tp_f64 <= -0.30,
            "Two-sample pair exceeded -0.30 dBTP (f64): {tp_f64:+.3} dBTP"
        );
        assert!(
            tp_pcm24 <= -0.30,
            "Two-sample pair exceeded -0.30 dBTP (PCM24): {tp_pcm24:+.3} dBTP"
        );
    }

    #[test]
    fn test_limiter_12khz_pi_over_4_16x_fft_true_peak() {
        let sr = 48000.0;
        let n = 4096usize;
        let mut lim = TruePeakLimiter::new(sr, -0.3);
        let mut out_f64 = Vec::with_capacity(n);

        for i in 0..(n + 2048) {
            let x = (2.0 * PI * 12000.0 * (i as f64) / sr + PI / 4.0).cos();
            let s = x * (0.96 / (0.5_f64.sqrt()));
            let (ol, _) = lim.process_sample(s, s);
            if i >= 1024 && out_f64.len() < n {
                out_f64.push(ol);
            }
        }

        let tp_db = measure_16x_fft_true_peak_db(&out_f64);
        assert!(
            tp_db <= -0.30,
            "12 kHz + pi/4 exceeded -0.30 dBTP: {tp_db:+.3} dBTP"
        );
    }

    #[test]
    fn test_limiter_high_freq_cosine_phase_sweep_below_ceiling() {
        let sr = 48000.0;
        let freqs = [12000.0, 16000.0, 18000.0, 20000.0, 21000.0, 22000.0];
        let phases = [0.0, PI / 8.0, PI / 4.0, 3.0 * PI / 8.0];
        // n = 4800 (0.1 s @ 48 kHz) contains an exact integer number of cycles for every freq above.
        let n = 4800usize;

        for &freq in &freqs {
            for &phase in &phases {
                let raw: Vec<f64> = (0..(n + 2048))
                    .map(|i| (2.0 * PI * freq * (i as f64) / sr + phase).cos())
                    .collect();
                let sample_peak = raw.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
                let scale = 0.99 / sample_peak;

                let mut lim = TruePeakLimiter::new(sr, -0.3);
                let mut out_f64 = Vec::with_capacity(n);
                for (i, &v) in raw.iter().enumerate() {
                    let s = v * scale;
                    let (ol, _) = lim.process_sample(s, s);
                    if i >= 1024 && out_f64.len() < n {
                        out_f64.push(ol);
                    }
                }

                let tp_db = measure_16x_fft_true_peak_db(&out_f64);
                assert!(
                    tp_db <= -0.30,
                    "{freq:.0} Hz phase={phase:.4} exceeded -0.30 dBTP: {tp_db:+.3} dBTP"
                );
            }
        }

        // Verify a normal 1 kHz -1.0 dBFS sine remains untouched (within 0.01 dB)
        let amp = 10.0_f64.powf(-1.0 / 20.0);
        let mut lim = TruePeakLimiter::new(sr, -0.3);
        let mut max_out = 0.0_f64;
        for i in 0..4096 {
            let s = amp * (2.0 * PI * 1000.0 * (i as f64) / sr).sin();
            let (ol, _) = lim.process_sample(s, s);
            if i >= 1024 {
                max_out = max_out.max(ol.abs());
            }
        }
        let err_db = (20.0 * (max_out / amp).log10()).abs();
        assert!(
            err_db <= 0.01,
            "1 kHz -1.0 dBFS sine altered by {err_db:.4} dB (max_out={max_out:.6}, amp={amp:.6})"
        );
    }

    #[test]
    fn test_limiter_quiet_signal_transparent() {
        let mut lim = TruePeakLimiter::new(48000.0, -0.3);
        let amp = 10.0_f64.powf(-3.0 / 20.0); // -3 dBFS
        let delay_len = lim.delay_l.len();
        let mut input = Vec::with_capacity(2048);
        let mut output = Vec::with_capacity(2048);

        for i in 0..2048 {
            let s = amp * (2.0 * PI * 1000.0 * (i as f64) / 48000.0).sin();
            input.push(s);
            let (ol, _) = lim.process_sample(s, s);
            output.push(ol);
        }

        let mut max_err = 0.0_f64;
        for i in (delay_len + 16)..2048 {
            max_err = max_err.max((output[i] - input[i - delay_len]).abs());
        }
        assert!(max_err < 1e-12, "Quiet signal was altered: max_err={max_err}");
    }

    #[test]
    fn test_limiter_bypass_constant_latency_no_stale_replay() {
        let sr = 48000.0;
        let mut lim = TruePeakLimiter::new(sr, -0.3);
        let delay_len = lim.delay_l.len();
        assert_eq!(delay_len, 109);

        // Prime limiter with loud 997 Hz tone while enabled
        for i in 0..4800 {
            let s = 0.8 * (2.0 * PI * 997.0 * (i as f64) / sr).sin();
            let _ = lim.process_sample_with_bypass(s, -s, true);
        }

        // Disable limiter during 300 ms silence (14400 samples @ 48 kHz)
        for _ in 0..14_400 {
            let _ = lim.process_sample_with_bypass(0.0, 0.0, false);
        }

        // Re-enable during silence: output must be strictly 0.0 (zero stale 109-sample replay)
        let mut max_after_reenable = 0.0_f64;
        for _ in 0..2048 {
            let (ol, or) = lim.process_sample_with_bypass(0.0, 0.0, true);
            max_after_reenable = max_after_reenable.max(ol.abs()).max(or.abs());
        }
        assert_eq!(
            max_after_reenable, 0.0,
            "Stale audio replayed after bypass silence: max={max_after_reenable}"
        );

        // Feed an impulse while bypassed, then re-enable before it exits delay_len:
        // must appear exactly once at t + delay_len with no duplicate or drop.
        let impulse_at = 20usize;
        let reenable_at = 50usize;
        let mut peaks = Vec::new();
        for t in 0..(delay_len + 128) {
            let s = if t == impulse_at { 0.5 } else { 0.0 };
            let enabled = t >= reenable_at;
            let (ol, or) = lim.process_sample_with_bypass(s, s, enabled);
            if ol.abs() > 1e-6 || or.abs() > 1e-6 {
                peaks.push((t, ol, or));
            }
        }
        assert_eq!(
            peaks.len(),
            1,
            "Expected single impulse peak across off->on, got: {peaks:?}"
        );
        assert_eq!(peaks[0].0, impulse_at + delay_len);
        assert!((peaks[0].1 - 0.5).abs() < 1e-12);
        assert!((peaks[0].2 - 0.5).abs() < 1e-12);
    }

    #[test]
    fn test_limiter_nan_inf_finite_output() {
        let mut lim = TruePeakLimiter::new(48000.0, -0.3);
        let inputs = [
            (0.5, -0.5),
            (f64::NAN, 0.2),
            (0.2, f64::NAN),
            (f64::INFINITY, f64::NEG_INFINITY),
            (f64::NEG_INFINITY, f64::INFINITY),
            (0.3, -0.3),
        ];
        for i in 0..512 {
            let (l, r) = if i < inputs.len() { inputs[i] } else { (0.1, -0.1) };
            let (ol, or) = lim.process_sample_with_bypass(l, r, true);
            assert!(
                ol.is_finite() && or.is_finite(),
                "Non-finite limiter output at sample {i}: ({ol}, {or})"
            );
        }
    }
}
