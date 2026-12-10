//! Streaming audio channel mixdown and linear sample-rate converter.

use crate::AudioError;

/// Mixes a single multi-channel PCM frame into stereo `[left, right]` in `[-1.0, 1.0]`.
#[inline]
pub fn mix_to_stereo_frame(src: &[f32], src_channels: usize) -> [f32; 2] {
    match src_channels {
        0 => [0.0, 0.0],
        1 => {
            let s = sanitize(src[0]);
            [s, s]
        }
        2 => [sanitize(src[0]), sanitize(src[1])],
        _ => {
            // Front Left (0), Front Right (1), optional Center (2), optional LFE (3 if >=6),
            // and surround channels blended equally into L/R.
            let mut l = sanitize(src[0]);
            let mut r = sanitize(src[1]);
            if src_channels >= 3 {
                let c = sanitize(src[2]) * 0.707_106_77;
                l += c;
                r += c;
            }
            if src_channels >= 4 {
                // Standard 5.1/7.1 layout places LFE at index 3; skip LFE when >= 6 channels.
                let start_surround = if src_channels >= 6 { 4 } else { 3 };
                let mut i = start_surround;
                while i + 1 < src.len() {
                    l += sanitize(src[i]) * 0.5;
                    r += sanitize(src[i + 1]) * 0.5;
                    i += 2;
                }
                if i < src.len() {
                    let mono_sur = sanitize(src[i]) * 0.353_553_38;
                    l += mono_sur;
                    r += mono_sur;
                }
            }
            [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
        }
    }
}

#[inline]
fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Streaming input resampler normalizing arbitrary host audio (`src_rate`, `src_channels`)
/// into fixed-size stereo 48 kHz Opus frames.
pub struct StereoResampler {
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    frame_samples: usize,
    step: f64,
    phase: f64,
    stereo_in: Vec<[f32; 2]>,
    out_accum: Vec<f32>,
    pcm_scratch: Vec<f32>,
}

impl StereoResampler {
    /// Creates a new [`StereoResampler`] emitting frames of `frame_samples * 2` samples.
    pub fn new(
        src_rate: u32,
        src_channels: u16,
        dst_rate: u32,
        dst_channels: u16,
        frame_samples: usize,
    ) -> Result<Self, AudioError> {
        if src_rate == 0 || dst_rate == 0 || src_channels == 0 || frame_samples == 0 {
            return Err(AudioError::InvalidConfig(format!(
                "invalid resampler params: src_rate={src_rate}, src_ch={src_channels}, dst_rate={dst_rate}, frame_samples={frame_samples}"
            )));
        }
        if dst_channels != 2 {
            return Err(AudioError::InvalidConfig(format!(
                "StereoResampler requires dst_channels=2, got {dst_channels}"
            )));
        }

        Ok(Self {
            src_rate,
            src_channels: usize::from(src_channels),
            dst_rate,
            frame_samples,
            step: f64::from(src_rate) / f64::from(dst_rate),
            phase: 0.0,
            stereo_in: Vec::with_capacity(2048),
            out_accum: Vec::with_capacity(frame_samples * 2 * 2),
            pcm_scratch: Vec::with_capacity(2048),
        })
    }

    /// Pushes interleaved `f32` PCM samples and appends any complete fixed-size stereo frames to `out_frames`.
    pub fn push_f32(&mut self, interleaved: &[f32], out_frames: &mut Vec<Vec<f32>>) {
        let frame_floats = self.frame_samples * 2;
        if self.src_rate == self.dst_rate {
            for chunk in interleaved.chunks_exact(self.src_channels) {
                let [l, r] = mix_to_stereo_frame(chunk, self.src_channels);
                self.out_accum.push(l);
                self.out_accum.push(r);
                while self.out_accum.len() >= frame_floats {
                    let frame: Vec<f32> = self.out_accum.drain(..frame_floats).collect();
                    out_frames.push(frame);
                }
            }
            return;
        }

        for chunk in interleaved.chunks_exact(self.src_channels) {
            self.stereo_in
                .push(mix_to_stereo_frame(chunk, self.src_channels));
        }

        while self.stereo_in.len() >= 2 {
            let idx0 = self.phase.floor() as usize;
            if idx0 + 1 >= self.stereo_in.len() {
                break;
            }
            let frac = (self.phase - idx0 as f64) as f32;
            let s0 = self.stereo_in[idx0];
            let s1 = self.stereo_in[idx0 + 1];
            self.out_accum.push(s0[0] + (s1[0] - s0[0]) * frac);
            self.out_accum.push(s0[1] + (s1[1] - s0[1]) * frac);
            self.phase += self.step;

            while self.out_accum.len() >= frame_floats {
                let frame: Vec<f32> = self.out_accum.drain(..frame_floats).collect();
                out_frames.push(frame);
            }
        }

        let consumed = (self.phase.floor() as usize).min(self.stereo_in.len());
        if consumed > 0 {
            self.stereo_in.drain(0..consumed);
            self.phase -= consumed as f64;
        }
    }

    /// Pushes interleaved `i16` PCM samples and emits complete fixed-size stereo frames.
    pub fn push_i16(&mut self, interleaved: &[i16], out_frames: &mut Vec<Vec<f32>>) {
        self.pcm_scratch.clear();
        self.pcm_scratch
            .extend(interleaved.iter().map(|&s| f32::from(s) / 32768.0));
        // Split borrow: swap out scratch temporarily.
        let mut scratch = std::mem::take(&mut self.pcm_scratch);
        self.push_f32(&scratch, out_frames);
        scratch.clear();
        self.pcm_scratch = scratch;
    }

    /// Pushes interleaved `u16` PCM samples and emits complete fixed-size stereo frames.
    pub fn push_u16(&mut self, interleaved: &[u16], out_frames: &mut Vec<Vec<f32>>) {
        self.pcm_scratch.clear();
        self.pcm_scratch
            .extend(interleaved.iter().map(|&s| (f32::from(s) - 32768.0) / 32768.0));
        let mut scratch = std::mem::take(&mut self.pcm_scratch);
        self.push_f32(&scratch, out_frames);
        scratch.clear();
        self.pcm_scratch = scratch;
    }
}

/// Streaming output resampler converting decoded 48 kHz stereo PCM to the client's output device format.
pub struct OutputResampler {
    src_rate: u32,
    dst_rate: u32,
    dst_channels: usize,
    step: f64,
    phase: f64,
    stereo_in: Vec<[f32; 2]>,
}

impl OutputResampler {
    /// Creates a new [`OutputResampler`] from decoded stereo `src_rate` to `(dst_rate, dst_channels)`.
    pub fn new(src_rate: u32, dst_rate: u32, dst_channels: u16) -> Result<Self, AudioError> {
        if src_rate == 0 || dst_rate == 0 || dst_channels == 0 {
            return Err(AudioError::InvalidConfig(format!(
                "invalid output resampler params: src_rate={src_rate}, dst_rate={dst_rate}, dst_ch={dst_channels}"
            )));
        }
        Ok(Self {
            src_rate,
            dst_rate,
            dst_channels: usize::from(dst_channels),
            step: f64::from(src_rate) / f64::from(dst_rate),
            phase: 0.0,
            stereo_in: Vec::with_capacity(2048),
        })
    }

    /// Converts interleaved stereo `src_rate` samples into `(dst_rate, dst_channels)` appended to `out`.
    pub fn push_stereo(&mut self, stereo_interleaved: &[f32], out: &mut Vec<f32>) {
        if self.src_rate == self.dst_rate {
            for pair in stereo_interleaved.as_chunks::<2>().0 {
                emit_dst_frame(sanitize(pair[0]), sanitize(pair[1]), self.dst_channels, out);
            }
            return;
        }

        for pair in stereo_interleaved.as_chunks::<2>().0 {
            self.stereo_in.push([sanitize(pair[0]), sanitize(pair[1])]);
        }

        while self.stereo_in.len() >= 2 {
            let idx0 = self.phase.floor() as usize;
            if idx0 + 1 >= self.stereo_in.len() {
                break;
            }
            let frac = (self.phase - idx0 as f64) as f32;
            let s0 = self.stereo_in[idx0];
            let s1 = self.stereo_in[idx0 + 1];
            let l = s0[0] + (s1[0] - s0[0]) * frac;
            let r = s0[1] + (s1[1] - s0[1]) * frac;
            emit_dst_frame(l, r, self.dst_channels, out);
            self.phase += self.step;
        }

        let consumed = (self.phase.floor() as usize).min(self.stereo_in.len());
        if consumed > 0 {
            self.stereo_in.drain(0..consumed);
            self.phase -= consumed as f64;
        }
    }
}

#[inline]
fn emit_dst_frame(l: f32, r: f32, dst_channels: usize, out: &mut Vec<f32>) {
    match dst_channels {
        1 => out.push(((l + r) * 0.5).clamp(-1.0, 1.0)),
        2 => {
            out.push(l);
            out.push(r);
        }
        n => {
            out.push(l);
            out.push(r);
            for _ in 2..n {
                out.push(0.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_passthrough_emits_exact_frames() {
        let mut resampler = StereoResampler::new(48_000, 2, 48_000, 2, 960).expect("resampler");
        let input: Vec<f32> = (0..1920 * 2).map(|i| ((i % 97) as f32 - 48.0) / 100.0).collect();
        let mut frames = Vec::new();
        resampler.push_f32(&input[..1000], &mut frames);
        assert_eq!(frames.len(), 0);
        resampler.push_f32(&input[1000..], &mut frames);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].len(), 1920);
        assert_eq!(frames[1].len(), 1920);
        assert_eq!(frames[0], input[..1920]);
        assert_eq!(frames[1], input[1920..]);
    }

    #[test]
    fn mono_44100_to_stereo_48000_frame_count_and_energy() {
        let mut resampler = StereoResampler::new(44_100, 1, 48_000, 2, 960).expect("resampler");
        // 1 second of 440 Hz mono sine wave at 44.1 kHz.
        let mono_1s: Vec<f32> = (0..44_100)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 44_100.0)).sin() * 0.5)
            .collect();
        let mut frames = Vec::new();
        for chunk in mono_1s.chunks(441) {
            resampler.push_f32(chunk, &mut frames);
        }
        // ~1.0s at 20 ms/frame = 50 frames (allow 49..=50 due to boundary interpolation sample).
        assert!((49..=50).contains(&frames.len()), "got {} frames", frames.len());
        let first = &frames[0];
        assert_eq!(first.len(), 1920);
        // Stereo L and R must be identical for mono source and preserve non-zero RMS energy.
        let mut energy = 0.0f32;
        for pair in first.as_chunks::<2>().0 {
            assert!((pair[0] - pair[1]).abs() < 1e-6);
            energy += pair[0] * pair[0];
        }
        let rms = (energy / 960.0).sqrt();
        assert!(rms > 0.25 && rms < 0.45, "unexpected rms={rms}");
    }

    #[test]
    fn surround_96khz_downmixes_and_clamps() {
        let mut resampler = StereoResampler::new(96_000, 6, 48_000, 2, 960).expect("resampler");
        let mut input = Vec::with_capacity(9600 * 6);
        for _ in 0..9600 {
            // Overload all non-LFE channels to verify [-1, 1] clamping.
            input.extend_from_slice(&[0.9, 0.9, 0.9, 0.8, 0.9, 0.9]);
        }
        let mut frames = Vec::new();
        resampler.push_f32(&input, &mut frames);
        assert!(frames.len() >= 4);
        for frame in &frames {
            for &s in frame {
                assert!((-1.0..=1.0).contains(&s), "sample out of bounds: {s}");
            }
        }
    }

    #[test]
    fn output_resampler_stereo_to_44100_mono_and_stereo() {
        let mut out_stereo = OutputResampler::new(48_000, 44_100, 2).expect("out stereo");
        let in_100ms: Vec<f32> = (0..4800)
            .flat_map(|i| {
                let s = (2.0 * std::f32::consts::PI * 300.0 * (i as f32 / 48_000.0)).sin() * 0.4;
                [s, -s]
            })
            .collect();
        let mut converted = Vec::new();
        out_stereo.push_stereo(&in_100ms, &mut converted);
        let stereo_samples = converted.len() / 2;
        assert!((4400..=4420).contains(&stereo_samples), "got {stereo_samples}");

        let mut out_mono = OutputResampler::new(48_000, 48_000, 1).expect("out mono");
        let mut mono = Vec::new();
        out_mono.push_stereo(&[0.6, 0.2, -0.4, 0.4], &mut mono);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.4).abs() < 1e-6);
        assert!(mono[1].abs() < 1e-6);
    }
}
