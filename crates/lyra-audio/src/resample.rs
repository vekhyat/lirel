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
    /// Interleaved source frames; live samples start at `history_start`, which
    /// corresponds to absolute source frame `history_base`.
    history: Vec<i32>,
    history_start: usize,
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
            history_start: 0,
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
        if self.history_start > 0
            && self.history.len().saturating_add(samples.len()) > self.history.capacity()
        {
            self.compact_history();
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
        self.history_start = 0;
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
        match self.channels {
            1 => self.produce_fixed::<1>(limit),
            2 => self.produce_fixed::<2>(limit),
            3 => self.produce_fixed::<3>(limit),
            4 => self.produce_fixed::<4>(limit),
            5 => self.produce_fixed::<5>(limit),
            6 => self.produce_fixed::<6>(limit),
            7 => self.produce_fixed::<7>(limit),
            8 => self.produce_fixed::<8>(limit),
            _ => 0,
        }
    }

    fn produce_fixed<const C: usize>(&mut self, limit: usize) -> usize {
        debug_assert_eq!(self.channels, C);
        let half = self.half;
        let half_u64 = half as u64;
        let taps = self.taps;
        let source_rate = u64::from(self.source_rate);
        let target_rate = u64::from(self.target_rate);
        let target_rate_f = f64::from(self.target_rate);
        let step_whole = source_rate / target_rate;
        let step_rem = source_rate % target_rate;
        let whole_phase = self.phase_offset.floor();
        let frac_phase = self.phase_offset - whole_phase;
        let whole_phase_u64 = whole_phase as u64;

        let relative = self.next_out.saturating_sub(self.origin_out);
        let init_num = u128::from(relative) * u128::from(source_rate);
        let mut q = (init_num / u128::from(target_rate)) as u64 + whole_phase_u64;
        let mut r = (init_num % u128::from(target_rate)) as u64;

        let live_history = &self.history[self.history_start..];
        let (live_frames, _) = live_history.as_chunks::<C>();
        let history_base = self.history_base;
        let min_source = i128::from(history_base);
        let max_source = i128::from(
            self.source_frames
                .min(history_base.saturating_add(live_frames.len() as u64)),
        );
        let half_i128 = i128::from(half_u64);
        let taps_i128 = i128::from(taps as u64);
        let table = &self.table;
        let total_out = self.total_out;
        let input_eof = self.input_eof;
        let source_frames = self.source_frames;

        let mut produced = 0usize;
        while produced < limit {
            if total_out.is_some_and(|total| self.next_out >= total) {
                break;
            }
            let remainder = r as f64 / target_rate_f;
            let (base, frac) = if frac_phase == 0.0 {
                (q, remainder)
            } else {
                let f = remainder + frac_phase;
                let carry = f.floor();
                (q + carry as u64, f - carry)
            };
            // The window reaches `base + half`; wait until that frame has
            // arrived, unless this is the end and zero-padding is implied.
            if !input_eof && base + half_u64 >= source_frames {
                break;
            }

            let phase = frac * PHASES as f64;
            let row = (phase.floor() as usize).min(PHASES - 1);
            let part = phase - row as f64;

            let first = i128::from(base) - half_i128 + 1;
            let last = first + taps_i128;
            let lo = first.max(min_source);
            let hi = last.min(max_source);

            let sums = if lo < hi {
                let start_tap = (lo - first) as usize;
                let count = (hi - lo) as usize;
                let end_tap = start_tap + count;
                let src_start = (lo - min_source) as usize;
                let frames = &live_frames[src_start..src_start + count];
                let lower = &table[row * taps + start_tap..row * taps + end_tap];
                let upper = &table[(row + 1) * taps + start_tap..(row + 1) * taps + end_tap];
                convolve_channels(lower, upper, part, frames)
            } else {
                [0.0f64; C]
            };

            let mut out_frame = [0i32; C];
            for (dst, sum) in out_frame.iter_mut().zip(sums) {
                *dst = round_output(sum);
            }
            self.output.extend_from_slice(&out_frame);

            self.next_out += 1;
            produced += 1;
            q += step_whole;
            r += step_rem;
            if r >= target_rate {
                r -= target_rate;
                q += 1;
            }
        }
        self.trim_history();
        produced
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
        let held = ((self.history.len() - self.history_start) / self.channels) as u64;
        let drop = (keep_from - self.history_base).min(held) as usize;
        if drop == 0 {
            return;
        }
        let samples = drop * self.channels;
        self.history_start += samples;
        self.history_base += drop as u64;
        if self.history_start == self.history.len() {
            self.history.clear();
            self.history_start = 0;
        }
    }

    fn compact_history(&mut self) {
        if self.history_start == 0 {
            return;
        }
        let remaining = self.history.len() - self.history_start;
        if remaining == 0 {
            self.history.clear();
        } else {
            self.history.copy_within(self.history_start.., 0);
            self.history.truncate(remaining);
        }
        self.history_start = 0;
    }

    fn trim_history(&mut self) {
        if self.is_finished() {
            self.history.clear();
            self.history_start = 0;
            self.history_base = self.source_frames;
            return;
        }
        let (base, _) = self.position_of(self.next_out);
        self.drop_before(base.saturating_sub(self.half as u64 - 1));
    }

    fn rebuild_table(&mut self) -> Result<()> {
        let (half, cutoff) = kernel_design(self.source_rate, self.target_rate);
        let taps = half * 2;
        let mut table = vec![0.0f32; (PHASES + 1) * taps];
        let mut row = vec![0.0f64; taps];
        let half_f = half as f64;
        let window_scale = 1.0 / bessel_i0(KERNEL_BETA);
        // The Kaiser-windowed sinc kernel is even in `t`, and `PHASES` is a power of two, so
        // phase `PHASES - phase` has the exact same unnormalized weights in reverse tap order.
        for phase in 0..=PHASES / 2 {
            let frac = phase as f64 / PHASES as f64;
            let eval_count = if phase * 2 == PHASES { half } else { taps };
            for (index, value) in row[..eval_count].iter_mut().enumerate() {
                let t = frac + half_f - 1.0 - index as f64;
                let u = t / half_f;
                let window = if u.abs() < 1.0 {
                    bessel_i0(KERNEL_BETA * (1.0 - u * u).sqrt()) * window_scale
                } else {
                    0.0
                };
                // Keep the full product even at the exact endpoints, where the
                // window is zero, so signed zero bits match the unsplit table.
                let x = cutoff * t;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                };
                *value = cutoff * sinc * window;
            }
            if phase * 2 == PHASES {
                for index in 0..half {
                    row[taps - 1 - index] = row[index];
                }
            }
            normalize_row_into(&row, &mut table[phase * taps..(phase + 1) * taps])?;
            let mirror = PHASES - phase;
            if mirror != phase {
                row.reverse();
                normalize_row_into(&row, &mut table[mirror * taps..(mirror + 1) * taps])?;
            }
        }
        self.half = half;
        self.taps = taps;
        self.table = table;
        Ok(())
    }
}

/// Evaluates one interpolated FIR window across all channels in a single linear pass, keeping
/// exact per-channel left-to-right IEEE 754 accumulation order.
#[inline(always)]
fn convolve_channels<const C: usize>(
    lower: &[f32],
    upper: &[f32],
    part: f64,
    frames: &[[i32; C]],
) -> [f64; C] {
    let len = frames.len();
    let lower = &lower[..len];
    let upper = &upper[..len];
    let mut sums = [0.0f64; C];
    if part == 0.0 {
        for (&a, frame) in lower.iter().zip(frames) {
            let w = f64::from(a);
            for (sum, &sample) in sums.iter_mut().zip(frame) {
                *sum += w * f64::from(sample);
            }
        }
    } else {
        for ((&a, &b), frame) in lower.iter().zip(upper).zip(frames) {
            let a = f64::from(a);
            let b = f64::from(b);
            let w = a + (b - a) * part;
            for (sum, &sample) in sums.iter_mut().zip(frame) {
                *sum += w * f64::from(sample);
            }
        }
    }
    sums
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

/// Normalizes one kernel row into `dst`, rejecting a degenerate or numerically
/// unstable row instead of silently amplifying near-zero weights.
fn normalize_row_into(row: &[f64], dst: &mut [f32]) -> Result<()> {
    debug_assert_eq!(row.len(), dst.len());
    let gain: f64 = row.iter().sum();
    if !gain.is_finite() || gain <= 0.05 {
        return Err(Error::Source("invalid rate-match interpolation kernel"));
    }
    for (slot, &value) in dst.iter_mut().zip(row) {
        let weight = value / gain;
        if !weight.is_finite() || weight.abs() > 4.0 {
            return Err(Error::Source("unstable rate-match interpolation kernel"));
        }
        *slot = weight as f32;
    }
    Ok(())
}

#[cfg(test)]
fn normalize_row(row: &[f64], out: &mut Vec<f32>) -> Result<()> {
    let start = out.len();
    out.resize(start + row.len(), 0.0);
    if let Err(err) = normalize_row_into(row, &mut out[start..]) {
        out.truncate(start);
        return Err(err);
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
    let limited = soft_limit(x);
    (limited + 0.5_f64.copysign(limited)) as i32
}

#[cfg(test)]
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

    /// Reference implementation mirroring the original PR #161 algorithm (full-phase table build,
    /// per-frame `drop_before` memmove, per-frame `u128` `position_of`, stack `weights` buffer,
    /// and channel-outer per-tap bounds-checked loop).
    struct NaiveRateMatch {
        source_rate: u32,
        target_rate: u32,
        channels: usize,
        half: usize,
        taps: usize,
        table: Vec<f32>,
        history: Vec<i32>,
        history_base: u64,
        source_frames: u64,
        origin_out: u64,
        phase_offset: f64,
        next_out: u64,
        total_out: Option<u64>,
        input_eof: bool,
        output: Vec<i32>,
    }

    impl NaiveRateMatch {
        fn new(source_rate: u32, target_rate: u32, channels: usize) -> Result<Self> {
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

        fn push(&mut self, samples: &[i32]) {
            debug_assert_eq!(samples.len() % self.channels, 0);
            if samples.is_empty() {
                return;
            }
            let frames = samples.len() / self.channels;
            self.history.extend_from_slice(samples);
            self.source_frames += frames as u64;
        }

        fn mark_eof(&mut self) {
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

        fn restart(&mut self, source_rate: u32, channels: usize, phase_frames: f64) -> Result<()> {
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

        fn produce(&mut self, max_frames: usize) -> usize {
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
                    self.output.push(round_i32(soft_limit(sum)));
                }
                self.next_out += 1;
            }
            self.trim_history();
            self.output.len() / channels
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

    fn assert_table_bits_equal(context: &str, opt: &RateMatch, naive: &NaiveRateMatch) {
        assert_eq!(opt.taps, naive.taps, "{context}: tap count mismatch");
        assert_eq!(
            opt.table.len(),
            naive.table.len(),
            "{context}: phase table length mismatch"
        );
        for (index, (&opt_weight, &naive_weight)) in opt.table.iter().zip(&naive.table).enumerate()
        {
            assert_eq!(
                opt_weight.to_bits(),
                naive_weight.to_bits(),
                "{context}: phase {} tap {} differs: {opt_weight:?} ({:#010x}) vs {naive_weight:?} ({:#010x})",
                index / opt.taps,
                index % opt.taps,
                opt_weight.to_bits(),
                naive_weight.to_bits(),
            );
        }
    }

    fn multichannel_tone(rate: u32, frames: usize, channels: usize) -> Vec<i32> {
        let mut out = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            for ch in 0..channels {
                let hz = 330.0 + ch as f64 * 185.0;
                let amp = 0.55 - ch as f64 * 0.04;
                let x = amp * (std::f64::consts::TAU * hz * t).sin()
                    + 0.15 * (std::f64::consts::TAU * (hz * 3.5) * t).cos();
                out.push(round_i32(x * FULL_SCALE));
            }
        }
        out
    }

    fn convert_channels(
        source_rate: u32,
        target_rate: u32,
        channels: usize,
        input: &[i32],
        chunk: usize,
    ) -> Vec<i32> {
        let mut converter = RateMatch::new(source_rate, target_rate, channels).unwrap();
        let frames = input.len() / channels;
        let mut at = 0;
        let mut out = Vec::new();
        while at < frames {
            let end = (at + chunk).min(frames);
            converter.push(&input[at * channels..end * channels]);
            at = end;
            while converter.produce(MAX_OUTPUT_FRAMES) > 0 {
                out.extend_from_slice(converter.output());
            }
        }
        converter.mark_eof();
        while converter.produce(MAX_OUTPUT_FRAMES) > 0 {
            out.extend_from_slice(converter.output());
            if converter.is_finished() {
                break;
            }
        }
        out
    }

    fn convert_naive_channels(
        source_rate: u32,
        target_rate: u32,
        channels: usize,
        input: &[i32],
        chunk: usize,
    ) -> Vec<i32> {
        let mut converter = NaiveRateMatch::new(source_rate, target_rate, channels).unwrap();
        let frames = input.len() / channels;
        let mut at = 0;
        let mut out = Vec::new();
        while at < frames {
            let end = (at + chunk).min(frames);
            converter.push(&input[at * channels..end * channels]);
            at = end;
            while converter.produce(MAX_OUTPUT_FRAMES) > 0 {
                out.extend_from_slice(&converter.output);
            }
        }
        converter.mark_eof();
        while converter.produce(MAX_OUTPUT_FRAMES) > 0 {
            out.extend_from_slice(&converter.output);
            if converter.input_eof
                && converter
                    .total_out
                    .is_some_and(|total| converter.next_out >= total)
            {
                break;
            }
        }
        out
    }

    fn dft_mag_db(pcm: &[i32], channels: usize, channel: usize, rate: u32, hz: f64) -> f64 {
        let frames = pcm.len() / channels;
        let step = std::f64::consts::TAU * hz / f64::from(rate);
        let mut re = 0.0f64;
        let mut im = 0.0f64;
        for (i, frame) in pcm.chunks_exact(channels).enumerate() {
            let x = f64::from(frame[channel]) / FULL_SCALE;
            let (sin, cos) = (step * i as f64).sin_cos();
            re += x * cos;
            im += x * sin;
        }
        let mag = 2.0 * f64::hypot(re, im) / frames.max(1) as f64;
        20.0 * mag.max(1e-15).log10()
    }

    #[test]
    fn produce_table_and_handoff_match_naive_reference_bit_for_bit() {
        for (from, to, channels, chunk) in [
            (44_100u32, 96_000u32, 2usize, 127usize),
            (96_000, 44_100, 2, 1_024),
            (192_000, 44_100, 2, 2_048),
            (48_000, 96_000, 2, 512),
            (96_000, 48_000, 1, 333),
            (48_000, 44_100, 6, 512),
            (44_100, 48_000, 8, 256),
        ] {
            let opt = RateMatch::new(from, to, channels).unwrap();
            let naive = NaiveRateMatch::new(from, to, channels).unwrap();
            assert_table_bits_equal(&format!("{from}->{to} ({channels} ch)"), &opt, &naive);

            let frames = (from as usize / 16).max(512);
            let input = multichannel_tone(from, frames, channels);
            let actual = convert_channels(from, to, channels, &input, chunk);
            let expected = convert_naive_channels(from, to, channels, &input, chunk);
            assert_eq!(
                actual, expected,
                "{from}->{to} ({channels} ch, chunk={chunk}): PCM mismatch"
            );
        }

        // Exact phase endpoints for 96k->44.1k preserve the signed zero taps of the full table.
        let endpoint = RateMatch::new(96_000, 44_100, 2).unwrap();
        let taps = endpoint.taps;
        assert_eq!(endpoint.table[taps - 1].to_bits(), (-0.0f32).to_bits());
        assert_eq!(endpoint.table[PHASES * taps].to_bits(), (-0.0f32).to_bits());

        // Mid-track restart with fractional phase offset and source-rate switch.
        let part1 = multichannel_tone(96_000, 4_096, 2);
        let part2 = multichannel_tone(48_000, 3_072, 2);
        let mut opt = RateMatch::new(96_000, 44_100, 2).unwrap();
        let mut naive = NaiveRateMatch::new(96_000, 44_100, 2).unwrap();

        let mut opt_out = Vec::new();
        let mut naive_out = Vec::new();
        opt.push(&part1);
        naive.push(&part1);
        while opt.produce(MAX_OUTPUT_FRAMES) > 0 {
            opt_out.extend_from_slice(opt.output());
        }
        while naive.produce(MAX_OUTPUT_FRAMES) > 0 {
            naive_out.extend_from_slice(&naive.output);
        }
        assert_eq!(opt_out, naive_out);

        for phase_frames in [37.625f64, 0.875] {
            opt.restart(48_000, 2, phase_frames).unwrap();
            naive.restart(48_000, 2, phase_frames).unwrap();
            assert_table_bits_equal(
                &format!("handoff restart to 48k (phase_frames={phase_frames})"),
                &opt,
                &naive,
            );
            opt.push(&part2);
            naive.push(&part2);
            opt.mark_eof();
            naive.mark_eof();
            while opt.produce(MAX_OUTPUT_FRAMES) > 0 {
                opt_out.extend_from_slice(opt.output());
            }
            while naive.produce(MAX_OUTPUT_FRAMES) > 0 {
                naive_out.extend_from_slice(&naive.output);
            }
            assert_eq!(
                opt_out, naive_out,
                "handoff restart with phase_frames={phase_frames} mismatched"
            );
        }
    }

    #[test]
    fn history_cursor_stays_bounded_and_matches_one_shot() {
        let source_rate = 96_000u32;
        let target_rate = 44_100u32;
        let channels = 2usize;
        let frames = 40 * 1_024;
        let input = multichannel_tone(source_rate, frames, channels);
        let expected = convert_channels(source_rate, target_rate, channels, &input, frames);

        let mut converter = RateMatch::new(source_rate, target_rate, channels).unwrap();
        let initial_cap = converter.history.capacity();
        let mut streamed = Vec::new();
        for chunk in input.chunks(1_024 * channels) {
            converter.push(chunk);
            while converter.produce(MAX_OUTPUT_FRAMES) > 0 {
                streamed.extend_from_slice(converter.output());
            }
            assert_eq!(
                converter.history.capacity(),
                initial_cap,
                "streaming 1024-frame blocks grew history buffer"
            );
        }
        converter.mark_eof();
        while converter.produce(MAX_OUTPUT_FRAMES) > 0 {
            streamed.extend_from_slice(converter.output());
        }
        assert!(converter.is_finished());
        assert!(converter.history.is_empty());
        assert_eq!(converter.history_start, 0);
        assert_eq!(streamed, expected);
    }

    #[test]
    fn cross_rate_level_and_spectrum_preserve_passband_and_reject_alias() {
        for (source_rate, target_rate, include_alias) in [
            (96_000u32, 44_100u32, true),
            (192_000, 44_100, true),
            (44_100, 96_000, false),
        ] {
            // 0.3 s total: 0.1 s lead-in + 0.1 s exact-integer-cycle DFT window + 0.1 s tail.
            let src_window = source_rate as usize / 10;
            let dst_window = target_rate as usize / 10;
            let passband = [1_000.0f64, 10_000.0, 18_000.0];
            let input: Vec<i32> = (0..src_window * 3)
                .flat_map(|i| {
                    let t = i as f64 / f64::from(source_rate);
                    let mut x: f64 = passband
                        .iter()
                        .map(|&hz| 0.15 * (std::f64::consts::TAU * hz * t).sin())
                        .sum();
                    if include_alias {
                        x += 0.15 * (std::f64::consts::TAU * 30_000.0 * t).sin();
                    }
                    let sample = round_i32(x * FULL_SCALE);
                    [sample, sample]
                })
                .collect();
            let output = convert_channels(source_rate, target_rate, 2, &input, 1_024);
            let src_mid = &input[src_window * 2..src_window * 4];
            let dst_mid = &output[dst_window * 2..dst_window * 4];

            for &hz in &passband {
                let before_db = dft_mag_db(src_mid, 2, 0, source_rate, hz);
                let after_db = dft_mag_db(dst_mid, 2, 0, target_rate, hz);
                assert!(
                    (after_db - before_db).abs() < 0.15,
                    "{source_rate}->{target_rate} @ {hz} Hz: {after_db:+.2} vs {before_db:+.2} dBFS"
                );
            }
            if include_alias {
                // 30 kHz aliases to 14.1 kHz at 44.1 kHz if not low-pass filtered.
                let alias_in_db = dft_mag_db(src_mid, 2, 0, source_rate, 30_000.0);
                let alias_out_db = dft_mag_db(dst_mid, 2, 0, target_rate, 14_100.0);
                assert!(
                    alias_in_db - alias_out_db > 60.0,
                    "{source_rate}->{target_rate} alias rejection {:.1} dB (in {alias_in_db:.1}, out {alias_out_db:.1})",
                    alias_in_db - alias_out_db
                );
            }
        }
    }

    trait RenderBench {
        fn reset(&mut self);
        fn render(&mut self) -> usize;
    }

    struct OptProduceBench<'a> {
        converter: RateMatch,
        input: &'a [i32],
    }

    impl<'a> OptProduceBench<'a> {
        fn new(source_rate: u32, target_rate: u32, channels: usize, input: &'a [i32]) -> Self {
            let mut converter = RateMatch::new(source_rate, target_rate, channels).unwrap();
            converter.history.reserve(input.len());
            converter.output.reserve(MAX_OUTPUT_FRAMES * channels);
            let mut bench = Self { converter, input };
            bench.reset();
            bench
        }
    }

    impl RenderBench for OptProduceBench<'_> {
        fn reset(&mut self) {
            let input = self.input;
            let converter = &mut self.converter;
            converter.history.clear();
            converter.history_start = 0;
            converter.history_base = 0;
            converter.source_frames = 0;
            converter.origin_out = 0;
            converter.phase_offset = 0.0;
            converter.next_out = 0;
            converter.total_out = None;
            converter.input_eof = false;
            converter.output.clear();
            converter.push(input);
            converter.mark_eof();
        }

        fn render(&mut self) -> usize {
            let mut frames = 0usize;
            loop {
                let made = self.converter.produce(MAX_OUTPUT_FRAMES);
                if made == 0 {
                    break;
                }
                frames += made;
                std::hint::black_box(self.converter.output());
            }
            frames
        }
    }

    struct NaiveProduceBench<'a> {
        converter: NaiveRateMatch,
        input: &'a [i32],
    }

    impl<'a> NaiveProduceBench<'a> {
        fn new(source_rate: u32, target_rate: u32, channels: usize, input: &'a [i32]) -> Self {
            let mut converter = NaiveRateMatch::new(source_rate, target_rate, channels).unwrap();
            converter.history.reserve(input.len());
            converter.output.reserve(MAX_OUTPUT_FRAMES * channels);
            let mut bench = Self { converter, input };
            bench.reset();
            bench
        }
    }

    impl RenderBench for NaiveProduceBench<'_> {
        fn reset(&mut self) {
            let input = self.input;
            let converter = &mut self.converter;
            converter.history.clear();
            converter.history_base = 0;
            converter.source_frames = 0;
            converter.origin_out = 0;
            converter.phase_offset = 0.0;
            converter.next_out = 0;
            converter.total_out = None;
            converter.input_eof = false;
            converter.output.clear();
            converter.push(input);
            converter.mark_eof();
        }

        fn render(&mut self) -> usize {
            let mut frames = 0usize;
            loop {
                let made = self.converter.produce(MAX_OUTPUT_FRAMES);
                if made == 0 {
                    break;
                }
                frames += made;
                std::hint::black_box(self.converter.output.as_slice());
            }
            frames
        }
    }

    fn median_render_us<B: RenderBench>(bench: &mut B, iterations: usize) -> f64 {
        bench.reset();
        std::hint::black_box(bench.render());
        let mut trials = [0.0f64; 5];
        for slot in &mut trials {
            let mut total_us = 0.0f64;
            for _ in 0..iterations {
                bench.reset();
                let start = std::time::Instant::now();
                std::hint::black_box(bench.render());
                total_us += start.elapsed().as_secs_f64() * 1e6;
            }
            *slot = total_us / iterations as f64;
        }
        trials.sort_by(f64::total_cmp);
        trials[2]
    }

    /// Reproducible side-by-side comparison of optimized `RateMatch` against the original
    /// PR #161 algorithm, with separate whole-conversion and render-only produce timings.
    ///
    /// Run with:
    /// `cargo test --release -p lyra-audio --lib resample::tests::bench_resample_vs_naive_reference -- --ignored --nocapture`
    #[test]
    #[ignore = "release microbenchmark"]
    fn bench_resample_vs_naive_reference() {
        use std::hint::black_box;
        use std::time::Instant;

        fn median_us(iterations: usize, mut run: impl FnMut()) -> f64 {
            run();
            let mut trials = [0.0f64; 5];
            for slot in &mut trials {
                let start = Instant::now();
                for _ in 0..iterations {
                    run();
                }
                *slot = start.elapsed().as_secs_f64() * 1e6 / iterations as f64;
            }
            trials.sort_by(f64::total_cmp);
            trials[2]
        }

        for (label, from, to, channels, frames, chunk, iterations) in [
            (
                "96k->44.1k stereo, 1024f chunks (0.25s)",
                96_000u32,
                44_100u32,
                2usize,
                24_000usize,
                1_024usize,
                40usize,
            ),
            (
                "192k->44.1k stereo, 4096f ALAC chunks (0.25s)",
                192_000,
                44_100,
                2,
                48_000,
                4_096,
                20,
            ),
            (
                "48k->96k stereo exact-phase, 1024f chunks (0.25s)",
                48_000,
                96_000,
                2,
                12_000,
                1_024,
                40,
            ),
            (
                "96k->44.1k 5.1 (6ch), 1024f chunks (0.1s)",
                96_000,
                44_100,
                6,
                9_600,
                1_024,
                25,
            ),
        ] {
            let input = multichannel_tone(from, frames, channels);
            let check_opt = convert_channels(from, to, channels, &input, chunk);
            let check_ref = convert_naive_channels(from, to, channels, &input, chunk);
            assert_eq!(check_opt, check_ref, "{label}: equivalence check failed");

            let opt_us = median_us(iterations, || {
                black_box(convert_channels(
                    from,
                    to,
                    channels,
                    black_box(&input),
                    chunk,
                ));
            });
            let ref_us = median_us(iterations, || {
                black_box(convert_naive_channels(
                    from,
                    to,
                    channels,
                    black_box(&input),
                    chunk,
                ));
            });
            println!(
                "{label}: whole conversion naive {ref_us:.1} us, optimized {opt_us:.1} us ({:.2}x)",
                ref_us / opt_us.max(1e-9)
            );

            // Render-only produce timing: converters are prebuilt, input and output buffers are
            // preallocated, and reset/input loading stays outside the timed produce loop.
            let mut opt_render = OptProduceBench::new(from, to, channels, &input);
            let mut ref_render = NaiveProduceBench::new(from, to, channels, &input);
            opt_render.reset();
            let opt_frames = opt_render.render();
            ref_render.reset();
            let ref_frames = ref_render.render();
            assert_eq!(
                opt_frames, ref_frames,
                "{label}: render frame count mismatch"
            );
            let opt_render_us = median_render_us(&mut opt_render, iterations);
            let ref_render_us = median_render_us(&mut ref_render, iterations);
            println!(
                "{label}: render-only produce naive {ref_render_us:.1} us, optimized {opt_render_us:.1} us ({:.2}x)",
                ref_render_us / opt_render_us.max(1e-9)
            );
        }

        // Kernel table build comparison (192 kHz -> 44.1 kHz).
        let check_opt = RateMatch::new(192_000, 44_100, 2).unwrap();
        let check_ref = NaiveRateMatch::new(192_000, 44_100, 2).unwrap();
        assert_table_bits_equal("192k->44.1k", &check_opt, &check_ref);
        let table_taps = check_opt.taps;

        let opt_us = median_us(20, || {
            black_box(RateMatch::new(192_000, 44_100, 2).unwrap());
        });
        let ref_us = median_us(20, || {
            black_box(NaiveRateMatch::new(192_000, 44_100, 2).unwrap());
        });
        println!(
            "192k->44.1k kernel table build ({table_taps} taps): naive {ref_us:.1} us, optimized {opt_us:.1} us ({:.2}x)",
            ref_us / opt_us.max(1e-9)
        );
    }
}
