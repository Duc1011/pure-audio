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

        // Low-pass filter for crossfeed channel (simulates head-shadowing delay/attenuation)
        let g_lo = 1.0 / (feed_ratio + 1.0);
        let x_lo = (-2.0 * PI * fc / sr).exp();
        self.a0_lo = g_lo * (1.0 - x_lo);
        self.b1_lo = x_lo;

        // High-shelf boost on direct channel to preserve tonal balance
        let fc_hi = fc * (feed_ratio / (feed_ratio - 1.0)).max(1.05);
        let g_hi = 1.0 - g_lo;
        let x_hi = (-2.0 * PI * fc_hi / sr).exp();
        let norm = 1.0 / (1.0 - x_hi + g_hi * (1.0 + x_hi));
        // Simple 1st-order shelf approximation normalized to unit DC gain + gentle HF lift
        let _ = norm;
        self.b1_hi = x_hi;
        self.a0_hi = 1.0 - g_lo * (1.0 - x_hi);
        self.a1_hi = -x_hi * (1.0 - g_lo * 0.5);
        // Normalize DC gain to ~1.0 when combined with crossfeed
        let dc_gain = (self.a0_hi + self.a1_hi) / (1.0 - self.b1_hi);
        let target_direct_dc = 1.0 - g_lo;
        if dc_gain.abs() > 1e-9 {
            let scale = target_direct_dc / dc_gain;
            self.a0_hi *= scale;
            self.a1_hi *= scale;
        }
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
    pub fn process_sample(&mut self, l: f64, r: f64) -> (f64, f64) {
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
}
