use std::f64::consts::PI;

const OVERSAMPLE: usize = 4;
const TAPS_PER_PHASE: usize = 12;

/// 4x Oversampled True-Peak Limiter in 64-bit float (`f64`).
/// Uses an ITU-R BS.1770-4 style 4x polyphase Blackman-windowed sinc FIR peak detector
/// (12 taps per phase = 48-tap prototype) to prevent inter-sample overs and digital clipping
/// before hitting the output DAC.
pub struct TruePeakLimiter {
    ceiling_lin: f64,
    gain: f64,
    attack_coeff: f64,
    release_coeff: f64,
    // Precomputed 4-phase x 12-tap windowed-sinc FIR interpolation coefficients
    polyphase_coeffs: [[f64; TAPS_PER_PHASE]; OVERSAMPLE],
    // 12-sample circular history per channel for 4x polyphase peak estimation
    hist_l: [f64; TAPS_PER_PHASE],
    hist_r: [f64; TAPS_PER_PHASE],
    hist_idx: usize,
    // Small lookahead delay (1.5ms) so attack clamps peaks cleanly without hard clipping
    delay_l: Vec<f64>,
    delay_r: Vec<f64>,
    delay_idx: usize,
}

impl TruePeakLimiter {
    fn build_polyphase_coeffs() -> [[f64; TAPS_PER_PHASE]; OVERSAMPLE] {
        let mut coeffs = [[0.0_f64; TAPS_PER_PHASE]; OVERSAMPLE];
        let half_width = (TAPS_PER_PHASE / 2) as f64; // 6.0

        for (p, phase) in coeffs.iter_mut().enumerate() {
            let frac = (p as f64) / (OVERSAMPLE as f64);
            let mut sum = 0.0_f64;
            for (k, tap) in phase.iter_mut().enumerate() {
                // Center tap k = 5 aligns with fractional delay p / 4
                let t = (k as f64 - 5.0) - frac;
                let sinc = if t.abs() < 1e-12 {
                    1.0
                } else {
                    let pt = PI * t;
                    pt.sin() / pt
                };
                // Zero-phase Blackman window across [-6, +6]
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
        let lookahead_samples = ((sr * 0.0015).round() as usize).clamp(16, 512);
        let attack_coeff = (-1.0 / (sr * 0.0005)).exp();
        let release_coeff = (-1.0 / (sr * 0.080)).exp();

        Self {
            ceiling_lin: 10.0_f64.powf(ceiling_db.min(-0.05) / 20.0),
            gain: 1.0,
            attack_coeff,
            release_coeff,
            polyphase_coeffs: Self::build_polyphase_coeffs(),
            hist_l: [0.0; TAPS_PER_PHASE],
            hist_r: [0.0; TAPS_PER_PHASE],
            hist_idx: 0,
            delay_l: vec![0.0; lookahead_samples],
            delay_r: vec![0.0; lookahead_samples],
            delay_idx: 0,
        }
    }

    #[allow(dead_code)]
    pub fn set_sample_rate(&mut self, sample_rate: f64) {
        let ceiling_db = 20.0 * self.ceiling_lin.log10();
        *self = Self::new(sample_rate, ceiling_db);
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.gain = 1.0;
        self.hist_l = [0.0; TAPS_PER_PHASE];
        self.hist_r = [0.0; TAPS_PER_PHASE];
        self.hist_idx = 0;
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.delay_idx = 0;
    }

    #[inline]
    fn estimate_4x_peak(&self, hist: &[f64; TAPS_PER_PHASE]) -> f64 {
        // Phase 0 matches the exact sample instant at center tap k = 5
        let mut center = self.hist_idx + 5;
        if center >= TAPS_PER_PHASE {
            center -= TAPS_PER_PHASE;
        }
        let mut peak = hist[center].abs();

        // Phases 1, 2, 3 evaluate fractional inter-sample instants 0.25, 0.50, 0.75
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

    #[inline]
    pub fn process_sample(&mut self, l: f64, r: f64) -> (f64, f64) {
        self.hist_l[self.hist_idx] = l;
        self.hist_r[self.hist_idx] = r;
        self.hist_idx += 1;
        if self.hist_idx == TAPS_PER_PHASE {
            self.hist_idx = 0;
        }

        let tp_l = self.estimate_4x_peak(&self.hist_l);
        let tp_r = self.estimate_4x_peak(&self.hist_r);

        let peak = tp_l.max(tp_r);
        let desired_gain = if peak > self.ceiling_lin {
            self.ceiling_lin / peak
        } else {
            1.0
        };

        if desired_gain < self.gain {
            self.gain = self.attack_coeff * self.gain + (1.0 - self.attack_coeff) * desired_gain;
        } else {
            self.gain = self.release_coeff * self.gain + (1.0 - self.release_coeff) * desired_gain;
        }

        let dl = self.delay_l[self.delay_idx];
        let dr = self.delay_r[self.delay_idx];
        self.delay_l[self.delay_idx] = l;
        self.delay_r[self.delay_idx] = r;
        self.delay_idx = (self.delay_idx + 1) % self.delay_l.len();

        // Hard safety clamp at ceiling in case of instantaneous transient faster than lookahead
        let out_l = (dl * self.gain).clamp(-self.ceiling_lin, self.ceiling_lin);
        let out_r = (dr * self.gain).clamp(-self.ceiling_lin, self.ceiling_lin);
        (out_l, out_r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            max_out <= ceiling + 1e-9,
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
            if i >= 24 {
                let tp = lim.estimate_4x_peak(&lim.hist_l);
                max_tp = max_tp.max(tp);
            }
        }

        let err_db = 20.0 * (max_tp / true_amp).log10();
        assert!(
            err_db.abs() <= 0.15,
            "True peak estimation error too large: max_tp={max_tp:.6}, exact={true_amp:.6}, err_db={err_db:+.4}"
        );
    }
}
