/// Mono PCM samples at the original capture rate in Hz.
pub struct Recording {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

impl Recording {
    /// Resample to 16 kHz, clamp peaks and replace nonfinite samples with silence.
    pub fn normalized_16k(&self) -> Vec<f32> {
        if self.samples.is_empty() || self.sample_rate == 0 {
            return Vec::new();
        }

        let output_len = self.samples.len() as u64 * 16_000 / self.sample_rate as u64;
        let mut output = Vec::with_capacity(output_len as usize);
        for index in 0..output_len {
            let start = index as f64 * self.sample_rate as f64 / 16_000.0;
            let sample = if self.sample_rate > 16_000 {
                let first = start.floor() as usize;
                let end = (((index + 1) as f64 * self.sample_rate as f64 / 16_000.0).floor()
                    as usize)
                    .max(first + 1)
                    .min(self.samples.len());
                self.samples[first..end].iter().sum::<f32>() / (end - first) as f32
            } else {
                let first = start.floor() as usize;
                let next = (first + 1).min(self.samples.len() - 1);
                let fraction = (start - first as f64) as f32;
                self.samples[first] * (1.0 - fraction) + self.samples[next] * fraction
            };
            output.push(if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            });
        }

        output
    }
}

pub fn meaningful_audio(samples: &[f32]) -> bool {
    samples.len() >= 1_600
        && samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32
            >= 0.003_f32.powi(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_to_sixteen_kilohertz() {
        let recording = Recording {
            samples: vec![1.0, 1.0, 1.0, -1.0, -1.0, -1.0],
            sample_rate: 48_000,
        };
        assert_eq!(recording.normalized_16k(), vec![1.0, -1.0]);
        let recording = Recording {
            samples: vec![0.0, 1.0],
            sample_rate: 8_000,
        };
        assert_eq!(recording.normalized_16k(), vec![0.0, 0.5, 1.0, 1.0]);
    }

    #[test]
    fn short_or_silent_audio_is_not_meaningful() {
        assert!(!meaningful_audio(&[0.5; 1_599]));
        assert!(!meaningful_audio(&[0.0; 1_600]));
        assert!(meaningful_audio(&[0.01; 1_600]));
    }
}
