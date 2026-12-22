use std::f64::consts::PI;

/// 4x Oversampled True-Peak Limiter in 64-bit float (`f64`).
/// Prevents inter-sample overs and digital clipping before hitting the output DAC.
pub struct TruePeakLimiter {
    ceiling_lin: f64,
    gain: f64,
    attack_coeff: f64,
    release_coeff: f64,
    // Previous 3 stereo samples for Catmull-Rom cubic 4x inter-sample peak estimation
    hist_l: [f64; 3],
    hist_r: [f64; 3],
    // Small lookahead delay (1ms) so attack clamps peaks cleanly without hard clipping
    delay_l: Vec<f64>,
    delay_r: Vec<f64>,
    delay_idx: usize,
}

impl TruePeakLimiter {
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
            hist_l: [0.0; 3],
            hist_r: [0.0; 3],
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
        self.hist_l = [0.0; 3];
        self.hist_r = [0.0; 3];
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.delay_idx = 0;
    }

    #[inline]
    fn estimate_4x_peak(y0: f64, y1: f64, y2: f64, y3: f64) -> f64 {
        let mut peak = y1.abs().max(y2.abs());
        // Catmull-Rom spline at t = 0.25, 0.5, 0.75 between y1 and y2
        let a = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
        let b = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c = -0.5 * y0 + 0.5 * y2;
        let d = y1;

        for &t in &[0.25_f64, 0.5_f64, 0.75_f64] {
            let val = ((a * t + b) * t + c) * t + d;
            peak = peak.max(val.abs());
        }
        peak
    }

    #[inline]
    pub fn process_sample(&mut self, l: f64, r: f64) -> (f64, f64) {
        let tp_l = Self::estimate_4x_peak(self.hist_l[0], self.hist_l[1], self.hist_l[2], l);
        let tp_r = Self::estimate_4x_peak(self.hist_r[0], self.hist_r[1], self.hist_r[2], r);

        self.hist_l[0] = self.hist_l[1];
        self.hist_l[1] = self.hist_l[2];
        self.hist_l[2] = l;

        self.hist_r[0] = self.hist_r[1];
        self.hist_r[1] = self.hist_r[2];
        self.hist_r[2] = r;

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
        let _ = PI; // keep import clean if needed later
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
}
