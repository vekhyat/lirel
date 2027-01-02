//! Bandlimited streaming conversion of a decoded track to another sample rate.
//!
//! Used only for processed transitions. The converter keeps its filter history
//! across input blocks, so a transition can mix a pre-decoded head and then
//! continue with the same converter state through the remainder of the song.
//! Output frame `m` corresponds to source time `m / target_rate`, even at the
//! beginning and end (the signal is zero-padded outside the source range).
//!
//! Downsampling uses a Kaiser-windowed sinc low-pass with a guard band below
//! the destination Nyquist frequency. The kernel length scales with the source
//! rate and the guard-band width, capped so table memory and per-frame work stay
//! bounded at high rates.

use crate::{Error, Result};

/// Fractional phases stored in the interpolation table.
const PHASES: usize = 512;
/// Maximum frames produced by one call, bounding the reusable output buffer.
pub(crate) const MAX_OUTPUT_FRAMES: usize = 4096;
const MAX_CHANNELS: usize = 8;
/// Stop-band attenuation used to size the Kaiser low-pass.
const KERNEL_ATTENUATION_DB: f64 = 80.0;
/// Kaiser beta for the selected attenuation.
const KERNEL_BETA: f64 = 0.1102 * (KERNEL_ATTENUATION_DB - 8.7);
/// Upper bound on half the kernel taps; keeps the phase table and work bounded.
const MAX_HALF_TAPS: usize = 512;
const MAX_TAPS: usize = MAX_HALF_TAPS * 2;
const MIN_HALF_TAPS: usize = 8;
/// Passband edge preserved whenever the destination Nyquist allows it.
const PASSBAND_HZ: f64 = 20_000.0;
/// Soft-knee guard for filter overshoot; normal sub-0.95 FS signals are unchanged.
const OUTPUT_KNEE: f64 = 0.95;
const OUTPUT_CEILING: f64 = 0.999;
const FULL_SCALE: f64 = 2_147_483_648.0;

pub(crate) struct RateMatch {
    source_rate: u32,
    target_rate: u32,
    channels: usize,
    /// Taps on each side of the interpolation point.
    half: usize,
    /// Total kernel taps, always `2 * half`.
    taps: usize,
    /// `(PHASES + 1) * taps` Kaiser-windowed-sinc weights, normalized per phase row.
    table: Vec<f32>,
    /// Interleaved source frames, beginning at absolute source frame `history_base`.
    history: Vec<i32>,
    history_base: u64,
    /// Total source frames appended since the last source reset.
    source_frames: u64,
    /// Output frame index at which the current source timeline begins.
    origin_out: u64,
    /// Fractional source-frame offset at `origin_out`.
    phase_offset: f64,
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
            half: MIN_HALF_TAPS,
            taps: MIN_HALF_TAPS * 2,
            table: Vec::new(),
            history: Vec::with_capacity((MAX_OUTPUT_FRAMES / 2 + MAX_TAPS) * channels),
            history_base: 0,
            source_frames: 0,
            origin_out: 0,
            phase_offset: 0.0,
            next_out: 0,
            total_out: None,
            input_eof: false,
            output: Vec::with_capacity(MAX_OUTPUT_FRAMES * channels),
        };
        converter.rebuild_table()?;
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

    /// Filter radius in source frames, for pre-roll when handing over a source
    /// in the middle of a matched track.
    pub(crate) fn half_taps(&self) -> u64 {
        self.half as u64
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
        let remaining = if self.phase_offset == 0.0 {
            scale_frames(self.source_frames, self.source_rate, self.target_rate)
        } else {
            let frames = (self.source_frames as f64 - self.phase_offset).max(0.0)
                * f64::from(self.target_rate)
                / f64::from(self.source_rate);
            frames.round() as u64
        };
        self.total_out = Some(self.origin_out + remaining);
    }

    /// Starts a new source stream at the current output position (used when a
    /// decoder handoff replaces the source mid-track). Output rate stays fixed.
    /// `phase_frames` is the fractional source-frame position of `next_out` in
    /// the new source; keeping it avoids integer-frame phase drift.
    pub(crate) fn restart(
        &mut self,
        source_rate: u32,
        channels: usize,
        phase_frames: f64,
    ) -> Result<()> {
        validate(source_rate, self.target_rate, channels)?;
        if channels != self.channels {
            return Err(Error::Source("channel layout changed during rate matching"));
        }
        if !phase_frames.is_finite() || phase_frames < 0.0 {
            return Err(Error::Source("invalid rate-match phase offset"));
        }
        if source_rate != self.source_rate {
            let previous = self.source_rate;
            self.source_rate = source_rate;
            if let Err(e) = self.rebuild_table() {
                self.source_rate = previous;
                return Err(e);
            }
        }
        self.history.clear();
        self.history_base = 0;
        self.source_frames = 0;
        self.origin_out = self.next_out;
        self.phase_offset = phase_frames;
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
        let half = self.half;
        let taps = self.taps;
        let half_i64 = half as i64;
        let mut weights = [0.0f64; MAX_TAPS];
        while self.output.len() / channels < limit {
            if self.total_out.is_some_and(|total| self.next_out >= total) {
                break;
            }
            let (base, frac) = self.position_of(self.next_out);
            // The window reaches `base + half`; wait until that frame has
            // arrived, unless this is the end and zero-padding is implied.
            if !self.input_eof && base + half as u64 >= self.source_frames {
                break;
            }

            self.drop_before(base.saturating_sub(half as u64 - 1));

            let phase = frac * PHASES as f64;
            let row = (phase.floor() as usize).min(PHASES - 1);
            let part = phase - row as f64;
            let lower = row * taps;
            let upper = (row + 1) * taps;
            for (index, weight) in weights[..taps].iter_mut().enumerate() {
                let a = f64::from(self.table[lower + index]);
                let b = f64::from(self.table[upper + index]);
                *weight = a + (b - a) * part;
            }

            let first_index = base as i64 - half_i64 + 1;
            for channel in 0..channels {
                let mut sum = 0.0f64;
                for (index, weight) in weights[..taps].iter().enumerate() {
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
                self.output.push(round_output(sum));
            }
            self.next_out += 1;
        }
        self.trim_history();
        self.output.len() / channels
    }

    /// Maps an absolute output frame index to `(floor(source_frame), fraction)`.
    fn position_of(&self, out_index: u64) -> (u64, f64) {
        let relative = out_index.saturating_sub(self.origin_out);
        let whole_phase = self.phase_offset.floor();
        let frac_phase = self.phase_offset - whole_phase;
        let numerator = u128::from(relative) * u128::from(self.source_rate)
            + u128::from(whole_phase as u64) * u128::from(self.target_rate);
        let mut base = (numerator / u128::from(self.target_rate)) as u64;
        let remainder =
            (numerator % u128::from(self.target_rate)) as f64 / f64::from(self.target_rate);
        let frac = remainder + frac_phase;
        let carry = frac.floor();
        base += carry as u64;
        (base, frac - carry)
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
        let (base, _) = self.position_of(self.next_out);
        self.drop_before(base.saturating_sub(self.half as u64 - 1));
    }

    fn rebuild_table(&mut self) -> Result<()> {
        let (half, cutoff) = kernel_design(self.source_rate, self.target_rate);
        let taps = half * 2;
        let mut table = Vec::with_capacity((PHASES + 1) * taps);
        let mut row = vec![0.0f64; taps];
        let half_f = half as f64;
        let window_scale = 1.0 / bessel_i0(KERNEL_BETA);
        for phase in 0..=PHASES {
            let frac = phase as f64 / PHASES as f64;
            for (index, value) in row.iter_mut().enumerate() {
                let t = frac + half_f - 1.0 - index as f64;
                let u = t / half_f;
                let window = if u.abs() < 1.0 {
                    bessel_i0(KERNEL_BETA * (1.0 - u * u).sqrt()) * window_scale
                } else {
                    0.0
                };
                let x = cutoff * t;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                };
                *value = cutoff * sinc * window;
            }
            normalize_row(&row, &mut table)?;
        }
        self.half = half;
        self.taps = taps;
        self.table = table;
        Ok(())
    }
}

/// Kernel radius used when matching `source_rate` to `target_rate`.
pub(crate) fn half_taps_for(source_rate: u32, target_rate: u32) -> u64 {
    kernel_design(source_rate, target_rate).0 as u64
}

/// Chooses the kernel radius and normalized cutoff for a conversion.
fn kernel_design(source_rate: u32, target_rate: u32) -> (usize, f64) {
    let source = f64::from(source_rate);
    let limit_rate = f64::from(source_rate.min(target_rate));
    let nyquist = limit_rate * 0.5;
    let passband = if nyquist <= PASSBAND_HZ * 1.05 {
        nyquist * 0.9
    } else {
        (nyquist * 0.9).max(PASSBAND_HZ).min(nyquist * 0.95)
    };
    let transition = (nyquist - passband).max(1.0);
    let cutoff_hz = (nyquist + passband) * 0.5;
    let cutoff = 2.0 * cutoff_hz / source;
    let taps = ((KERNEL_ATTENUATION_DB - 8.0)
        / (2.285 * std::f64::consts::TAU * (transition / source)))
        .ceil() as usize;
    let half = taps.div_ceil(2).clamp(MIN_HALF_TAPS, MAX_HALF_TAPS);
    (half, cutoff)
}

/// Modified Bessel function of the first kind, order zero, for Kaiser windows.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x * 0.5;
    for k in 1..64 {
        let ratio = half / k as f64;
        term *= ratio * ratio;
        sum += term;
        if term < 1e-16 * sum {
            break;
        }
    }
    sum
}

#[cfg(test)]
fn kaiser_window(u: f64, beta: f64) -> f64 {
    if !u.is_finite() || u.abs() >= 1.0 {
        return 0.0;
    }
    bessel_i0(beta * (1.0 - u * u).sqrt()) / bessel_i0(beta)
}

/// Normalizes one kernel row, rejecting a degenerate or numerically unstable
/// row instead of silently amplifying near-zero weights.
fn normalize_row(row: &[f64], out: &mut Vec<f32>) -> Result<()> {
    let gain: f64 = row.iter().sum();
    if !gain.is_finite() || gain <= 0.05 {
        return Err(Error::Source("invalid rate-match interpolation kernel"));
    }
    let start = out.len();
    for &value in row {
        let weight = value / gain;
        if !weight.is_finite() || weight.abs() > 4.0 {
            out.truncate(start);
            return Err(Error::Source("unstable rate-match interpolation kernel"));
        }
        out.push(weight as f32);
    }
    Ok(())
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

/// Smoothly keeps filter overshoot below full scale instead of flattening it
/// into a hard-clamped plateau. Signals below `OUTPUT_KNEE` are untouched.
#[inline(always)]
fn soft_limit(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    let abs = x.abs();
    let knee = OUTPUT_KNEE * FULL_SCALE;
    if abs <= knee {
        return x;
    }
    let ceiling = OUTPUT_CEILING * FULL_SCALE;
    let over = (abs - knee) / (FULL_SCALE - knee);
    let shaped = knee + (ceiling - knee) * (over / (1.0 + over));
    shaped.copysign(x)
}

#[inline(always)]
fn round_output(x: f64) -> i32 {
    round_i32(soft_limit(x))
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

    fn tone_amp(rate: u32, hz: f64, amp: f64, frames: usize) -> Vec<i32> {
        (0..frames)
            .flat_map(|i| {
                let phase = std::f64::consts::TAU * hz * i as f64 / f64::from(rate);
                let sample = round_i32(phase.sin() * amp * FULL_SCALE);
                [sample, sample]
            })
            .collect()
    }

    fn tone(rate: u32, hz: f64, frames: usize) -> Vec<i32> {
        tone_amp(rate, hz, 0.5, frames)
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
            // Count rising zero crossings across consecutive frames of one
            // channel, not across the left and right samples of one frame.
            let left: Vec<i32> = output[2_000..output.len() - 2_000]
                .iter()
                .step_by(2)
                .copied()
                .collect();
            let crossings = left
                .windows(2)
                .filter(|pair| pair[0] <= 0 && pair[1] > 0)
                .count();
            let seconds = (left.len() - 1) as f64 / f64::from(to);
            let heard = crossings as f64 / seconds;
            assert!(
                (heard - hz).abs() < 3.0,
                "{from}->{to}: {heard} Hz for {hz}"
            );
        }
    }

    #[test]
    fn kernel_window_is_centred_and_vanishes_at_endpoints() {
        let window = |u| kaiser_window(u, KERNEL_BETA);
        assert!((window(0.0) - 1.0).abs() < 1e-12);
        assert_eq!(window(1.0), 0.0);
        assert_eq!(window(-1.0), 0.0);
        assert_eq!(window(1.01), 0.0);
        assert_eq!(window(f64::NAN), 0.0);
        assert!(window(0.0) > window(0.25));
        assert!(window(0.25) > window(0.5));
        assert!(window(0.5) > window(0.75));
        assert!(window(0.75) > window(0.99));
        assert!((window(0.25) - window(-0.25)).abs() < 1e-12);
        assert!((window(0.5) - window(-0.5)).abs() < 1e-12);
        assert!(window(0.99) > 0.0);
    }

    #[test]
    fn phase_table_is_normalized_symmetric_and_continuous() {
        for (from, to) in [
            (96_000u32, 44_100u32),
            (44_100, 96_000),
            (48_000, 44_100),
            (44_100, 48_000),
        ] {
            let converter = RateMatch::new(from, to, 2).unwrap();
            let taps = converter.taps;
            assert!(taps <= MAX_TAPS);
            assert_eq!(converter.table.len(), (PHASES + 1) * taps);
            let mut previous: Option<&[f32]> = None;
            for phase in 0..=PHASES {
                let row = &converter.table[phase * taps..(phase + 1) * taps];
                assert!(row.iter().all(|w| w.is_finite()));
                let gain: f64 = row.iter().map(|&w| f64::from(w)).sum();
                assert!((gain - 1.0).abs() < 1e-3, "{from}->{to}: row gain {gain}");
                let peak = row
                    .iter()
                    .map(|&w| f64::from(w).abs())
                    .fold(0.0f64, f64::max);
                assert!(peak <= 2.0, "{from}->{to}: row peak {peak}");
                if let Some(previous) = previous {
                    let step = previous
                        .iter()
                        .zip(row)
                        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs())
                        .fold(0.0f64, f64::max);
                    assert!(step < 0.25, "{from}->{to}: phase step {step}");
                }
                previous = Some(row);
            }
        }
        // The fractional phase 1 row is the phase 0 row shifted by one tap.
        let converter = RateMatch::new(48_000, 96_000, 2).unwrap();
        let taps = converter.taps;
        let first = &converter.table[..taps];
        let last = &converter.table[PHASES * taps..(PHASES + 1) * taps];
        assert!(first[taps - 1].abs() < 1e-5);
        assert!(last[0].abs() < 1e-5);
        for index in 1..taps {
            assert!((last[index] - first[index - 1]).abs() < 1e-5);
        }
    }

    #[test]
    fn resampling_stays_within_headroom() {
        for (from, to, hz) in [
            (44_100u32, 96_000u32, 1_000.0f64),
            (96_000, 44_100, 440.0),
            (48_000, 44_100, 330.0),
            (44_100, 48_000, 523.25),
        ] {
            let input = tone(from, hz, from as usize * 2);
            let output = convert(from, to, &input, 1_024);
            let peak = output[2_000..output.len() - 2_000]
                .iter()
                .map(|&sample| (f64::from(sample) / FULL_SCALE).abs())
                .fold(0.0f64, f64::max);
            assert!(
                (0.49..=0.52).contains(&peak),
                "{from}->{to}: peak {peak} for a 0.5 full-scale tone"
            );
        }
    }

    #[test]
    fn overshoot_is_smoothed_but_normal_gain_is_unchanged() {
        let frames = 96_000usize;
        // Alternating +/-0.9 FS halves create a large step whose Gibbs
        // overshoot would exceed full scale.
        let step: Vec<i32> = (0..frames)
            .flat_map(|i| {
                let sample = if i < frames / 2 {
                    (-0.9 * FULL_SCALE) as i32
                } else {
                    (0.9 * FULL_SCALE) as i32
                };
                [sample, sample]
            })
            .collect();
        let output = convert(96_000, 44_100, &step, 1_024);
        let peak = output[2_000..output.len() - 2_000]
            .iter()
            .map(|&s| f64::from(s).abs() / FULL_SCALE)
            .fold(0.0f64, f64::max);
        assert!(
            peak < OUTPUT_CEILING,
            "overshoot still hard-clamped: {peak}"
        );
        assert!(peak > 0.95, "step did not reach expected headroom: {peak}");
        assert!(output.iter().all(|&s| s != i32::MAX && s != i32::MIN));

        let input = tone_amp(96_000, 1_000.0, 0.9, frames);
        let output = convert(96_000, 44_100, &input, 1_024);
        let rms = measure_rms(&output[2_000..output.len() - 2_000]);
        let expected = 0.9 / std::f64::consts::SQRT_2;
        assert!(
            (rms - expected).abs() < 0.02,
            "normal 0.9 FS gain changed: {rms} vs {expected}"
        );
    }

    #[test]
    fn normalization_rejects_degenerate_kernels() {
        let mut out = Vec::new();
        let zeroes = [0.0; 64];
        assert!(normalize_row(&zeroes, &mut out).is_err());
        let mut tiny = [0.0; 64];
        tiny[32] = 1e-6;
        assert!(normalize_row(&tiny, &mut out).is_err());
        let mut nan = [0.0; 64];
        nan[32] = f64::NAN;
        assert!(normalize_row(&nan, &mut out).is_err());
        let mut cancelling = [0.0; 64];
        cancelling[32] = 1.0;
        cancelling[33] = -1.0;
        assert!(normalize_row(&cancelling, &mut out).is_err());
        let mut impulse = [0.0; 64];
        impulse[32] = 1.0;
        normalize_row(&impulse, &mut out).unwrap();
        assert_eq!(out[32], 1.0);
        assert!(out.iter().enumerate().all(|(i, &w)| i == 32 || w == 0.0));
        assert!(RateMatch::new(0, 44_100, 2).is_err());
        assert!(RateMatch::new(44_100, 96_000, 0).is_err());
    }

    #[test]
    fn downsampling_rejects_near_nyquist_foldover() {
        for (source_rate, target_rate) in [(48_000u32, 44_100u32), (96_000, 44_100)] {
            for hz in [22_500.0, 23_000.0, 24_000.0] {
                let frames = source_rate as usize / 2;
                let input = tone(source_rate, hz, frames);
                let output = convert(source_rate, target_rate, &input, 1_024);
                let start = 1_000;
                let end = output.len() - 1_000;
                let rms = measure_rms(&output[start..end]);
                assert!(
                    rms < 0.002,
                    "{source_rate}->{target_rate} at {hz} Hz: alias rms {rms}"
                );
            }
        }
    }

    #[test]
    fn downsampling_preserves_20khz_passband() {
        for (source_rate, target_rate) in
            [(48_000u32, 44_100u32), (96_000, 44_100), (44_100, 96_000)]
        {
            let frames = source_rate as usize / 2;
            let input = tone(source_rate, 20_000.0, frames);
            let output = convert(source_rate, target_rate, &input, 1_024);
            let rms = measure_rms(&output[1_000..output.len() - 1_000]);
            let expected = 0.5 / std::f64::consts::SQRT_2;
            assert!(
                (rms - expected).abs() < 0.01,
                "{source_rate}->{target_rate} at 20 kHz: rms {rms} vs {expected}"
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
    fn high_rate_conversion_is_bounded_and_keeps_timing() {
        let converter = RateMatch::new(192_000, 44_100, 2).unwrap();
        assert!(converter.taps <= MAX_TAPS);
        assert!(converter.table.len() <= (PHASES + 1) * MAX_TAPS);
        let frames = 192_000usize / 4;
        let input = tone(192_000, 1_000.0, frames);
        let output = convert(192_000, 44_100, &input, 1_024);
        let expected = ((frames as u128 * 44_100u128 + 192_000u128 / 2) / 192_000u128) as usize;
        assert_eq!(output.len() / 2, expected);
        let rms = measure_rms(&output[1_000..output.len() - 1_000]);
        assert!(
            (rms - 0.5 / std::f64::consts::SQRT_2).abs() < 0.02,
            "192k->44.1k rms {rms}"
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
