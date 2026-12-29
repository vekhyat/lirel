//! Ten-band graphic equalizer: peaking filters on f64 and an automatic or manual preamp.
//!
//! Neighbouring boosts add up, so a preset lifts parts of the spectrum by more than its highest
//! slider (Dance: +7 dB on the slider, +8.7 dB at 63 Hz), and most masters already peak at full
//! scale. The automatic preamp ([`lyra_core::EqualizerSettings::preamp_db`]) makes room for that,
//! so the dynamics of the music stay as they are without limiting. Turning it off lets the
//! listener set the preamp by hand.

use lyra_core::{EQ_BAND_Q, EQ_BANDS_HZ};

/// Gains are clamped to ±24 dB; non-finite values count as 0 dB.
const MAX_DB: f32 = 24.0;
/// Maximum interleaved channels processed by one equalizer instance (up to 7.1).
const MAX_CHANNELS: usize = 8;
/// Frames between denormal sweeps.
const SWEEP_BLOCK: usize = 64;
/// Time constant of band glides and downward preamp moves.
const GLIDE_SECS: f64 = 0.020;
/// Slower time constant when automatic headroom relaxes upward, so low-frequency SVF
/// resonators (down to 31.25 Hz) finish ringing down before the preamp rises.
const PREAMP_RISE_SECS: f64 = 0.055;
/// Glides this close to their target in dB land on it.
const SETTLED_DB: f64 = 1e-6;
/// Filter states below this are inaudible. Zeroing them keeps silence from decaying into
/// denormals, which are slow to compute with.
const TINY: f64 = 1e-20;

/// Per-frame coefficient of a one-pole smoother with time constant `secs`.
fn smoothing(rate: f64, secs: f64) -> f64 {
    1.0 - (-1.0 / (rate * secs)).exp()
}

#[inline(always)]
fn db_to_linear(db: f64) -> f64 {
    if db == 0.0 {
        1.0
    } else {
        10f64.powf(db / 20.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Equalizer {
    pub preamp_db: f32,
    /// Lower the level automatically to fit the curve's boosts at the stream's sample rate,
    /// in place of `preamp_db`.
    pub auto_preamp: bool,
    /// Gains for [`EQ_BANDS_HZ`], in dB.
    pub bands_db: [f32; 10],
}

impl Equalizer {
    /// True when every gain is 0 dB; such an equalizer leaves samples untouched.
    pub fn is_flat(&self) -> bool {
        (self.auto_preamp || db(self.preamp_db) == 0.0)
            && self.bands_db.iter().all(|&g| db(g) == 0.0)
    }
}

fn db(value: f32) -> f64 {
    if value.is_finite() {
        f64::from(value.clamp(-MAX_DB, MAX_DB))
    } else {
        0.0
    }
}

/// A gain in dB that moves exponentially to its target.
#[derive(Clone, Copy, Debug)]
struct Glide {
    now: f64,
    target: f64,
}

impl Glide {
    fn at(value: f64) -> Self {
        Self {
            now: value,
            target: value,
        }
    }

    fn settled(&self) -> bool {
        self.now == self.target
    }

    #[inline(always)]
    fn step(&mut self, speed: f64) {
        self.now += (self.target - self.now) * speed;
        if (self.target - self.now).abs() <= SETTLED_DB {
            self.now = self.target;
        }
    }
}

/// Peaking filter with the response of the RBJ cookbook one, as a trapezoidal state-variable
/// filter (Simper, "Linear Trapezoidal Integrated SVF"). Its two states stay valid while the gain
/// moves, so the gain can change on every sample. At 0 dB the output is the input, bit for bit.
#[derive(Clone, Copy, Debug)]
struct Band {
    /// `tan(pi * frequency / rate)`. 0.0 for a band the rate cannot carry.
    g: f64,
    /// Current and target band gain in dB. Gliding in dB keeps preamp and band changes
    /// matched in log-gain space so automatic headroom does not overshoot during transitions.
    gain_db: Glide,
    a1: f64,
    a2: f64,
    a3: f64,
    mix: f64,
    state: [[f64; MAX_CHANNELS]; 2],
}

impl Band {
    fn new(rate: u32, freq: f64) -> Self {
        let rate = f64::from(rate);
        let mut band = Self {
            g: if freq * 2.0 < rate {
                (std::f64::consts::PI * freq / rate).tan()
            } else {
                0.0
            },
            gain_db: Glide::at(0.0),
            a1: 0.0,
            a2: 0.0,
            a3: 0.0,
            mix: 0.0,
            state: [[0.0; MAX_CHANNELS]; 2],
        };
        band.tune();
        band
    }

    fn set_target(&mut self, gain_db: f64) {
        self.gain_db.target = if self.g > 0.0 { gain_db } else { 0.0 };
    }

    fn is_identity(&self) -> bool {
        self.gain_db.now == 0.0 && self.gain_db.target == 0.0
    }

    #[inline(always)]
    fn tune(&mut self) {
        let amp = if self.gain_db.now == 0.0 {
            1.0
        } else {
            10f64.powf(self.gain_db.now / 40.0)
        };
        let k = 1.0 / (EQ_BAND_Q * amp);
        self.a1 = 1.0 / (1.0 + self.g * (self.g + k));
        self.a2 = self.g * self.a1;
        self.a3 = self.g * self.a2;
        self.mix = k * (amp * amp - 1.0);
    }

    #[inline(always)]
    fn step(&mut self, frame: &mut [f64]) {
        let [s1, s2] = &mut self.state;
        for ((x, s1), s2) in frame.iter_mut().zip(s1).zip(s2) {
            let v3 = *x - *s2;
            let v1 = self.a1 * *s1 + self.a2 * v3;
            let v2 = *s2 + self.a2 * *s1 + self.a3 * v3;
            *s1 = 2.0 * v1 - *s1;
            *s2 = 2.0 * v2 - *s2;
            *x += self.mix * v1;
        }
    }
}

#[inline(always)]
fn round_i32(x: f64) -> i32 {
    // Inline branchless round-half-away-from-zero with Rust's saturating float-to-int cast
    // avoids libm `round@PLT` calls on baseline x86_64 while clamping to [i32::MIN, i32::MAX].
    (x + 0.5_f64.copysign(x)) as i32
}

/// Zero-latency equalizer for one interleaved stream of up to 7.1 channels at a fixed rate.
///
/// Every change glides without clicks, and a flat or disabled equalizer settles into an exact
/// bit-for-bit bypass.
#[derive(Debug)]
pub struct EqFilter {
    rate: u32,
    speed: f64,
    preamp_rise_speed: f64,
    preamp_speed: f64,
    preamp_db: Glide,
    /// Smooth transient headroom dip (<= 0 dB) peaking mid-glide when releasing a cut next to a
    /// boost causes the interpolated curve peak to rise slightly above the preamp trajectory.
    preamp_dip_db: f64,
    /// Exponential glide fraction remaining (1.0 -> 0.0) matching `Glide::step`.
    glide_rem: f64,
    preamp_linear: f64,
    bands: [Band; 10],
    /// Prefix of `bands` strictly below Nyquist (`g > 0.0`). Every usable band stays warm while
    /// the filter is active so bringing a 0 dB band up has no cold-start transient.
    usable_len: usize,
    gliding: bool,
    bypassed: bool,
    until_sweep: usize,
}

impl EqFilter {
    /// A bypassed filter.
    pub fn new(rate: u32) -> Self {
        let bands = EQ_BANDS_HZ.map(|freq| Band::new(rate, freq));
        let usable_len = bands.iter().take_while(|b| b.g > 0.0).count();
        let speed = smoothing(f64::from(rate), GLIDE_SECS);
        Self {
            rate,
            speed,
            preamp_rise_speed: smoothing(f64::from(rate), PREAMP_RISE_SECS),
            preamp_speed: speed,
            preamp_db: Glide::at(0.0),
            preamp_dip_db: 0.0,
            glide_rem: 0.0,
            preamp_linear: 1.0,
            bands,
            usable_len,
            gliding: false,
            bypassed: true,
            until_sweep: SWEEP_BLOCK,
        }
    }

    /// A filter that has these settings from the first frame on.
    pub fn with_settings(rate: u32, eq: Option<&Equalizer>) -> Self {
        let mut filter = Self::new(rate);
        filter.set(eq);
        filter.preamp_db.now = filter.preamp_db.target;
        filter.preamp_dip_db = 0.0;
        filter.glide_rem = 0.0;
        filter.preamp_linear = db_to_linear(filter.preamp_db.now);
        for band in &mut filter.bands[..filter.usable_len] {
            band.gain_db.now = band.gain_db.target;
            band.tune();
        }
        filter.gliding = false;
        filter.bypassed = filter.is_settled_flat();
        filter
    }

    #[inline(always)]
    fn current_preamp_db(&self) -> f64 {
        self.preamp_db.now + 4.0 * self.glide_rem * (1.0 - self.glide_rem) * self.preamp_dip_db
    }

    /// Moves to new settings without a click. None, or a flat equalizer, moves to an exact
    /// bypass.
    pub fn set(&mut self, eq: Option<&Equalizer>) {
        let eq = eq.copied().unwrap_or_default();
        let target_preamp = if eq.auto_preamp {
            f64::from(lyra_core::auto_preamp_db_for_rate(&eq.bands_db, self.rate))
        } else {
            db(eq.preamp_db)
        };
        let mut target_bands = [0.0f32; 10];
        let mut unchanged = target_preamp == self.preamp_db.target;
        for (i, (&band, &raw)) in self.bands.iter().zip(&eq.bands_db).enumerate() {
            let target = if band.g > 0.0 { db(raw) } else { 0.0 };
            target_bands[i] = target as f32;
            unchanged &= target == band.gain_db.target;
        }
        // Switching auto -> manual at the same inherited target gain is a no-op for the DSP;
        // keep any in-progress headroom glide running undisturbed.
        if unchanged {
            return;
        }

        if self.bypassed {
            for band in &mut self.bands[..self.usable_len] {
                band.state = [[0.0; MAX_CHANNELS]; 2];
            }
        }

        // Fold any active transient dip into `preamp_db.now` so interrupted glides stay continuous.
        let start_preamp = self.current_preamp_db();
        self.preamp_db.now = start_preamp;
        self.preamp_dip_db = 0.0;
        let start_bands = self.bands.map(|b| b.gain_db.now as f32);

        self.preamp_db.target = target_preamp;
        for (band, &target) in self.bands[..self.usable_len].iter_mut().zip(&target_bands) {
            band.set_target(f64::from(target));
        }

        let needs_glide = !self.preamp_db.settled()
            || self.bands[..self.usable_len]
                .iter()
                .any(|b| !b.gain_db.settled());
        let target_needed = f64::from(lyra_core::auto_preamp_db_for_rate(&target_bands, self.rate));
        let headroom_safe = eq.auto_preamp || target_preamp <= target_needed + 1e-6;
        if needs_glide && headroom_safe {
            let rising = target_preamp > start_preamp;
            self.preamp_speed = if rising {
                self.preamp_rise_speed
            } else {
                self.speed
            };
            let preamp_tau = if rising { PREAMP_RISE_SECS } else { GLIDE_SECS };
            let start_needed =
                f64::from(lyra_core::auto_preamp_db_for_rate(&start_bands, self.rate));
            let start_excess = (start_preamp - start_needed).max(0.0);
            let mut dip_db = 0.0f64;
            for alpha in [0.25_f64, 0.5, 0.75] {
                let mut mid = [0.0f32; 10];
                for ((m, &s), &t) in mid.iter_mut().zip(&start_bands).zip(&target_bands) {
                    *m = ((1.0 - alpha) * f64::from(s) + alpha * f64::from(t)) as f32;
                }
                let needed = f64::from(lyra_core::auto_preamp_db_for_rate(&mid, self.rate));
                let elapsed = -GLIDE_SECS * (1.0 - alpha).ln();
                let preamp_alpha = 1.0 - (-elapsed / preamp_tau).exp();
                let interp = (1.0 - preamp_alpha) * start_preamp + preamp_alpha * target_preamp;
                let allowed_excess = start_excess * (1.0 - alpha);
                let shortfall = (needed + allowed_excess) - interp;
                if shortfall < 0.0 {
                    dip_db = dip_db.min(shortfall / (4.0 * alpha * (1.0 - alpha)));
                }
            }
            self.preamp_dip_db = dip_db;
            self.glide_rem = 1.0;
        } else {
            self.preamp_speed = self.speed;
            self.glide_rem = 0.0;
        }
        self.gliding = needs_glide;
        self.bypassed = !needs_glide && self.is_settled_flat();
        self.preamp_linear = db_to_linear(self.current_preamp_db());
    }

    fn is_settled_flat(&self) -> bool {
        self.preamp_db.now == 0.0
            && self.preamp_db.target == 0.0
            && self.bands[..self.usable_len].iter().all(Band::is_identity)
    }

    /// True when frames go straight past the filter.
    pub fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    #[inline(always)]
    fn process_frame(&mut self, frame: &mut [f64]) -> bool {
        if self.gliding {
            self.glide();
            if self.bypassed {
                return false;
            }
        }
        // Apply preamp after the linear f64 band cascade so a dropping automatic preamp
        // attenuates stored bass-filter resonator energy immediately instead of letting
        // earlier higher-preamp samples ring out at the new higher band gain.
        for band in &mut self.bands[..self.usable_len] {
            band.step(frame);
        }
        for x in frame {
            *x *= self.preamp_linear;
        }
        self.until_sweep -= 1;
        if self.until_sweep == 0 {
            self.sweep();
        }
        true
    }

    #[inline(always)]
    fn process_i32_frames(&mut self, samples: &mut [i32], channels: usize) {
        for slot in samples.chunks_exact_mut(channels) {
            let mut frame = [0.0; MAX_CHANNELS];
            for (x, &s) in frame[..channels].iter_mut().zip(slot.iter()) {
                *x = f64::from(s);
            }
            if !self.process_frame(&mut frame[..channels]) {
                break;
            }
            for (s, x) in slot.iter_mut().zip(frame) {
                *s = round_i32(x);
            }
        }
    }

    #[inline(always)]
    fn process_byte_frames(&mut self, bytes: &mut [u8], channels: usize) {
        let stride = channels * size_of::<i32>();
        for slot in bytes.chunks_exact_mut(stride) {
            let mut frame = [0.0; MAX_CHANNELS];
            for (x, b) in frame[..channels].iter_mut().zip(slot.as_chunks::<4>().0) {
                *x = f64::from(i32::from_le_bytes(*b));
            }
            if !self.process_frame(&mut frame[..channels]) {
                break;
            }
            for (b, x) in slot.as_chunks_mut::<4>().0.iter_mut().zip(frame) {
                *b = round_i32(x).to_le_bytes();
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn glide(&mut self) {
        self.preamp_db.step(self.preamp_speed);
        self.glide_rem *= 1.0 - self.speed;
        if self.glide_rem <= 1e-6 {
            self.glide_rem = 0.0;
        }
        let mut settled =
            self.preamp_db.settled() && (self.preamp_dip_db == 0.0 || self.glide_rem == 0.0);
        for band in &mut self.bands[..self.usable_len] {
            if !band.gain_db.settled() {
                band.gain_db.step(self.speed);
                band.tune();
                settled &= band.gain_db.settled();
            }
        }
        if settled {
            self.glide_rem = 0.0;
            self.preamp_dip_db = 0.0;
            self.gliding = false;
            self.bypassed = self.is_settled_flat();
        }
        self.preamp_linear = db_to_linear(self.current_preamp_db());
    }

    #[cold]
    #[inline(never)]
    fn sweep(&mut self) {
        self.until_sweep = SWEEP_BLOCK;
        for state in self
            .bands
            .iter_mut()
            .flat_map(|b| b.state.as_flattened_mut())
        {
            if state.abs() < TINY {
                *state = 0.0;
            }
        }
    }

    /// Filters interleaved stereo full-scale i32 samples in place.
    pub fn process(&mut self, samples: &mut [i32]) {
        self.process_channels(samples, 2);
    }

    /// Filters interleaved full-scale i32 samples with `channels` (1..=8) per frame in place.
    /// A bypassed filter does not touch them.
    pub fn process_channels(&mut self, samples: &mut [i32], channels: usize) {
        if channels == 0 || channels > MAX_CHANNELS || self.is_bypassed() {
            return;
        }
        if channels == 2 {
            self.process_i32_frames(samples, 2);
        } else {
            self.process_i32_frames(samples, channels);
        }
    }

    /// Filters interleaved little-endian full-scale i32 PCM bytes with `channels` (1..=8) per
    /// frame in place. A bypassed filter does not touch them.
    pub(crate) fn process_le_bytes(&mut self, bytes: &mut [u8], channels: usize) {
        if channels == 0 || channels > MAX_CHANNELS || self.is_bypassed() {
            return;
        }
        if channels == 2 {
            self.process_byte_frames(bytes, 2);
        } else {
            self.process_byte_frames(bytes, channels);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_core::EqualizerPreset;

    const FULL_SCALE: f64 = 2_147_483_648.0;

    fn preset(preset: EqualizerPreset, auto_preamp: bool) -> Equalizer {
        Equalizer {
            preamp_db: 0.0,
            auto_preamp,
            bands_db: preset.bands(),
        }
    }

    /// Plays `source` in 1024-frame blocks, as the output does. `before` runs ahead of each block.
    fn stream(
        filter: &mut EqFilter,
        source: &[i32],
        channels: usize,
        mut before: impl FnMut(usize, &mut EqFilter),
    ) -> Vec<i32> {
        let mut out = source.to_vec();
        let block = 1024 * channels;
        for (idx, chunk) in out.chunks_mut(block).enumerate() {
            before(idx * 1024, filter);
            filter.process_channels(chunk, channels);
        }
        out
    }

    fn tone(rate: u32, freq: f64, amplitude: f64, frames: usize, channels: usize) -> Vec<i32> {
        (0..frames)
            .flat_map(|i| {
                let phase = 2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate);
                let s = round_i32(phase.sin() * amplitude * FULL_SCALE);
                std::iter::repeat_n(s, channels)
            })
            .collect()
    }

    #[test]
    fn switching_presets_live_makes_no_clicks() {
        // A click bends the waveform. The second difference of a 60 Hz tone is tiny, so any
        // bend stands out: applying presets at once measures above 0.4 times the amplitude.
        for (rate, channels) in [(44_100, 2), (48_000, 6), (96_000, 8)] {
            for (amplitude, auto_preamp) in [(0.1, false), (0.1, true), (1.0, true)] {
                let source = tone(rate, 60.0, amplitude, rate as usize * 3 / 2, channels);
                let mut filter = EqFilter::new(rate);
                let mut next = 0;
                let out = stream(&mut filter, &source, channels, |frame, filter| {
                    // Often enough to interrupt glides half way.
                    if frame % 3072 == 0 {
                        next += 1;
                        let to = EqualizerPreset::ALL[next * 5 % 13];
                        filter.set((next % 4 != 0).then_some(&preset(to, auto_preamp)));
                    }
                });
                let left: Vec<f64> = out
                    .chunks_exact(channels)
                    .map(|frame| {
                        assert!(frame.iter().all(|&s| s == frame[0]));
                        f64::from(frame[0]) / FULL_SCALE
                    })
                    .collect();
                let bend = left
                    .windows(3)
                    .fold(0.0f64, |m, w| m.max((w[2] - 2.0 * w[1] + w[0]).abs()));
                assert!(
                    bend < 0.005 * amplitude,
                    "{rate} Hz {amplitude} auto={auto_preamp}: {bend}"
                );
                assert!(left.iter().all(|x| x.abs() <= 1.0));
            }
        }
    }

    #[test]
    fn a_small_change_to_the_curve_keeps_a_loud_song_loud() {
        let rate = 48_000;
        for gain in [-1.0, 0.5, 1.0] {
            let mut eq = Equalizer::default();
            eq.bands_db[8] = gain;
            let mut filter = EqFilter::with_settings(rate, Some(&eq));
            let mut samples = tone(rate, 100.0, 1.0, rate as usize, 2);
            filter.process(&mut samples);
            let half = samples.len() / 2;
            let peak = samples[half..].iter().map(|s| s.unsigned_abs()).max();
            let peak = f64::from(peak.unwrap()) / FULL_SCALE;
            assert!(peak > 0.999, "{gain} dB at 8 kHz: {peak}");
        }
    }

    #[test]
    fn automatic_preamp_brings_the_top_of_the_curve_to_full_scale() {
        const IMPULSE: i32 = 1 << 28;
        let mut curves: Vec<[f32; 10]> = EqualizerPreset::ALL.map(EqualizerPreset::bands).to_vec();
        curves.push([6.0; 10]);
        curves.push([12.0; 10]);
        curves.push([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -12.0, 12.0, -12.0]);
        curves.push([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, -12.0]);
        curves.push([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, -12.0, 12.0, -12.0]);
        for bands_db in curves {
            let eq = Equalizer {
                auto_preamp: true,
                bands_db,
                ..Equalizer::default()
            };
            for rate in [
                8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400,
                192_000, 384_000,
            ] {
                let mut answer = vec![0; (rate as usize / 5).max(1600)];
                answer[0] = IMPULSE;
                EqFilter::with_settings(rate, Some(&eq)).process_channels(&mut answer, 1);
                let gain = |freq: f64| {
                    let step = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
                    let (re, im) =
                        answer
                            .iter()
                            .enumerate()
                            .fold((0.0, 0.0), |(re, im), (i, &s)| {
                                let (sin, cos) = (step * i as f64).sin_cos();
                                (re + f64::from(s) * cos, im + f64::from(s) * sin)
                            });
                    f64::hypot(re, im) / f64::from(IMPULSE)
                };
                let nyquist = f64::from(rate) / 2.0;
                let max_freq = (nyquist * 0.99).min(20_000.0);
                let mut top = 0.0f64;
                for step in 0..80 {
                    let freq = 20.0 * (max_freq / 20.0).powf(f64::from(step) / 79.0);
                    top = top.max(gain(freq));
                }
                for &centre in &EQ_BANDS_HZ {
                    if centre * 2.0 < f64::from(rate) {
                        top = top.max(gain(centre));
                    }
                }
                let has_active_boost = EQ_BANDS_HZ
                    .iter()
                    .zip(bands_db)
                    .any(|(&centre, g)| centre * 2.0 < f64::from(rate) && g > 0.0);
                assert!(
                    top <= 1.0005,
                    "{bands_db:?} @ {rate} Hz exceeded unity: {top}"
                );
                if has_active_boost {
                    assert!(
                        top >= 0.97,
                        "{bands_db:?} @ {rate} Hz over-attenuated: {top}"
                    );
                }
            }
        }
    }

    #[test]
    fn automatic_preamp_bypasses_when_only_above_nyquist_bands_are_boosted() {
        let mut eq = Equalizer {
            auto_preamp: true,
            ..Equalizer::default()
        };
        eq.bands_db[9] = 12.0; // 16 kHz is at Nyquist for 32 kHz and above for 8 kHz
        for rate in [8_000, 16_000, 32_000] {
            let filter = EqFilter::with_settings(rate, Some(&eq));
            assert!(filter.is_bypassed(), "{rate} Hz should bypass");
        }
    }

    #[test]
    fn live_automatic_preamp_transitions_stay_within_full_scale() {
        let rate = 48_000;
        let single_boost = Equalizer {
            auto_preamp: true,
            bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };
        let all_boost = Equalizer {
            auto_preamp: true,
            bands_db: [12.0; 10],
            ..Equalizer::default()
        };
        let cut_beside_boost = Equalizer {
            auto_preamp: true,
            bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, -12.0],
            ..Equalizer::default()
        };
        let boost_alone = Equalizer {
            auto_preamp: true,
            bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 0.0],
            ..Equalizer::default()
        };
        let bass_64 = Equalizer {
            auto_preamp: true,
            bands_db: [0.0, 12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };
        let bass_32_with_64_cut = Equalizer {
            auto_preamp: true,
            bands_db: [12.0, -12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };
        let bass_32_alone = Equalizer {
            auto_preamp: true,
            bands_db: [12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };

        let bass_32_plus_6 = Equalizer {
            auto_preamp: true,
            bands_db: [6.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };
        let bass_32_plus_3 = Equalizer {
            auto_preamp: true,
            bands_db: [3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };
        let bass_32_and_64 = Equalizer {
            auto_preamp: true,
            bands_db: [12.0, 12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };

        // Switch live from flat -> boost, boost -> flat, partial bass reductions, neighboring
        // boosts, and releasing a cut beside a boost, including low bass bands whose resonator
        // time constant rivals the glide duration. Run at 0.999 full scale so any overshoot above
        // unity shows up as rail hits.
        let cases: [(&str, f64, Option<Equalizer>, Option<Equalizer>); 13] = [
            ("flat to 1k +12", 1000.0, None, Some(single_boost)),
            ("flat to all +12", 1000.0, None, Some(all_boost)),
            ("all +12 to flat @ 1k", 1000.0, Some(all_boost), None),
            ("all +12 to flat @ 125 Hz", 125.0, Some(all_boost), None),
            (
                "release 16k cut beside 8k +12",
                8000.0,
                Some(cut_beside_boost),
                Some(boost_alone),
            ),
            ("flat to 62.5 Hz +12", 62.5, None, Some(bass_64)),
            ("62.5 Hz +12 to flat", 62.5, Some(bass_64), None),
            ("flat to 31.25 Hz +12", 31.25, None, Some(bass_32_alone)),
            ("31.25 Hz +12 to flat", 31.25, Some(bass_32_alone), None),
            (
                "partial bass reduction +12 to +6",
                31.25,
                Some(bass_32_alone),
                Some(bass_32_plus_6),
            ),
            (
                "partial bass reduction +12 to +3",
                31.25,
                Some(bass_32_alone),
                Some(bass_32_plus_3),
            ),
            (
                "add neighboring 62.5 Hz +12 beside 31.25 Hz +12",
                31.25,
                Some(bass_32_alone),
                Some(bass_32_and_64),
            ),
            (
                "release 62.5 Hz cut beside 31.25 Hz +12",
                31.25,
                Some(bass_32_with_64_cut),
                Some(bass_32_alone),
            ),
        ];
        for (name, freq, from, to) in cases {
            let source = tone(rate, freq, 0.999, rate as usize, 2);
            let mut filter = EqFilter::with_settings(rate, from.as_ref());
            let switch_at = 4096;
            let out = stream(&mut filter, &source, 2, |frame, filter| {
                if frame == switch_at {
                    filter.set(to.as_ref());
                }
            });
            // No sample should clip at i32 rails during the transition.
            let clipped = out[switch_at * 2..]
                .iter()
                .filter(|&&s| s == i32::MAX || s == i32::MIN)
                .count();
            assert_eq!(clipped, 0, "{name}: {clipped} clipped samples during glide");
            // Steady-state RMS 450..650 ms after the switch matches a freshly settled filter.
            let mut reference = source.clone();
            EqFilter::with_settings(rate, to.as_ref()).process(&mut reference);
            let start = (switch_at + rate as usize * 9 / 20) * 2;
            let end = (switch_at + rate as usize * 13 / 20) * 2;
            let rms = |buf: &[i32]| {
                let s: f64 = buf
                    .iter()
                    .step_by(2)
                    .map(|&x| (f64::from(x) / FULL_SCALE).powi(2))
                    .sum();
                (s / (buf.len() / 2) as f64).sqrt()
            };
            let diff_db = 20.0 * (rms(&out[start..end]) / rms(&reference[start..end])).log10();
            assert!(
                diff_db.abs() < 0.05,
                "{name}: post-transition level drifted by {diff_db:+.2} dB"
            );
        }

        // Switching from automatic preamp to manual takeover at the inherited gain (or lower)
        // mid-glide must preserve headroom compensation without clipping.
        for manual_preamp in [-3.0f32, -3.5] {
            let source = tone(rate, 31.25, 0.999, rate as usize, 2);
            let mut filter = EqFilter::with_settings(rate, Some(&bass_32_alone));
            let manual_takeover = Equalizer {
                preamp_db: manual_preamp,
                auto_preamp: false,
                bands_db: bass_32_plus_3.bands_db,
            };
            let mut out = source.clone();
            let switch_at = 4096;
            let takeover_at = switch_at + 960;
            filter.process_channels(&mut out[..switch_at * 2], 2);
            filter.set(Some(&bass_32_plus_3));
            filter.process_channels(&mut out[switch_at * 2..takeover_at * 2], 2);
            filter.set(Some(&manual_takeover));
            filter.process_channels(&mut out[takeover_at * 2..], 2);
            let clipped = out[switch_at * 2..]
                .iter()
                .filter(|&&s| s == i32::MAX || s == i32::MIN)
                .count();
            assert_eq!(
                clipped, 0,
                "manual takeover at {manual_preamp} dB mid-glide clipped {clipped} samples"
            );
        }
    }

    #[test]
    fn manual_overdrive_clamps_without_limiting_subsequent_audio() {
        let rate = 48_000;
        let manual = Equalizer {
            preamp_db: 12.0,
            auto_preamp: false,
            bands_db: [0.0; 10],
        };
        let mut filter = EqFilter::with_settings(rate, Some(&manual));
        // Full-scale burst followed immediately by a quiet tone: no limiter holds the quiet
        // section down after the burst.
        let mut samples = [i32::MAX, i32::MIN].repeat(512);
        let quiet_in = 100_000i32;
        samples.extend([quiet_in, -quiet_in].repeat(512));
        filter.process(&mut samples);
        assert_eq!(samples[0], i32::MAX);
        assert_eq!(samples[1], i32::MIN);
        let expected_quiet = round_i32(f64::from(quiet_in) * db_to_linear(12.0));
        assert!(
            (samples[1024] - expected_quiet).abs() <= 2,
            "got {}, expected {expected_quiet}",
            samples[1024]
        );
    }

    #[test]
    fn channels_share_one_gain_so_the_image_stays_put() {
        for channels in [2usize, 6, 8] {
            let level = |c: usize| 1.0 / (c + 1) as f64;
            let mono = tone(48_000, 62.5, 1.0, 48_000, 1);
            let source: Vec<i32> = mono
                .iter()
                .flat_map(|&s| (0..channels).map(move |c| round_i32(f64::from(s) * level(c))))
                .collect();
            let mut filter =
                EqFilter::with_settings(48_000, Some(&preset(EqualizerPreset::Dance, true)));
            let out = stream(&mut filter, &source, channels, |_, _| {});
            for frame in out.chunks_exact(channels) {
                for (c, &s) in frame.iter().enumerate() {
                    let want = f64::from(frame[0]) * level(c);
                    assert!(
                        (f64::from(s) - want).abs() <= 8.0,
                        "channel {c}: {s} {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn long_silence_leaves_no_denormals_behind() {
        let rate = 44_100;
        let all = Equalizer {
            preamp_db: 0.0,
            auto_preamp: false,
            bands_db: [
                12.0, -12.0, 12.0, -12.0, 12.0, -12.0, 12.0, -12.0, 12.0, -12.0,
            ],
        };
        let mut filter = EqFilter::with_settings(rate, Some(&all));
        let mut source = tone(rate, 440.0, 1.0, rate as usize / 10, 2);
        source.resize(source.len() + rate as usize * 2 * 3, 0);
        stream(&mut filter, &source, 2, |_, filter| {
            let states = filter.bands.iter().flat_map(|b| b.state.as_flattened());
            assert!(states.into_iter().all(|s| *s == 0.0 || s.is_normal()));
        });
        let mut states = filter.bands.iter().flat_map(|b| b.state.as_flattened());
        assert!(states.all(|&s| s == 0.0));
    }

    #[test]
    fn settings_from_the_start_apply_to_the_first_frame() {
        let quieter = Equalizer {
            preamp_db: -6.020_6,
            ..Equalizer::default()
        };
        let mut filter = EqFilter::with_settings(48_000, Some(&quieter));
        let mut samples = [1 << 30; 200];
        filter.process(&mut samples);
        assert!(samples.iter().all(|s| (s - (1 << 29)).abs() < 1000));
    }
}
