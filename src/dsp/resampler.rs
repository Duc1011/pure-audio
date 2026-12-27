use rubato::{FftFixedIn, Resampler};

/// High-precision `f64` stereo FFT resampler backed by `rubato::FftFixedIn<f64>`.
/// Scales input chunk size with downsampling ratio so antialiasing stopband stays steep
/// across all common pairs (`44.1 / 48 / 88.2 / 96 / 176.4 / 192 kHz`).
/// Acts as zero-overhead pass-through when `in_rate == out_rate`.
pub struct StereoResampler {
    inner: Option<FftFixedIn<f64>>,
    chunk_size_in: usize,
    in_l: Vec<f64>,
    in_r: Vec<f64>,
    out_l: Vec<f64>,
    out_r: Vec<f64>,
    fill: usize,
    has_pending: bool,
    error_count: u64,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        if in_rate == out_rate {
            return Self {
                inner: None,
                chunk_size_in: 0,
                in_l: Vec::new(),
                in_r: Vec::new(),
                out_l: Vec::new(),
                out_r: Vec::new(),
                fill: 0,
                has_pending: false,
                error_count: 0,
            };
        }

        let ratio_down = ((in_rate as f64) / (out_rate as f64)).ceil() as usize;
        // Scale chunk_size_in so even 192 -> 48 kHz gets a long anti-aliasing FFT kernel
        let chunk_size_in = 1024 * ratio_down.max(1);
        let sub_chunks = 2usize;

        let inner = FftFixedIn::<f64>::new(
            in_rate as usize,
            out_rate as usize,
            chunk_size_in,
            sub_chunks,
            2,
        )
        .expect("Failed to initialize rubato FftFixedIn");
        let max_out = inner.output_frames_max();

        Self {
            inner: Some(inner),
            chunk_size_in,
            in_l: vec![0.0; chunk_size_in],
            in_r: vec![0.0; chunk_size_in],
            out_l: vec![0.0; max_out],
            out_r: vec![0.0; max_out],
            fill: 0,
            has_pending: false,
            error_count: 0,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.inner.is_none()
    }

    #[allow(dead_code)]
    pub fn error_count(&self) -> u64 {
        self.error_count
    }

    #[allow(dead_code)]
    pub fn output_delay(&self) -> usize {
        self.inner.as_ref().map_or(0, |r| r.output_delay())
    }

    /// Processes input `(src_l, src_r)` slices and writes resampled stereo output to `dst_l`/`dst_r`.
    /// Pre-allocates zero heap memory during steady-state execution.
    pub fn process_stereo(
        &mut self,
        src_l: &[f64],
        src_r: &[f64],
        dst_l: &mut Vec<f64>,
        dst_r: &mut Vec<f64>,
    ) {
        dst_l.clear();
        dst_r.clear();

        let Some(ref mut resampler) = self.inner else {
            dst_l.extend_from_slice(src_l);
            dst_r.extend_from_slice(src_r);
            return;
        };

        let len = src_l.len().min(src_r.len());
        if len > 0 {
            self.has_pending = true;
        }
        let mut idx = 0;
        while idx < len {
            let take = (self.chunk_size_in - self.fill).min(len - idx);
            self.in_l[self.fill..self.fill + take].copy_from_slice(&src_l[idx..idx + take]);
            self.in_r[self.fill..self.fill + take].copy_from_slice(&src_r[idx..idx + take]);
            self.fill += take;
            idx += take;

            if self.fill == self.chunk_size_in {
                let in_slices = [&self.in_l[..], &self.in_r[..]];
                let mut out_slices = [&mut self.out_l[..], &mut self.out_r[..]];
                match resampler.process_into_buffer(&in_slices, &mut out_slices, None) {
                    Ok((_, produced)) => {
                        dst_l.extend_from_slice(&self.out_l[..produced]);
                        dst_r.extend_from_slice(&self.out_r[..produced]);
                    }
                    Err(_) => {
                        self.error_count = self.error_count.saturating_add(1);
                    }
                }
                self.fill = 0;
            }
        }
    }

    /// Flushes all remaining buffered input samples plus enough zero-padded chunks to drain
    /// `FftFixedIn`'s internal delay line and overlap buffer completely, then resets state.
    #[allow(dead_code)]
    pub fn flush(&mut self, dst_l: &mut Vec<f64>, dst_r: &mut Vec<f64>) {
        dst_l.clear();
        dst_r.clear();
        let Some(ref mut resampler) = self.inner else {
            return;
        };
        if self.fill == 0 && !self.has_pending {
            return;
        }

        // First push any partially filled input chunk, zero-padded to chunk_size_in.
        if self.fill > 0 {
            self.in_l[self.fill..].fill(0.0);
            self.in_r[self.fill..].fill(0.0);
            let in_slices = [&self.in_l[..], &self.in_r[..]];
            let mut out_slices = [&mut self.out_l[..], &mut self.out_r[..]];
            match resampler.process_into_buffer(&in_slices, &mut out_slices, None) {
                Ok((_, produced)) => {
                    dst_l.extend_from_slice(&self.out_l[..produced]);
                    dst_r.extend_from_slice(&self.out_r[..produced]);
                }
                Err(_) => {
                    self.error_count = self.error_count.saturating_add(1);
                }
            }
            self.fill = 0;
        }

        // Drain FftFixedIn's saved sub-chunk buffer and overlap-add tail (fft_size_out = 2 * output_delay()).
        // Waiting for at least 4 * output_delay() (and at least one full max output chunk) guarantees
        // even an impulse at the final sample exits completely before resetting internal state.
        let target_flush_frames = resampler
            .output_delay()
            .saturating_mul(4)
            .max(resampler.output_frames_max());
        self.in_l.fill(0.0);
        self.in_r.fill(0.0);
        let mut flushed_out = 0usize;
        while flushed_out < target_flush_frames {
            let in_slices = [&self.in_l[..], &self.in_r[..]];
            let mut out_slices = [&mut self.out_l[..], &mut self.out_r[..]];
            match resampler.process_into_buffer(&in_slices, &mut out_slices, None) {
                Ok((_, produced)) => {
                    dst_l.extend_from_slice(&self.out_l[..produced]);
                    dst_r.extend_from_slice(&self.out_r[..produced]);
                    flushed_out += produced;
                    if produced == 0 {
                        break;
                    }
                }
                Err(_) => {
                    self.error_count = self.error_count.saturating_add(1);
                    break;
                }
            }
        }

        self.in_l.fill(0.0);
        self.in_r.fill(0.0);
        self.out_l.fill(0.0);
        self.out_r.fill(0.0);
        self.fill = 0;
        self.has_pending = false;
        resampler.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn measure_tone_gain_db(in_rate: u32, out_rate: u32, freq_hz: f64) -> f64 {
        let mut rs = StereoResampler::new(in_rate, out_rate);
        let n_in = (in_rate as usize) * 2;
        let in_sig: Vec<f64> = (0..n_in)
            .map(|i| 0.5 * (2.0 * PI * freq_hz * (i as f64) / (in_rate as f64)).sin())
            .collect();
        let mut all_out = Vec::with_capacity((out_rate as usize) * 2);
        let mut dl = Vec::new();
        let mut dr = Vec::new();

        for chunk in in_sig.chunks(512) {
            rs.process_stereo(chunk, chunk, &mut dl, &mut dr);
            all_out.extend_from_slice(&dl);
        }
        rs.flush(&mut dl, &mut dr);
        all_out.extend_from_slice(&dl);
        assert_eq!(rs.error_count(), 0);

        let start = (out_rate as usize) / 2;
        let end = start + (out_rate as usize) / 2;
        let slice = &all_out[start..end.min(all_out.len())];
        let out_rms = (slice.iter().map(|&v| v * v).sum::<f64>() / (slice.len() as f64)).sqrt();
        let in_rms = 0.5 / 2.0_f64.sqrt();
        20.0 * (out_rms / in_rms).max(1e-12).log10()
    }

    #[test]
    fn test_resampler_passband_and_stopband_aliasing() {
        // 44.1 -> 48 kHz: 20 kHz passband droop must be tiny
        let g_44_20 = measure_tone_gain_db(44100, 48000, 20000.0);
        assert!(g_44_20.abs() < 0.25, "44.1->48 @ 20 kHz droop: {g_44_20:+.3} dB");

        // 96 -> 48 kHz: 20 kHz passband flat, 26 kHz stopband strongly attenuated
        let g_96_20 = measure_tone_gain_db(96000, 48000, 20000.0);
        let g_96_26 = measure_tone_gain_db(96000, 48000, 26000.0);
        assert!(g_96_20.abs() < 0.25, "96->48 @ 20 kHz droop: {g_96_20:+.3} dB");
        assert!(g_96_26 < -100.0, "96->48 @ 26 kHz stopband too weak: {g_96_26:+.2} dB");

        // 192 -> 48 kHz: 20 kHz passband flat, 26 kHz stopband strongly attenuated
        let g_192_20 = measure_tone_gain_db(192000, 48000, 20000.0);
        let g_192_26 = measure_tone_gain_db(192000, 48000, 26000.0);
        assert!(g_192_20.abs() < 0.25, "192->48 @ 20 kHz droop: {g_192_20:+.3} dB");
        assert!(g_192_26 < -100.0, "192->48 @ 26 kHz stopband too weak: {g_192_26:+.2} dB");

        // 48 -> 96 kHz upsampling passband check
        let g_up_20 = measure_tone_gain_db(48000, 96000, 20000.0);
        assert!(g_up_20.abs() < 0.25, "48->96 @ 20 kHz droop: {g_up_20:+.3} dB");
    }

    #[test]
    fn test_resampler_flush_preserves_end_impulse() {
        let cases = [
            (44100u32, 48000u32, 1024usize),
            (48000, 44100, 2048),
            (192000, 48000, 4095),
            (192000, 48000, 4096),
        ];

        for &(in_rate, out_rate, total_len) in &cases {
            let mut rs = StereoResampler::new(in_rate, out_rate);
            let mut input = vec![0.0_f64; total_len];
            input[total_len - 1] = 1.0;

            let mut all_l = Vec::new();
            let mut all_r = Vec::new();
            let mut dl = Vec::new();
            let mut dr = Vec::new();

            rs.process_stereo(&input, &input, &mut dl, &mut dr);
            all_l.extend_from_slice(&dl);
            all_r.extend_from_slice(&dr);

            rs.flush(&mut dl, &mut dr);
            all_l.extend_from_slice(&dl);
            all_r.extend_from_slice(&dr);
            assert_eq!(rs.error_count(), 0);

            let peak_l = all_l.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            let peak_r = all_r.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            assert!(
                peak_l > 0.15 && peak_r > 0.15,
                "({in_rate}, {out_rate}, {total_len}) end impulse lost: peak_l={peak_l:.6}, peak_r={peak_r:.6}"
            );

            // Tail near end of flushed output itself must already be decayed below 1e-3
            let tail_start = dl.len().saturating_sub(128);
            let tail_residual = dl[tail_start..]
                .iter()
                .chain(dr[tail_start..].iter())
                .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            assert!(
                tail_residual < 1e-3,
                "({in_rate}, {out_rate}, {total_len}) end of flush tail too large: {tail_residual:.6}"
            );

            // Additional zero chunks fed afterward must have residual < 1e-3
            let zeros = vec![0.0_f64; rs.chunk_size_in * 4];
            rs.process_stereo(&zeros, &zeros, &mut dl, &mut dr);
            let residual = dl
                .iter()
                .chain(dr.iter())
                .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            assert!(
                residual < 1e-3,
                "({in_rate}, {out_rate}, {total_len}) post-flush residual too large: {residual:.6}"
            );
        }
    }
}
