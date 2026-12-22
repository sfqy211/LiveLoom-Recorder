//! 与本地分类器的训练顺序一致。每秒 50 帧，每帧 20 ms，补零至 640 点。
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::{f32::consts::TAU, sync::Arc};

const FRAME: usize = 320;
const FFT: usize = FRAME * 2;
const BANDS: [usize; 11] = [2, 6, 10, 16, 24, 32, 48, 64, 96, 160, 320];
const DIM: usize = 26;
pub(super) type Spectrum = [f32; DIM * 3];

pub(super) struct Extractor {
    window: [f32; FRAME],
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex32>,
}

impl Extractor {
    pub fn new() -> Self {
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(FFT);
        let inverse = planner.plan_fft_inverse(FFT);
        let size = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        Self {
            window: std::array::from_fn(|i| {
                0.5 - 0.5 * (TAU * i as f32 / (FRAME - 1) as f32).cos()
            }),
            forward,
            inverse,
            scratch: vec![Complex32::default(); size],
        }
    }

    fn frame(&mut self, stereo: &[f32]) -> [f32; DIM] {
        let mut buffer = [Complex32::default(); FFT];
        let mut mid = [0.0; FRAME];
        let mut side = [0.0; FRAME];
        for (i, pair) in stereo.as_chunks::<2>().0.iter().enumerate() {
            mid[i] = (pair[0] + pair[1]) * 0.5;
            side[i] = pair[0] - pair[1];
            buffer[i].re = mid[i] * self.window[i];
        }
        self.forward
            .process_with_scratch(&mut buffer, &mut self.scratch);
        for bin in &mut buffer {
            *bin = Complex32::from(bin.norm_sqr());
        }
        let mut row = [0.0; DIM];
        for (i, band) in BANDS.windows(2).enumerate() {
            let energy = buffer[band[0]..band[1]].iter().map(|x| x.re).sum::<f32>();
            row[i] = (energy + 1e-8).ln();
        }
        let mean = row[..10].iter().sum::<f32>() / 10.0;
        for i in 0..10 {
            row[10 + i] = row[i] - mean;
        }
        row[20] = log_variance(&side) - log_variance(&mid);
        let total = buffer[..=FRAME].iter().map(|x| x.re).sum::<f32>() + 1e-9;
        for bin in &buffer[..=FRAME] {
            let share = bin.re / total;
            row[21] -= share * (share + 1e-12).ln();
            row[22] = row[22].max(share);
        }
        // 功率谱反变换得到自相关，寻找 128–762 Hz 内的主周期。
        self.inverse
            .process_with_scratch(&mut buffer, &mut self.scratch);
        let mut lag = 21;
        for i in 22..125 {
            if buffer[i].re > buffer[lag].re {
                lag = i;
            }
        }
        let energy = buffer[0].re / FFT as f32 + 1e-9;
        row[23] = buffer[lag].re / FFT as f32 / energy;
        row[24] = (16000.0 / lag as f32).ln();
        row[25] = energy.ln();
        row
    }

    pub fn second(&mut self, stereo: &[f32]) -> Spectrum {
        let mut rows = [[0.0; DIM]; 50];
        for (row, block) in rows.iter_mut().zip(stereo.as_chunks::<{ FRAME * 2 }>().0) {
            *row = self.frame(block);
        }
        let mut result = [0.0; DIM * 3];
        for i in 0..DIM {
            let mean = rows.iter().map(|r| r[i]).sum::<f32>() / 50.0;
            result[i] = mean;
            result[DIM + i] =
                (rows.iter().map(|r| (r[i] - mean).powi(2)).sum::<f32>() / 50.0).sqrt();
            result[DIM * 2 + i] = rows
                .windows(2)
                .map(|r| (r[1][i] - r[0][i]).abs())
                .sum::<f32>()
                / 49.0;
        }
        result
    }
}

fn log_variance(samples: &[f32; FRAME]) -> f32 {
    let mean = samples.iter().sum::<f32>() / FRAME as f32;
    let variance = samples.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / FRAME as f32;
    (variance + 1e-10).ln()
}
