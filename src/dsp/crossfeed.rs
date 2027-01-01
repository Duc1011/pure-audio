use std::f64::consts::PI;

/// Bauer Stereophonic-to-Binaural (BS2B) style crossfeed in 64-bit float (`f64`).
/// Gently blends frequency-shaped cross-channel leakage (~700 Hz / 4.5 dB default)
/// so wired headphones sound less fatiguing ("in-your-head") without muddying stereo separation.
pub struct Bs2bCrossfeed {
    a0_lo: f64,
    b1_lo: f64,
    a0_hi: f64,
    a1_hi: f64,
    b1_hi: f64,
    z1_lo_l: f64,
    z1_lo_r: f64,
    z1_hi_l: f64,
    z1_hi_r: f64,
    x1_hi_l: f64,
    x1_hi_r: f64,
}

impl Bs2bCrossfeed {
    /// Creates a BS2B crossfeed filter (`fcut_hz = 700.0`, `feed_db = 4.5` is standard gentle audiophile setting).
    pub fn new(sample_rate: f64, fcut_hz: f64, feed_db: f64) -> Self {
        let mut cf = Self {
            a0_lo: 0.0,
            b1_lo: 0.0,
            a0_hi: 1.0,
            a1_hi: 0.0,
            b1_hi: 0.0,
            z1_lo_l: 0.0,
            z1_lo_r: 0.0,
            z1_hi_l: 0.0,
            z1_hi_r: 0.0,
            x1_hi_l: 0.0,
            x1_hi_r: 0.0,
        };
        cf.configure(sample_rate, fcut_hz, feed_db);
        cf
    }

    pub fn configure(&mut self, sample_rate: f64, fcut_hz: f64, feed_db: f64) {
        let sr = sample_rate.max(8000.0);
        let fc = fcut_hz.clamp(200.0, 2000.0);
        let feed_ratio = 10.0_f64.powf(feed_db.clamp(1.0, 15.0) / 20.0);

        // Exact complementary unity-sum 1st-order BS2B crossfeed:
        // H_lo(z) = a0_lo / (1 - x*z^-1), H_hi(z) = (a0_hi + a1_hi*z^-1) / (1 - x*z^-1)
        // with b1_lo = b1_hi = x, a0_lo = g_lo*(1-x), a0_hi = 1 - g_lo*(1-x), a1_hi = -x,
        // so H_hi(z) + H_lo(z) == 1.0 at ALL frequencies (0 dB mono coloration, 0 deg phase error).
        let x = (-2.0 * PI * fc / sr).exp();
        let g_lo = 1.0 / (1.0 + feed_ratio);

        self.b1_lo = x;
        self.a0_lo = g_lo * (1.0 - x);

        self.b1_hi = x;
        self.a0_hi = 1.0 - g_lo * (1.0 - x);
        self.a1_hi = -x;

        self.reset();
    }

    pub fn reset(&mut self) {
        self.z1_lo_l = 0.0;
        self.z1_lo_r = 0.0;
        self.z1_hi_l = 0.0;
        self.z1_hi_r = 0.0;
        self.x1_hi_l = 0.0;
        self.x1_hi_r = 0.0;
    }

    #[inline]
    pub fn process_sample(&mut self, mut l: f64, mut r: f64) -> (f64, f64) {
        if !l.is_finite() {
            l = 0.0;
        }
        if !r.is_finite() {
            r = 0.0;
        }
        // Direct high-shelved paths
        let hi_l = self.a0_hi * l + self.a1_hi * self.x1_hi_l + self.b1_hi * self.z1_hi_l;
        self.x1_hi_l = l;
        self.z1_hi_l = hi_l;

        let hi_r = self.a0_hi * r + self.a1_hi * self.x1_hi_r + self.b1_hi * self.z1_hi_r;
        self.x1_hi_r = r;
        self.z1_hi_r = hi_r;

        // Cross-channel low-pass paths
        let lo_l = self.a0_lo * l + self.b1_lo * self.z1_lo_l;
        self.z1_lo_l = lo_l;

        let lo_r = self.a0_lo * r + self.b1_lo * self.z1_lo_r;
        self.z1_lo_r = lo_r;

        (hi_l + lo_r, hi_r + lo_l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crossfeed_mono_preserves_unity() {
        let mut cf = Bs2bCrossfeed::new(48000.0, 700.0, 4.5);
        let mut last_l = 0.0;
        for _ in 0..4000 {
            let (ol, or) = cf.process_sample(0.5, 0.5);
            assert!((ol - or).abs() < 1e-12);
            last_l = ol;
        }
        assert!((last_l - 0.5).abs() < 1e-3, "last_l={last_l}");
    }

    #[test]
    fn test_crossfeed_mono_flat_across_spectrum() {
        let sr = 48000.0;
        let freqs = [50.0, 200.0, 700.0, 2000.0, 5000.0, 10000.0, 18000.0];

        for &freq in &freqs {
            let mut cf = Bs2bCrossfeed::new(sr, 700.0, 4.5);
            let mut in_sq = 0.0_f64;
            let mut out_sq = 0.0_f64;
            let mut max_phase_diff = 0.0_f64;

            for i in 0..8000 {
                let s = 0.5 * (2.0 * PI * freq * (i as f64) / sr).sin();
                let (ol, or) = cf.process_sample(s, s);
                assert!((ol - or).abs() < 1e-12, "freq={freq}: L/R mismatch {ol} vs {or}");
                if i >= 4000 {
                    in_sq += s * s;
                    out_sq += ol * ol;
                    max_phase_diff = max_phase_diff.max((ol - s).abs());
                }
            }

            let gain_db = 20.0 * (out_sq.sqrt() / in_sq.sqrt()).log10();
            assert!(
                gain_db.abs() <= 0.15,
                "freq={freq} Hz: mono gain deviation {gain_db:+.4} dB exceeds +/-0.15 dB"
            );
            assert!(
                max_phase_diff < 1e-9,
                "freq={freq} Hz: mono waveform/phase error {max_phase_diff:.3e}"
            );
        }
    }

    #[test]
    fn test_crossfeed_nan_inf_recovery() {
        let mut cf = Bs2bCrossfeed::new(48000.0, 700.0, 4.5);
        for &(l, r) in &[
            (f64::NAN, 0.5),
            (0.5, f64::NAN),
            (f64::INFINITY, f64::NEG_INFINITY),
            (f64::NAN, f64::NAN),
        ] {
            let (ol, or) = cf.process_sample(l, r);
            assert!(ol.is_finite() && or.is_finite(), "Non-finite output for ({l}, {r}): ({ol}, {or})");
        }
        let mut last = 0.0_f64;
        for _ in 0..4000 {
            let (ol, or) = cf.process_sample(0.5, 0.5);
            assert!(ol.is_finite() && or.is_finite());
            last = ol;
        }
        assert!((last - 0.5).abs() < 1e-3, "Crossfeed failed to recover: last={last}");
    }
}
