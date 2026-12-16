//! Spout から読み出したフレームの「上下で別フレームが混ざった」ティアリングを検出する。
//! アルゴリズムと閾値は v1 の FrameTearingDetector と同一。

const MAXIMUM_STATIC_DIFFERENCE: f64 = 2.5;
const MINIMUM_MOVING_DIFFERENCE: f64 = 10.0;
const MINIMUM_SEAM_RATIO: f64 = 4.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TearingDetection {
    pub split_row: usize,
    pub static_difference: f64,
    pub moving_difference: f64,
    pub seam_ratio: f64,
}

pub struct FrameTearingDetector {
    width: usize,
    height: usize,
    sample_step: usize,
    sample_width: usize,
    sample_height: usize,
    window_rows: usize,
    margin_rows: usize,
    previous: Vec<u8>,
    current: Vec<u8>,
    temporal_differences: Vec<f64>,
    spatial_differences: Vec<f64>,
    spatial_scratch: Vec<f64>,
    has_previous: bool,
}

impl FrameTearingDetector {
    pub fn new(width: usize, height: usize, sample_step: usize) -> Self {
        assert!(width > 0 && height > 0 && sample_step > 0);
        let sample_width = width.div_ceil(sample_step);
        let sample_height = height.div_ceil(sample_step);
        let window_rows = (48 / sample_step).max(2);
        let margin_rows = (window_rows + 1).max(160 / sample_step);
        assert!(sample_height > margin_rows * 2, "The sampled frame is too short for tearing detection.");
        let samples = sample_width * sample_height;
        Self {
            width,
            height,
            sample_step,
            sample_width,
            sample_height,
            window_rows,
            margin_rows,
            previous: vec![0; samples],
            current: vec![0; samples],
            temporal_differences: vec![0.0; sample_height],
            spatial_differences: vec![0.0; sample_height - 1],
            spatial_scratch: vec![0.0; sample_height - 1],
            has_previous: false,
        }
    }

    /// ティアリングを検出したら `Some`。検出しなかったフレームは次回比較用に保持する。
    pub fn try_detect(&mut self, bgra_frame: &[u8]) -> Option<TearingDetection> {
        assert!(
            bgra_frame.len() >= self.width * self.height * 4,
            "The BGRA frame is smaller than its declared dimensions."
        );

        self.sample_luma(bgra_frame);
        if !self.has_previous {
            self.accept_current();
            return None;
        }

        self.calculate_row_differences();
        let median_seam = self.spatial_median();
        let mut best_score = 0.0;
        let mut best = TearingDetection::default();

        for split in self.margin_rows..self.sample_height - self.margin_rows {
            let before = window_average(&self.temporal_differences, split - self.window_rows, self.window_rows);
            let after = window_average(&self.temporal_differences, split, self.window_rows);
            let static_difference = before.min(after);
            let moving_difference = before.max(after);
            let seam_ratio = self.spatial_differences[split - 1] / median_seam;

            if static_difference >= MAXIMUM_STATIC_DIFFERENCE
                || moving_difference <= MINIMUM_MOVING_DIFFERENCE
                || seam_ratio <= MINIMUM_SEAM_RATIO
            {
                continue;
            }

            let score = (moving_difference - static_difference) * seam_ratio;
            if score <= best_score {
                continue;
            }
            best_score = score;
            best = TearingDetection {
                split_row: split * self.sample_step,
                static_difference,
                moving_difference,
                seam_ratio,
            };
        }

        if best_score > 0.0 {
            return Some(best);
        }
        self.accept_current();
        None
    }

    fn sample_luma(&mut self, frame: &[u8]) {
        let mut sample_index = 0;
        for y in (0..self.height).step_by(self.sample_step) {
            let row_offset = y * self.width * 4;
            for x in (0..self.width).step_by(self.sample_step) {
                let pixel = row_offset + x * 4;
                let blue = frame[pixel] as u32;
                let green = frame[pixel + 1] as u32;
                let red = frame[pixel + 2] as u32;
                self.current[sample_index] = ((blue + green * 2 + red) / 4) as u8;
                sample_index += 1;
            }
        }
    }

    fn calculate_row_differences(&mut self) {
        let width = self.sample_width;
        for y in 0..self.sample_height {
            let row = y * width;
            let mut temporal_total: i64 = 0;
            let mut spatial_total: i64 = 0;
            for x in 0..width {
                let index = row + x;
                let current = self.current[index] as i64;
                temporal_total += (current - self.previous[index] as i64).abs();
                if y > 0 {
                    spatial_total += (current - self.current[index - width] as i64).abs();
                }
            }
            self.temporal_differences[y] = temporal_total as f64 / width as f64;
            if y > 0 {
                self.spatial_differences[y - 1] = spatial_total as f64 / width as f64;
            }
        }
    }

    fn spatial_median(&mut self) -> f64 {
        self.spatial_scratch.copy_from_slice(&self.spatial_differences);
        self.spatial_scratch.sort_by(|a, b| a.total_cmp(b));
        self.spatial_scratch[self.spatial_scratch.len() / 2].max(1.0)
    }

    fn accept_current(&mut self) {
        std::mem::swap(&mut self.previous, &mut self.current);
        self.has_previous = true;
    }
}

fn window_average(values: &[f64], start: usize, count: usize) -> f64 {
    values[start..start + count].iter().sum::<f64>() / count as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_frame(width: usize, height: usize, horizontal_offset: usize) -> Vec<u8> {
        let mut frame = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let value = (((x + horizontal_offset) * 7 + y * 3) % 251) as u8;
                let offset = (y * width + x) * 4;
                frame[offset] = value;
                frame[offset + 1] = value;
                frame[offset + 2] = value;
                frame[offset + 3] = 255;
            }
        }
        frame
    }

    #[test]
    fn detects_synthetic_tear() {
        const WIDTH: usize = 640;
        const HEIGHT: usize = 480;
        let previous = create_test_frame(WIDTH, HEIGHT, 0);
        let current = create_test_frame(WIDTH, HEIGHT, 24);
        let split_row = 304;
        let mut torn = previous.clone();
        torn[split_row * WIDTH * 4..].copy_from_slice(&current[split_row * WIDTH * 4..]);

        let mut detector = FrameTearingDetector::new(WIDTH, HEIGHT, 2);
        assert!(detector.try_detect(&previous).is_none(), "The first frame cannot be classified as torn.");
        assert!(detector.try_detect(&current).is_none(), "A coherent moving frame was classified as torn.");

        let mut detector = FrameTearingDetector::new(WIDTH, HEIGHT, 2);
        let _ = detector.try_detect(&previous);
        let detection = detector.try_detect(&torn).expect("The synthetic torn frame was not detected.");
        assert!(detection.split_row.abs_diff(split_row) <= 4, "got {}", detection.split_row);
    }

    #[test]
    fn works_at_4k_with_default_step() {
        let frame = vec![0u8; 3840 * 2160 * 4];
        let mut detector = FrameTearingDetector::new(3840, 2160, 8);
        assert!(detector.try_detect(&frame).is_none());
        assert!(detector.try_detect(&frame).is_none());
    }
}
