//! Bandlimited streaming conversion of a decoded track to another sample rate.
//!
//! Used only for processed transitions. The converter keeps its filter history
//! across input blocks, so a transition can mix a pre-decoded head and then
//! continue with the same converter state through the remainder of the song.
//! Output frame `m` corresponds to source time `m / target_rate`, even at the
//! beginning and end (the signal is zero-padded outside the source range).

use crate::{Error, Result};

/// Taps on each side of the interpolation point.
const HALF_TAPS: usize = 32;
const TAPS: usize = HALF_TAPS * 2;
/// Fractional phases stored in the interpolation table.
const PHASES: usize = 512;
/// Maximum frames produced by one call, bounding the reusable output buffer.
pub(crate) const MAX_OUTPUT_FRAMES: usize = 4096;
const MAX_CHANNELS: usize = 8;

pub(crate) struct RateMatch {
    source_rate: u32,
    target_rate: u32,
    channels: usize,
    /// `(PHASES + 1) * TAPS` windowed-sinc weights, normalized per phase row.
    table: Vec<f32>,
    /// Interleaved source frames, beginning at absolute source frame `history_base`.
    history: Vec<i32>,
    history_base: u64,
    /// Total source frames appended since the last source reset.
    source_frames: u64,
    /// Output frame index at which the current source timeline begins.
    origin_out: u64,
    /// Absolute output frame index of the next frame to produce.
    next_out: u64,
    /// Total output frames, known once the source reached EOF.
    total_out: Option<u64>,
    input_eof: bool,
    /// Reusable output block, interleaved at `channels`.
    output: Vec<i32>,
}

impl RateMatch {
    pub(crate) fn new(source_rate: u32, target_rate: u32, channels: usize) -> Result<Self> {
        validate(source_rate, target_rate, channels)?;
        let mut converter = Self {
            source_rate,
            target_rate,
            channels,
            table: Vec::new(),
            history: Vec::with_capacity((MAX_OUTPUT_FRAMES / 2 + TAPS) * channels),
            history_base: 0,
            source_frames: 0,
            origin_out: 0,
            next_out: 0,
            total_out: None,
            input_eof: false,
            output: Vec::with_capacity(MAX_OUTPUT_FRAMES * channels),
        };
        converter.rebuild_table();
        Ok(converter)
    }

    pub(crate) fn source_rate(&self) -> u32 {
        self.source_rate
    }

    pub(crate) fn target_rate(&self) -> u32 {
        self.target_rate
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    pub(crate) fn output(&self) -> &[i32] {
        &self.output
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.input_eof && self.total_out.is_some_and(|total| self.next_out >= total)
    }

    pub(crate) fn input_eof(&self) -> bool {
        self.input_eof
    }

    /// Appends complete frames of source audio.
    pub(crate) fn push(&mut self, samples: &[i32]) {
        debug_assert_eq!(samples.len() % self.channels, 0);
        if samples.is_empty() {
            return;
        }
        let frames = samples.len() / self.channels;
        self.history.extend_from_slice(samples);
        self.source_frames += frames as u64;
    }

    /// Marks the end of the source and fixes the output duration.
    pub(crate) fn mark_eof(&mut self) {
        if self.input_eof {
            return;
        }
        self.input_eof = true;
        self.total_out = Some(
            self.origin_out + scale_frames(self.source_frames, self.source_rate, self.target_rate),
        );
    }

    /// Starts a new source stream at the current output position (used when a
    /// decoder handoff replaces the source mid-track). Output rate stays fixed.
    pub(crate) fn restart(&mut self, source_rate: u32, channels: usize) -> Result<()> {
        validate(source_rate, self.target_rate, channels)?;
        if channels != self.channels {
            return Err(Error::Source("channel layout changed during rate matching"));
        }
        if source_rate != self.source_rate {
            self.source_rate = source_rate;
            self.rebuild_table();
        }
        self.history.clear();
        self.history_base = 0;
        self.source_frames = 0;
        self.origin_out = self.next_out;
        self.total_out = None;
        self.input_eof = false;
        self.output.clear();
        Ok(())
    }

    /// Produces up to `max_frames` output frames into the internal output buffer.
    /// Returns the number of frames produced.
    pub(crate) fn produce(&mut self, max_frames: usize) -> usize {
        self.output.clear();
        let limit = max_frames.min(MAX_OUTPUT_FRAMES);
        if limit == 0 {
            return 0;
        }
        let channels = self.channels;
        let source_rate = u128::from(self.source_rate);
        let target_rate = u128::from(self.target_rate);
        let half = HALF_TAPS as i64;
        while self.output.len() / channels < limit {
            if self.total_out.is_some_and(|total| self.next_out >= total) {
                break;
            }
            let relative = self.next_out - self.origin_out;
            let numerator = u128::from(relative) * source_rate;
            let base = (numerator / target_rate) as u64;
            let remainder = (numerator % target_rate) as u64;
            // The window reaches `base + HALF_TAPS`; wait until that frame has
            // arrived, unless this is the end and zero-padding is implied.
            if !self.input_eof && base + HALF_TAPS as u64 >= self.source_frames {
                break;
            }

            self.drop_before(base.saturating_sub(HALF_TAPS as u64 - 1));

            let frac = remainder as f64 / self.target_rate as f64;
            let phase = frac * PHASES as f64;
            let row = (phase.floor() as usize).min(PHASES - 1);
            let part = phase - row as f64;
            let lower = row * TAPS;
            let upper = (row + 1) * TAPS;
            let mut weights = [0.0f64; TAPS];
            for (index, weight) in weights.iter_mut().enumerate() {
                let a = f64::from(self.table[lower + index]);
                let b = f64::from(self.table[upper + index]);
                *weight = a + (b - a) * part;
            }

            let first_index = base as i64 - half + 1;
            for channel in 0..channels {
                let mut sum = 0.0f64;
                for (index, weight) in weights.iter().enumerate() {
                    let source = first_index + index as i64;
                    if source < 0 {
                        continue;
                    }
                    let source = source as u64;
                    if source >= self.source_frames || source < self.history_base {
                        continue;
                    }
                    let at = ((source - self.history_base) as usize) * channels + channel;
                    if let Some(sample) = self.history.get(at) {
                        sum += *weight * f64::from(*sample);
                    }
                }
                self.output.push(round_i32(sum));
            }
            self.next_out += 1;
        }
        self.trim_history();
        self.output.len() / channels
    }

    fn drop_before(&mut self, keep_from: u64) {
        if keep_from <= self.history_base {
            return;
        }
        let held = (self.history.len() / self.channels) as u64;
        let drop = (keep_from - self.history_base).min(held) as usize;
        if drop == 0 {
            return;
        }
        let samples = drop * self.channels;
        self.history.copy_within(samples.., 0);
        self.history.truncate(self.history.len() - samples);
        self.history_base += drop as u64;
    }

    fn trim_history(&mut self) {
        let relative = self.next_out.saturating_sub(self.origin_out);
        let numerator = u128::from(relative) * u128::from(self.source_rate);
        let base = (numerator / u128::from(self.target_rate)) as u64;
        self.drop_before(base.saturating_sub(HALF_TAPS as u64 - 1));
    }

    fn rebuild_table(&mut self) {
        let cutoff = (f64::from(self.target_rate) / f64::from(self.source_rate)).min(1.0);
        self.table.clear();
        self.table.reserve((PHASES + 1) * TAPS);
        for phase in 0..=PHASES {
            let frac = phase as f64 / PHASES as f64;
            let mut row = [0.0f64; TAPS];
            let mut sum = 0.0f64;
            for (index, value) in row.iter_mut().enumerate() {
                let t = frac + HALF_TAPS as f64 - 1.0 - index as f64;
                let u = t / HALF_TAPS as f64;
                let window = if u.abs() < 1.0 {
                    0.358_75 - 0.488_29 * (std::f64::consts::TAU * u).cos()
                        + 0.141_28 * (2.0 * std::f64::consts::TAU * u).cos()
                        - 0.011_68 * (3.0 * std::f64::consts::TAU * u).cos()
                } else {
                    0.0
                };
                let x = cutoff * t;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                };
                let weight = cutoff * sinc * window;
                *value = weight;
                sum += weight;
            }
            if sum.abs() > 1e-12 {
                for value in row {
                    self.table.push((value / sum) as f32);
                }
            } else {
                // Degenerate cutoff: keep the closest sample (never expected for
                // supported rates, but keeps the table length invariant).
                for index in 0..TAPS {
                    let center = index as isize - (HALF_TAPS as isize - 1);
                    self.table.push(if center == 0 { 1.0 } else { 0.0 });
                }
            }
        }
    }
}

fn validate(source_rate: u32, target_rate: u32, channels: usize) -> Result<()> {
    if !(8_000..=384_000).contains(&source_rate) || !(8_000..=384_000).contains(&target_rate) {
        return Err(Error::Source("unsupported rate for transition conversion"));
    }
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(Error::Source("unsupported channel count for transition"));
    }
    Ok(())
}

fn scale_frames(frames: u64, from: u32, to: u32) -> u64 {
    if from == 0 || from == to {
        return frames;
    }
    let scaled = (u128::from(frames) * u128::from(to) + u128::from(from) / 2) / u128::from(from);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

#[inline(always)]
fn round_i32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    (x + 0.5_f64.copysign(x)).clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_SCALE: f64 = 2_147_483_648.0;

    fn tone(rate: u32, hz: f64, frames: usize) -> Vec<i32> {
        (0..frames)
            .flat_map(|i| {
                let phase = std::f64::consts::TAU * hz * i as f64 / f64::from(rate);
                let sample = round_i32(phase.sin() * 0.5 * FULL_SCALE);
                [sample, sample]
            })
            .collect()
    }

    fn convert(source_rate: u32, target_rate: u32, input: &[i32], chunk: usize) -> Vec<i32> {
        let mut converter = RateMatch::new(source_rate, target_rate, 2).unwrap();
        let frames = input.len() / 2;
        let mut at = 0;
        let mut out = Vec::new();
        while at < frames {
            let end = (at + chunk).min(frames);
            converter.push(&input[at * 2..end * 2]);
            at = end;
            loop {
                let made = converter.produce(MAX_OUTPUT_FRAMES);
                if made == 0 {
                    break;
                }
                out.extend_from_slice(converter.output());
            }
        }
        converter.mark_eof();
        loop {
            let made = converter.produce(MAX_OUTPUT_FRAMES);
            if made == 0 {
                break;
            }
            out.extend_from_slice(converter.output());
            if converter.is_finished() {
                break;
            }
        }
        out
    }

    fn measure_rms(pcm: &[i32]) -> f64 {
        let sum: f64 = pcm
            .iter()
            .map(|&s| {
                let x = f64::from(s) / FULL_SCALE;
                x * x
            })
            .sum();
        (sum / pcm.len().max(1) as f64).sqrt()
    }

    #[test]
    fn both_directions_keep_duration_level_and_pitch() {
        for (from, to, hz) in [
            (44_100u32, 96_000u32, 1_000.0f64),
            (96_000, 44_100, 440.0),
            (48_000, 44_100, 330.0),
            (44_100, 48_000, 523.25),
        ] {
            let frames = from as usize * 2;
            let input = tone(from, hz, frames);
            let output = convert(from, to, &input, 1_024);
            let expected_frames = ((frames as u128 * u128::from(to) + u128::from(from) / 2)
                / u128::from(from)) as usize;
            assert!(
                output.len() / 2 == expected_frames,
                "{from}->{to}: {} frames, expected {expected_frames}",
                output.len() / 2
            );
            let rms = measure_rms(&output[2_000..output.len() - 2_000]);
            assert!(
                (rms - 0.5 / std::f64::consts::SQRT_2).abs() < 0.02,
                "{from}->{to}: rms {rms}"
            );
            let crossings = output[2_000..output.len() - 2_000]
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|frame| frame[0] <= 0 && frame[1] >= 0)
                .count();
            let seconds = (expected_frames - 4_000) as f64 / f64::from(to);
            let heard = crossings as f64 / seconds;
            assert!(
                (heard - hz).abs() < 3.0,
                "{from}->{to}: {heard} Hz for {hz}"
            );
        }
    }

    #[test]
    fn downsampling_rejects_out_of_band_alias() {
        // 30 kHz at 96 kHz is above the 22.05 kHz Nyquist of 44.1 kHz. A
        // linear/drop-sample converter would fold it to ~14.1 kHz.
        let source_rate = 96_000;
        let target_rate = 44_100;
        let input = tone(source_rate, 30_000.0, source_rate as usize);
        let output = convert(source_rate, target_rate, &input, 1_024);
        let start = 2_000;
        let end = output.len() - 2_000;
        let rms = measure_rms(&output[start..end]);
        assert!(
            rms < 0.003,
            "alias energy survived downsampling: rms {rms} (normalized)"
        );
    }

    #[test]
    fn output_is_continuous_across_source_block_boundaries() {
        let rate = 96_000;
        let hz = 440.0;
        let frames = rate as usize;
        let input = tone(rate, hz, frames);
        let one_shot = convert(rate, 44_100, &input, frames);
        let split = convert(rate, 44_100, &input, 127);
        assert_eq!(one_shot, split);

        // A step at a splice would show as a jump much larger than the tone's
        // per-sample slope.
        let left: Vec<i32> = one_shot.iter().copied().step_by(2).collect();
        let slope = std::f64::consts::TAU * hz / 44_100.0 * 0.5 * FULL_SCALE;
        let largest = left
            .windows(2)
            .map(|pair| (f64::from(pair[1]) - f64::from(pair[0])).abs())
            .fold(0.0f64, f64::max);
        assert!(
            largest < slope.abs() * 1.8 + 1_000.0,
            "step {largest} vs {slope}"
        );
    }
}
