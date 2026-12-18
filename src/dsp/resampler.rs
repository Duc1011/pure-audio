use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

const CHUNK_SIZE: usize = 512;

/// High-precision `f64` stereo Sinc resampler backed by `rubato`.
/// Acts as zero-overhead pass-through when `in_rate == out_rate`.
pub struct StereoResampler {
    inner: Option<SincFixedIn<f64>>,
    in_l: Vec<f64>,
    in_r: Vec<f64>,
    out_l: Vec<f64>,
    out_r: Vec<f64>,
    fill: usize,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        if in_rate == out_rate {
            return Self {
                inner: None,
                in_l: Vec::new(),
                in_r: Vec::new(),
                out_l: Vec::new(),
                out_r: Vec::new(),
                fill: 0,
            };
        }

        let ratio = (out_rate as f64) / (in_rate as f64);
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: 0.95,
            interpolation: SincInterpolationType::Cubic,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };

        let inner = SincFixedIn::<f64>::new(ratio, 1.1, params, CHUNK_SIZE, 2)
            .expect("Failed to initialize rubato SincFixedIn");
        let max_out = inner.output_frames_max();

        Self {
            inner: Some(inner),
            in_l: vec![0.0; CHUNK_SIZE],
            in_r: vec![0.0; CHUNK_SIZE],
            out_l: vec![0.0; max_out],
            out_r: vec![0.0; max_out],
            fill: 0,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.inner.is_none()
    }

    /// Processes interleaved input `(l, r)` slices and appends resampled stereo pairs to `out_l` / `out_r`.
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
        let mut idx = 0;
        while idx < len {
            let take = (CHUNK_SIZE - self.fill).min(len - idx);
            self.in_l[self.fill..self.fill + take].copy_from_slice(&src_l[idx..idx + take]);
            self.in_r[self.fill..self.fill + take].copy_from_slice(&src_r[idx..idx + take]);
            self.fill += take;
            idx += take;

            if self.fill == CHUNK_SIZE {
                let in_slices = [&self.in_l[..], &self.in_r[..]];
                let mut out_slices = [&mut self.out_l[..], &mut self.out_r[..]];
                if let Ok((_, produced)) = resampler.process_into_buffer(&in_slices, &mut out_slices, None) {
                    dst_l.extend_from_slice(&self.out_l[..produced]);
                    dst_r.extend_from_slice(&self.out_r[..produced]);
                }
                self.fill = 0;
            }
        }
    }
}
