//! Ten-band graphic equalizer: peaking filters on f64 and an automatic or manual preamp.
//!
//! Neighbouring boosts add up, so a preset lifts parts of the spectrum by more than its highest
//! slider (Dance: +7 dB on the slider, +8.7 dB at 63 Hz), and most masters already peak at full
//! scale. The automatic preamp ([`lyra_core::EqualizerSettings::preamp_db`]) makes room for that,
//! so the dynamics of the music stay as they are without limiting. Turning it off lets the
//! listener set the preamp by hand.

use lyra_core::{Biquad, EQ_BAND_Q, EQ_BANDS_HZ, EQ_PARAM_MAX_FILTERS, EqualizerMode, ParamEq};

/// Gains are clamped to ±24 dB; non-finite values count as 0 dB.
const MAX_DB: f32 = 24.0;
/// Maximum interleaved channels processed by one equalizer instance (up to 7.1).
const MAX_CHANNELS: usize = 8;
/// Frames between denormal sweeps.
const SWEEP_BLOCK: usize = 64;
/// Time constant of band glides and manual preamp moves.
const GLIDE_SECS: f64 = 0.020;
/// Linear crossfade time when parametric filter parameters change.
const PARAM_GLIDE_SECS: f64 = 0.050;
/// Faster downward preamp time for parametric headroom tightening, so the preamp is down
/// before a newly faded-in boost reaches full level.
const PARAM_PREAMP_DOWN_SECS: f64 = 0.006;
/// Faster downward time constant when headroom tightens, staying ahead of rising boosts and
/// released cuts.
const PREAMP_DOWN_SECS: f64 = 0.012;
/// Per-stage time constant of the two-pole upward headroom smoother, giving zero initial slope
/// so cuts beside boosts take hold and low-frequency resonators ring down before preamp rises.
const PREAMP_UP_SECS: f64 = 0.030;
/// Silent 0 dB filter-state warm-up when waking bands from exact bypass so cuts start without a
/// cold-state transient.
const WARMUP_SECS: f64 = 0.035;
/// Glides this close to their target in dB land on it.
const SETTLED_DB: f64 = 1e-6;
/// Remaining band travel small enough to release a held preamp goal. The automatic preamp steps
/// in 0.1 dB, while the upward preamp smoother decays more slowly than this residual band error,
/// so the held attenuation still covers the tiny remainder and the transition settles promptly.
const PREAMP_RELEASE_DB: f64 = 1e-3;
/// Filter states below this are inaudible. Zeroing them keeps silence from decaying into
/// denormals, which are slow to compute with.
const TINY: f64 = 1e-20;
/// Longest parametric filter cascade.
const MAX_PARAM_FILTERS: usize = EQ_PARAM_MAX_FILTERS;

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
    /// Parametric curve. When non-empty it replaces the 10-band curve.
    pub parametric: ParamEq,
}

impl Equalizer {
    /// True when the active curve and preamp leave samples untouched.
    pub fn is_flat(&self) -> bool {
        let curve_flat = if self.parametric.is_empty() {
            self.bands_db.iter().all(|&g| db(g) == 0.0)
        } else {
            self.parametric.is_flat()
        };
        (self.auto_preamp || db(self.preamp_db) == 0.0) && curve_flat
    }

    /// The active editor mode, matching the player's mapping of [`EqualizerSettings`].
    pub fn mode(&self) -> EqualizerMode {
        if self.parametric.is_empty() {
            EqualizerMode::Graphic
        } else {
            EqualizerMode::Parametric
        }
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

    fn near(&self, tolerance: f64) -> bool {
        (self.target - self.now).abs() <= tolerance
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

/// A filter cascade prepared for one stream rate on a control thread.
///
/// Coefficient and automatic-preamp preparation (trigonometric functions, powf and the curve
/// search) happens here, never while samples are being rendered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PreparedEqualizer {
    eq: Equalizer,
    param_mode: bool,
    param: [Option<Biquad>; MAX_PARAM_FILTERS],
    target_preamp_db: f64,
    auto_preamp_db: f64,
}

impl PreparedEqualizer {
    fn flat() -> Self {
        Self {
            eq: Equalizer::default(),
            param_mode: false,
            param: [None; MAX_PARAM_FILTERS],
            target_preamp_db: 0.0,
            auto_preamp_db: 0.0,
        }
    }

    /// Prepares an equalizer for `rate` Hz. `None` is an exact flat bypass.
    pub(crate) fn prepare(rate: u32, eq: Option<&Equalizer>) -> Self {
        let Some(eq) = eq else {
            return Self::flat();
        };
        let eq = *eq;
        let param_mode = !eq.parametric.is_empty();
        let mut param = [None; MAX_PARAM_FILTERS];
        let auto_preamp_db = if param_mode {
            for (slot, filter) in param.iter_mut().zip(eq.parametric.as_slice()) {
                *slot = lyra_core::filter_biquad(*filter, rate);
            }
            lyra_core::parametric_auto_preamp_db_for_rate(&eq.parametric, rate)
        } else {
            lyra_core::auto_preamp_db_for_rate(&eq.bands_db, rate)
        };
        let target_preamp_db = if eq.auto_preamp {
            f64::from(auto_preamp_db)
        } else {
            db(eq.preamp_db)
        };
        Self {
            eq,
            param_mode,
            param,
            target_preamp_db,
            auto_preamp_db: f64::from(auto_preamp_db),
        }
    }

    fn param_is_identity(&self) -> bool {
        self.param.iter().all(Option::is_none)
    }
}

/// Fixed-capacity biquad cascade with per-channel state, kept entirely on the stack/struct.
#[derive(Clone, Copy, Debug)]
struct ParamChain {
    filters: [Option<Biquad>; MAX_PARAM_FILTERS],
    states: [[[f64; 2]; MAX_CHANNELS]; MAX_PARAM_FILTERS],
}

impl Default for ParamChain {
    fn default() -> Self {
        Self {
            filters: [None; MAX_PARAM_FILTERS],
            states: [[[0.0; 2]; MAX_CHANNELS]; MAX_PARAM_FILTERS],
        }
    }
}

impl ParamChain {
    fn from_prepared(prepared: &PreparedEqualizer) -> Self {
        Self {
            filters: prepared.param,
            ..Self::default()
        }
    }

    fn is_identity(&self) -> bool {
        self.filters.iter().all(Option::is_none)
    }

    fn filters(&self) -> &[Option<Biquad>; MAX_PARAM_FILTERS] {
        &self.filters
    }

    /// Keeps the running state of filters that did not change across a crossfade.
    fn copy_matching_states(&mut self, old: &Self) {
        let Self { filters, states } = self;
        for ((filter, state), (old_filter, old_state)) in filters
            .iter()
            .zip(states.iter_mut())
            .zip(old.filters.iter().zip(old.states.iter()))
        {
            if filter.is_some() && *filter == *old_filter {
                *state = *old_state;
            }
        }
    }

    #[inline(always)]
    fn process_frame(&mut self, frame: &mut [f64]) {
        let Self { filters, states } = self;
        for (index, slot) in filters.iter().enumerate() {
            let Some(filter) = *slot else {
                continue;
            };
            let filter_states = &mut states[index];
            for (channel, sample) in frame.iter_mut().enumerate() {
                let state = &mut filter_states[channel];
                let input = *sample;
                let out = filter.b0 * input + state[0];
                state[0] = filter.b1 * input - filter.a1 * out + state[1];
                state[1] = filter.b2 * input - filter.a2 * out;
                *sample = out;
            }
        }
    }

    fn sweep(&mut self) {
        for state in self.states.iter_mut().flatten().flatten() {
            if state.abs() < TINY {
                *state = 0.0;
            }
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
    preamp_down_speed: f64,
    param_down_speed: f64,
    preamp_up_speed: f64,
    preamp_speed: f64,
    preamp_two_pole: bool,
    preamp_lead: f64,
    preamp_db: Glide,
    /// Latest preamp target requested for the settled curve; held targets differ while curves
    /// still transition so attenuation is not released early.
    preamp_desired_db: f64,
    preamp_auto: bool,
    preamp_needed_db: f64,
    preamp_linear: f64,
    bands: [Band; 10],
    /// Prefix of `bands` strictly below Nyquist (`g > 0.0`). Every usable band stays warm while
    /// the filter is active so bringing a 0 dB band up has no cold-start transient.
    usable_len: usize,
    warmup: usize,
    gliding: bool,
    bypassed: bool,
    until_sweep: usize,
    /// Whether the 10-band curve is currently part of the signal path.
    graphic_on: bool,
    /// Current parametric cascade, and the one it is crossfading to.
    param: ParamChain,
    param_next: ParamChain,
    param_mix: f64,
    param_step: f64,
    param_on: bool,
    /// Latest target requested while a parametric crossfade is still running.
    pending_target: Option<PreparedEqualizer>,
}

impl EqFilter {
    /// A bypassed filter.
    pub fn new(rate: u32) -> Self {
        let bands = EQ_BANDS_HZ.map(|freq| Band::new(rate, freq));
        let usable_len = bands.iter().take_while(|b| b.g > 0.0).count();
        let rate_f = f64::from(rate);
        let speed = smoothing(rate_f, GLIDE_SECS);
        Self {
            rate,
            speed,
            preamp_down_speed: smoothing(rate_f, PREAMP_DOWN_SECS),
            param_down_speed: smoothing(rate_f, PARAM_PREAMP_DOWN_SECS),
            preamp_up_speed: smoothing(rate_f, PREAMP_UP_SECS),
            preamp_speed: speed,
            preamp_two_pole: false,
            preamp_lead: 0.0,
            preamp_db: Glide::at(0.0),
            preamp_desired_db: 0.0,
            preamp_auto: true,
            preamp_needed_db: 0.0,
            preamp_linear: 1.0,
            bands,
            usable_len,
            warmup: 0,
            gliding: false,
            bypassed: true,
            until_sweep: SWEEP_BLOCK,
            graphic_on: false,
            param: ParamChain::default(),
            param_next: ParamChain::default(),
            param_mix: 1.0,
            param_step: 1.0 / (f64::from(rate.max(1)) * PARAM_GLIDE_SECS),
            param_on: false,
            pending_target: None,
        }
    }

    /// A filter that has these settings from the first frame on.
    pub fn with_settings(rate: u32, eq: Option<&Equalizer>) -> Self {
        let mut filter = Self::new(rate);
        if let Some(eq) = eq {
            let prepared = PreparedEqualizer::prepare(rate, Some(eq));
            filter.snap_prepared(&prepared);
        }
        filter
    }

    fn snap_prepared(&mut self, prepared: &PreparedEqualizer) {
        self.preamp_db = Glide::at(prepared.target_preamp_db);
        self.preamp_lead = prepared.target_preamp_db;
        self.preamp_desired_db = prepared.target_preamp_db;
        self.preamp_auto = prepared.eq.auto_preamp;
        self.preamp_needed_db = prepared.auto_preamp_db;
        self.preamp_two_pole = false;
        self.preamp_linear = db_to_linear(prepared.target_preamp_db);
        self.warmup = 0;
        self.gliding = false;
        self.pending_target = None;
        self.param_next = ParamChain::default();
        self.param_mix = 1.0;
        if prepared.param_mode {
            self.param = ParamChain::from_prepared(prepared);
            self.param_on = !self.param.is_identity();
            self.graphic_on = false;
            for band in &mut self.bands {
                band.gain_db = Glide::at(0.0);
                band.state = [[0.0; MAX_CHANNELS]; 2];
                band.tune();
            }
            self.bypassed = self.is_settled_flat();
        } else {
            self.param = ParamChain::default();
            self.param_on = false;
            self.graphic_on = true;
            for (band, &raw) in self.bands.iter_mut().zip(&prepared.eq.bands_db) {
                let target = if band.g > 0.0 { db(raw) } else { 0.0 };
                band.set_target(target);
                band.gain_db = Glide::at(band.gain_db.target);
                band.tune();
            }
            self.bypassed = self.is_settled_flat();
            self.graphic_on = !self.bypassed;
        }
    }

    /// Moves to new settings without a click. None, or a flat equalizer, moves to an exact
    /// bypass.
    pub fn set(&mut self, eq: Option<&Equalizer>) {
        let prepared = PreparedEqualizer::prepare(self.rate, eq);
        self.apply_prepared(&prepared);
    }

    /// Applies a target prepared off the audio callback.
    pub(crate) fn set_prepared(&mut self, eq: Option<&PreparedEqualizer>) {
        let flat;
        let prepared = match eq {
            Some(prepared) => prepared,
            None => {
                flat = PreparedEqualizer::flat();
                &flat
            }
        };
        self.apply_prepared(prepared);
    }

    fn apply_prepared(&mut self, prepared: &PreparedEqualizer) {
        if prepared.param_mode {
            self.apply_param_target(prepared);
        } else {
            self.apply_graphic_target(prepared);
        }
    }

    fn target_bands(&self, raw_bands: &[f32; 10]) -> [f32; 10] {
        let mut target_bands = [0.0f32; 10];
        for (i, (&band, &raw)) in self.bands.iter().zip(raw_bands).enumerate() {
            let target = if band.g > 0.0 { db(raw) } else { 0.0 };
            target_bands[i] = target as f32;
        }
        target_bands
    }

    fn curves_gliding(&self) -> bool {
        self.pending_target.is_some()
            || (self.param_on && self.param_mix < 1.0)
            || (self.graphic_on
                && self.bands[..self.usable_len]
                    .iter()
                    .any(|b| !b.gain_db.settled()))
            || self.warmup > 0
    }

    fn curves_settled_for_preamp(&self) -> bool {
        self.pending_target.is_none()
            && !(self.param_on && self.param_mix < 1.0)
            && self.warmup == 0
            && (!self.graphic_on
                || self.bands[..self.usable_len]
                    .iter()
                    .all(|b| b.gain_db.near(PREAMP_RELEASE_DB)))
    }

    fn aim_preamp(&mut self, target_preamp: f64, auto_preamp: bool, target_needed: f64) {
        self.preamp_desired_db = target_preamp;
        self.preamp_auto = auto_preamp;
        self.preamp_needed_db = target_needed;
        let effective = if self.curves_gliding() && target_preamp > self.preamp_db.target {
            // Hold the stronger attenuation of an outgoing boost until every active chain and
            // queued target has finished transitioning.
            self.preamp_db.target
        } else {
            target_preamp
        };
        if effective != self.preamp_db.target {
            self.set_preamp_goal(effective, auto_preamp, target_needed);
        }
    }

    fn set_preamp_goal(&mut self, target_preamp: f64, auto_preamp: bool, target_needed: f64) {
        self.preamp_db.target = target_preamp;
        let headroom_safe = auto_preamp || target_preamp <= target_needed + 1e-6;
        self.preamp_two_pole = headroom_safe && target_preamp > self.preamp_db.now;
        self.preamp_lead = self.preamp_db.now;
        self.preamp_speed = if self.preamp_two_pole {
            self.preamp_up_speed
        } else if headroom_safe {
            if self.param_on {
                self.param_down_speed
            } else {
                self.preamp_down_speed
            }
        } else {
            self.speed
        };
    }

    fn graphic_bands_flat(&self) -> bool {
        self.bands[..self.usable_len].iter().all(Band::is_identity)
    }

    fn apply_graphic_target(&mut self, prepared: &PreparedEqualizer) {
        if self.param_on {
            if self.param_mix < 1.0 && !self.param_next.is_identity() {
                // Let the running parametric crossfade land before fading out.
                self.pending_target = Some(*prepared);
                self.aim_preamp(
                    prepared.target_preamp_db,
                    prepared.eq.auto_preamp,
                    prepared.auto_preamp_db,
                );
                self.gliding = true;
                self.bypassed = false;
                return;
            }
            // Fade the parametric cascade to dry first, then wake the 10-band curve.
            self.pending_target = Some(*prepared);
            if !self.param_next.is_identity() || self.param_mix >= 1.0 {
                self.param_next = ParamChain::default();
                self.param_mix = 0.0;
            }
            self.aim_preamp(
                prepared.target_preamp_db,
                prepared.eq.auto_preamp,
                prepared.auto_preamp_db,
            );
            self.gliding = true;
            self.bypassed = false;
            return;
        }

        let target_bands = self.target_bands(&prepared.eq.bands_db);
        let target_preamp = prepared.target_preamp_db;
        let mut unchanged = target_preamp == self.preamp_desired_db;
        for (&target_f32, band) in target_bands.iter().zip(&self.bands) {
            unchanged &= f64::from(target_f32) == band.gain_db.target;
        }
        // Switching auto -> manual at the same inherited target gain is a no-op for the DSP;
        // keep any in-progress headroom glide running undisturbed.
        if unchanged && self.pending_target.is_none() && self.param_mix >= 1.0 && !self.param_on {
            return;
        }

        if self.bypassed || !self.graphic_on {
            for band in &mut self.bands[..self.usable_len] {
                band.state = [[0.0; MAX_CHANNELS]; 2];
            }
            if target_bands[..self.usable_len].iter().any(|&g| g != 0.0) {
                self.warmup = (f64::from(self.rate) * WARMUP_SECS) as usize;
            }
        }
        self.param = ParamChain::default();
        self.param_next = ParamChain::default();
        self.param_mix = 1.0;
        self.param_on = false;
        self.pending_target = None;

        for (band, &target) in self.bands[..self.usable_len].iter_mut().zip(&target_bands) {
            band.set_target(f64::from(target));
        }
        self.graphic_on = true;
        self.aim_preamp(
            target_preamp,
            prepared.eq.auto_preamp,
            prepared.auto_preamp_db,
        );
        let needs_glide = !self.preamp_db.settled()
            || self.bands[..self.usable_len]
                .iter()
                .any(|b| !b.gain_db.settled());
        self.gliding = needs_glide;
        self.bypassed = !needs_glide && self.is_settled_flat();
        if self.bypassed {
            self.warmup = 0;
            self.graphic_on = false;
        }
    }

    fn apply_param_target(&mut self, prepared: &PreparedEqualizer) {
        let target_active = !prepared.param_is_identity();

        if self.param_on {
            if self.param_mix < 1.0 {
                // One crossfade at a time: aim the preamp now and start the latest target
                // once the current glide lands.
                self.pending_target = Some(*prepared);
                self.aim_preamp(
                    prepared.target_preamp_db,
                    prepared.eq.auto_preamp,
                    prepared.auto_preamp_db,
                );
                self.gliding = true;
                self.bypassed = false;
                return;
            }
            if !target_active {
                self.pending_target = Some(*prepared);
                self.param_next = ParamChain::default();
                self.param_mix = 0.0;
                self.aim_preamp(
                    prepared.target_preamp_db,
                    prepared.eq.auto_preamp,
                    prepared.auto_preamp_db,
                );
                self.gliding = true;
                self.bypassed = false;
                return;
            }
            if self.param.filters() == &prepared.param
                && self.preamp_desired_db == prepared.target_preamp_db
            {
                self.pending_target = None;
                return;
            }
            self.pending_target = None;
            let mut next = ParamChain::from_prepared(prepared);
            next.copy_matching_states(&self.param);
            self.param_next = next;
            self.param_mix = 0.0;
            self.aim_preamp(
                prepared.target_preamp_db,
                prepared.eq.auto_preamp,
                prepared.auto_preamp_db,
            );
            self.gliding = true;
            self.bypassed = false;
            return;
        }

        if target_active {
            self.pending_target = None;
            // If the 10-band curve is sounding, glide it to dry while the filters fade in.
            if self.graphic_on {
                for band in &mut self.bands[..self.usable_len] {
                    band.set_target(0.0);
                }
            }
            self.param = ParamChain::default();
            self.param_next = ParamChain::from_prepared(prepared);
            self.param_mix = 0.0;
            self.param_on = true;
            self.aim_preamp(
                prepared.target_preamp_db,
                prepared.eq.auto_preamp,
                prepared.auto_preamp_db,
            );
            self.gliding = true;
            self.bypassed = false;
            return;
        }

        // Parametric mode with no active filters (or a flat target): glide the graphic curve
        // out if it was still sounding, and settle toward bypass or preamp only.
        if self.graphic_on {
            for band in &mut self.bands[..self.usable_len] {
                band.set_target(0.0);
            }
        }
        self.param = ParamChain::default();
        self.param_next = ParamChain::default();
        self.param_mix = 1.0;
        self.param_on = false;
        self.pending_target = None;
        self.aim_preamp(
            prepared.target_preamp_db,
            prepared.eq.auto_preamp,
            prepared.auto_preamp_db,
        );
        let needs_glide = !self.preamp_db.settled()
            || (self.graphic_on
                && self.bands[..self.usable_len]
                    .iter()
                    .any(|b| !b.gain_db.settled()));
        self.gliding = needs_glide;
        self.bypassed = !needs_glide && self.is_settled_flat();
        if self.bypassed {
            self.warmup = 0;
            self.graphic_on = false;
        }
    }

    fn is_settled_flat(&self) -> bool {
        self.preamp_db.now == 0.0
            && self.preamp_db.target == 0.0
            && self.preamp_desired_db == 0.0
            && self.bands[..self.usable_len].iter().all(Band::is_identity)
            && !self.param_on
            && self.param.is_identity()
            && self.param_mix >= 1.0
            && self.pending_target.is_none()
    }

    /// True when frames go straight past the filter.
    pub fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    #[inline(always)]
    fn process_frame(&mut self, frame: &mut [f64]) -> bool {
        if self.warmup > 0 {
            self.warmup -= 1;
        } else if self.gliding {
            self.glide();
            if self.bypassed {
                return false;
            }
        }
        // Apply preamp after the linear f64 band/filter cascade so a dropping automatic preamp
        // attenuates stored bass-filter resonator energy immediately instead of letting
        // earlier higher-preamp samples ring out at the new higher band gain.
        if self.graphic_on {
            for band in &mut self.bands[..self.usable_len] {
                band.step(frame);
            }
        }
        if self.param_on {
            if self.param_mix >= 1.0 {
                self.param.process_frame(frame);
            } else {
                let len = frame.len();
                let mut input = [0.0; MAX_CHANNELS];
                input[..len].copy_from_slice(frame);
                let mut old = input;
                self.param.process_frame(&mut old[..len]);
                let mut new = input;
                self.param_next.process_frame(&mut new[..len]);
                let mix = self.param_mix;
                for (sample, (a, b)) in frame.iter_mut().zip(old.iter().zip(new.iter())) {
                    *sample = *a + (*b - *a) * mix;
                }
            }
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
        if self.preamp_two_pole {
            self.preamp_lead += (self.preamp_db.target - self.preamp_lead) * self.preamp_speed;
            if (self.preamp_db.target - self.preamp_lead).abs() <= SETTLED_DB {
                self.preamp_lead = self.preamp_db.target;
            }
            self.preamp_db.now += (self.preamp_lead - self.preamp_db.now) * self.preamp_speed;
            if self.preamp_lead == self.preamp_db.target
                && (self.preamp_db.target - self.preamp_db.now).abs() <= SETTLED_DB
            {
                self.preamp_db.now = self.preamp_db.target;
            }
        } else {
            self.preamp_db.step(self.preamp_speed);
            self.preamp_lead = self.preamp_db.now;
        }
        for band in &mut self.bands[..self.usable_len] {
            if !band.gain_db.settled() {
                band.gain_db.step(self.speed);
                band.tune();
            }
        }
        let mut param_finished = false;
        if self.param_on && self.param_mix < 1.0 {
            self.param_mix += self.param_step;
            if self.param_mix >= 1.0 {
                self.param_mix = 1.0;
                let next = self.param_next;
                self.param_next = ParamChain::default();
                if next.is_identity() {
                    self.param = ParamChain::default();
                    self.param_on = false;
                } else {
                    self.param = next;
                    self.param_on = true;
                }
                param_finished = true;
            }
        }
        self.preamp_linear = db_to_linear(self.preamp_db.now);
        if param_finished && let Some(target) = self.pending_target.take() {
            self.apply_prepared(&target);
            return;
        }
        if self.graphic_on && self.graphic_bands_flat() && self.param_on {
            self.graphic_on = false;
        }
        if self.curves_settled_for_preamp() && self.preamp_db.target != self.preamp_desired_db {
            self.set_preamp_goal(
                self.preamp_desired_db,
                self.preamp_auto,
                self.preamp_needed_db,
            );
        }
        let band_gliding = self.bands[..self.usable_len]
            .iter()
            .any(|b| !b.gain_db.settled());
        let param_gliding = self.param_on && self.param_mix < 1.0;
        let settled = self.preamp_db.settled()
            && !band_gliding
            && !param_gliding
            && self.pending_target.is_none();
        if settled {
            self.gliding = false;
            self.bypassed = self.is_settled_flat();
            if self.bypassed {
                self.warmup = 0;
                self.graphic_on = false;
            }
        }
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
        self.param.sweep();
        self.param_next.sweep();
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
    use lyra_core::{EqualizerPreset, ParamFilter, ParamFilterKind};

    const FULL_SCALE: f64 = 2_147_483_648.0;

    fn preset(preset: EqualizerPreset, auto_preamp: bool) -> Equalizer {
        Equalizer {
            preamp_db: 0.0,
            auto_preamp,
            bands_db: preset.bands(),
            parametric: Default::default(),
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
        let bass_32_cut_beside_64 = Equalizer {
            auto_preamp: true,
            bands_db: [-12.0, 12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };
        let bass_32_cut_only = Equalizer {
            auto_preamp: true,
            bands_db: [-12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..Equalizer::default()
        };

        // Switch live from flat -> boost, boost -> flat, partial bass reductions, neighboring
        // boosts, adding/releasing a cut beside a boost, and enabling a cut from bypass. Run at
        // 0.999 full scale so any overshoot above unity shows up as rail hits.
        let cases: [(&str, f64, Option<Equalizer>, Option<Equalizer>); 15] = [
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
                "add 31.25 Hz cut beside 62.5 Hz +12",
                62.5,
                Some(bass_64),
                Some(bass_32_cut_beside_64),
            ),
            (
                "enable 31.25 Hz cut from bypass @ 250 Hz",
                250.0,
                None,
                Some(bass_32_cut_only),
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

                parametric: Default::default(),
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

            parametric: Default::default(),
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

            parametric: Default::default(),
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
    fn param_eq(filters: &[ParamFilter], auto_preamp: bool) -> Equalizer {
        let mut parametric = ParamEq::default();
        for &filter in filters {
            assert!(parametric.push(filter));
        }
        Equalizer {
            preamp_db: 0.0,
            auto_preamp,
            bands_db: [0.0; 10],
            parametric,
        }
    }

    fn param_filter(kind: ParamFilterKind, frequency: f32, gain: f32, q: f32) -> ParamFilter {
        ParamFilter {
            enabled: true,
            kind,
            frequency,
            gain,
            q,
        }
    }

    fn rms_db(samples: &[i32]) -> f64 {
        let tail = &samples[samples.len() / 2..];
        let sum: f64 = tail
            .iter()
            .step_by(2)
            .map(|&s| (f64::from(s) / FULL_SCALE).powi(2))
            .sum();
        10.0 * (sum / (tail.len() / 2) as f64).max(1e-30).log10()
    }

    #[test]
    fn each_parametric_kind_shapes_the_spectrum() {
        let cases: [(ParamFilter, f32, f64, f64); 6] = [
            (
                param_filter(ParamFilterKind::Peak, 1_000.0, 6.0, 1.0),
                1_000.0,
                5.6,
                6.4,
            ),
            (
                param_filter(ParamFilterKind::LowShelf, 200.0, 6.0, 0.707),
                50.0,
                3.5,
                6.5,
            ),
            (
                param_filter(ParamFilterKind::HighShelf, 4_000.0, 6.0, 0.707),
                12_000.0,
                3.5,
                6.5,
            ),
            (
                param_filter(ParamFilterKind::LowPass, 1_000.0, 0.0, 0.707),
                8_000.0,
                -45.0,
                -25.0,
            ),
            (
                param_filter(ParamFilterKind::HighPass, 1_000.0, 0.0, 0.707),
                200.0,
                -40.0,
                -20.0,
            ),
            (
                param_filter(ParamFilterKind::Notch, 1_000.0, 0.0, 4.0),
                1_000.0,
                -1_000.0,
                -30.0,
            ),
        ];
        for (filter, probe, lowest, highest) in cases {
            for (rate, probe) in [(48_000, probe), (44_100, probe.min(12_000.0))] {
                let eq = param_eq(&[filter], false);
                let mut wet_filter = EqFilter::with_settings(rate, Some(&eq));
                let dry = tone(rate, f64::from(probe), 0.1, rate as usize, 2);
                let mut wet = dry.clone();
                wet_filter.process(&mut wet);
                let change = rms_db(&wet) - rms_db(&dry);
                assert!(
                    (lowest..=highest).contains(&change),
                    "{:?} at {probe} Hz / {rate}: {change} dB (expected {lowest}..={highest})",
                    filter.kind
                );
            }
        }
    }

    #[test]
    fn parametric_live_updates_are_click_free_and_settle_to_exact_flat() {
        let rate = 48_000;
        let amplitude = 0.2;
        let source = tone(rate, 100.0, amplitude, rate as usize * 3 / 2, 2);
        let curves = [
            param_eq(
                &[param_filter(ParamFilterKind::Peak, 100.0, 3.0, 1.0)],
                false,
            ),
            param_eq(
                &[param_filter(ParamFilterKind::Peak, 120.0, 6.0, 2.0)],
                false,
            ),
            param_eq(
                &[
                    param_filter(ParamFilterKind::LowShelf, 200.0, 4.0, 0.707),
                    param_filter(ParamFilterKind::Peak, 100.0, -3.0, 3.0),
                ],
                false,
            ),
            param_eq(
                &[
                    param_filter(ParamFilterKind::HighShelf, 3_000.0, 5.0, 0.707),
                    param_filter(ParamFilterKind::Peak, 100.0, 2.0, 1.0),
                    param_filter(ParamFilterKind::HighPass, 30.0, 0.0, 0.707),
                ],
                false,
            ),
            param_eq(
                &[param_filter(ParamFilterKind::Notch, 1_000.0, 0.0, 4.0)],
                false,
            ),
            Equalizer::default(),
        ];
        let prepared: Vec<Option<PreparedEqualizer>> = curves
            .iter()
            .map(|eq| {
                if eq.is_flat() {
                    None
                } else {
                    Some(PreparedEqualizer::prepare(rate, Some(eq)))
                }
            })
            .collect();
        let mut filter = EqFilter::new(rate);
        let mut next = 0usize;
        let out = stream(&mut filter, &source, 2, |frame, filter| {
            if frame % 1024 == 0 && next < prepared.len() {
                filter.set_prepared(prepared[next].as_ref());
                next += 1;
            }
        });
        let left: Vec<f64> = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| f64::from(frame[0]) / FULL_SCALE)
            .collect();
        let bend = left
            .windows(3)
            .fold(0.0f64, |max, w| max.max((w[2] - 2.0 * w[1] + w[0]).abs()));
        assert!(
            bend < 0.01 * amplitude,
            "parametric edit clicked: bend {bend}"
        );
        assert!(left.iter().all(|x| x.abs() <= 1.0));

        // After the last edit to flat, the filter settles into a bit-exact bypass.
        let mut silence = vec![0i32; rate as usize * 2];
        filter.process(&mut silence);
        assert!(filter.is_bypassed(), "flat parametric curve must bypass");
        let mut ramp: Vec<i32> = (0..4096)
            .map(|i: i64| ((i * 7_919_993) % (1 << 32) - (1 << 31)) as i32)
            .collect();
        ramp.extend([i32::MIN, i32::MAX, 0, -1]);
        let expected = ramp.clone();
        filter.process(&mut ramp);
        assert_eq!(ramp, expected);
    }

    #[test]
    fn parametric_flat_and_silent_filters_are_exact_bypasses() {
        let disabled = param_eq(
            &[
                ParamFilter {
                    enabled: false,
                    ..param_filter(ParamFilterKind::Peak, 1_000.0, 6.0, 1.0)
                },
                ParamFilter {
                    enabled: true,
                    ..param_filter(ParamFilterKind::Peak, 2_000.0, 0.0, 1.0)
                },
            ],
            false,
        );
        assert!(disabled.is_flat());
        let mut filter = EqFilter::with_settings(48_000, Some(&disabled));
        assert!(filter.is_bypassed());
        let mut ramp: Vec<i32> = (0..10_000)
            .map(|i: i64| ((i * 3_141_592) % (1 << 32) - (1 << 31)) as i32)
            .collect();
        let expected = ramp.clone();
        filter.process(&mut ramp);
        assert_eq!(ramp, expected);

        // A filter at or above Nyquist is inactive and bypasses too.
        let above = param_eq(
            &[param_filter(ParamFilterKind::Peak, 16_000.0, 9.0, 1.0)],
            false,
        );
        assert!(EqFilter::with_settings(16_000, Some(&above)).is_bypassed());
    }

    #[test]
    fn twenty_four_extreme_parametric_filters_stay_stable_for_all_channels() {
        let filters: Vec<ParamFilter> = (0..MAX_PARAM_FILTERS)
            .map(|index| {
                let kind = ParamFilterKind::ALL[index % ParamFilterKind::ALL.len()];
                param_filter(
                    kind,
                    25.0 * 1_000.0_f32.powf(index as f32 / (MAX_PARAM_FILTERS - 1) as f32),
                    if index % 2 == 0 { 18.0 } else { -18.0 },
                    if index % 3 == 0 { 0.3 } else { 8.0 },
                )
            })
            .collect();
        let eq = param_eq(&filters, true);
        for (rate, channels) in [(44_100, 2usize), (48_000, 6), (96_000, 8)] {
            let mut filter = EqFilter::with_settings(rate, Some(&eq));
            let source = tone(rate, 440.0, 0.5, rate as usize / 2, channels);
            let out = stream(&mut filter, &source, channels, |_, _| {});
            assert!(out.iter().any(|&sample| sample != 0));
            for frame in out.chunks_exact(channels) {
                assert!(frame.iter().all(|&sample| sample != i32::MIN));
            }
            for state in filter.param.states.iter().flatten().flatten() {
                assert!(state.is_finite(), "parametric state went non-finite");
            }
        }
    }

    #[test]
    fn parametric_preamp_only_starts_at_the_first_frame() {
        let eq = Equalizer {
            preamp_db: -6.020_6,
            auto_preamp: false,
            ..Equalizer::default()
        };
        let mut filter = EqFilter::with_settings(48_000, Some(&eq));
        assert!(!filter.is_bypassed());
        let mut samples = [1 << 30; 200];
        filter.process(&mut samples);
        assert!(samples.iter().all(|s| (s - (1 << 29)).abs() < 1000));

        // Same manual preamp routed through an explicitly parametric (preamp-only) curve.
        let eq = Equalizer {
            preamp_db: -6.020_6,
            auto_preamp: false,
            bands_db: [0.0; 10],
            parametric: {
                let mut curve = ParamEq::default();
                assert!(curve.push(ParamFilter {
                    enabled: false,
                    ..ParamFilter::default()
                }));
                curve
            },
        };
        let mut filter = EqFilter::with_settings(48_000, Some(&eq));
        let mut samples = [1 << 30; 200];
        filter.process(&mut samples);
        assert!(samples.iter().all(|s| (s - (1 << 29)).abs() < 1000));
    }

    #[test]
    fn switching_between_parametric_and_graphic_curves_is_click_free() {
        let rate = 48_000;
        let amplitude = 0.2;
        let source = tone(rate, 100.0, amplitude, rate as usize * 3 / 2, 2);
        let graphic = preset(EqualizerPreset::BassBooster, false);
        let parametric = param_eq(
            &[
                param_filter(ParamFilterKind::Peak, 100.0, 6.0, 1.0),
                param_filter(ParamFilterKind::LowShelf, 200.0, 4.0, 0.707),
            ],
            false,
        );
        let graphic_prepared = PreparedEqualizer::prepare(rate, Some(&graphic));
        let parametric_prepared = PreparedEqualizer::prepare(rate, Some(&parametric));
        let mut filter = EqFilter::with_settings(rate, None);
        let out = stream(&mut filter, &source, 2, |frame, filter| match frame {
            4_096 => filter.set_prepared(Some(&graphic_prepared)),
            12_288 => filter.set_prepared(Some(&parametric_prepared)),
            24_576 => filter.set_prepared(Some(&graphic_prepared)),
            36_864 => filter.set_prepared(None),
            _ => {}
        });
        let left: Vec<f64> = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| f64::from(frame[0]) / FULL_SCALE)
            .collect();
        let bend = left
            .windows(3)
            .fold(0.0f64, |max, w| max.max((w[2] - 2.0 * w[1] + w[0]).abs()));
        assert!(
            bend < 0.01 * amplitude,
            "graphic/parametric mode switch clicked: bend {bend}"
        );
        assert!(left.iter().all(|x| x.abs() <= 1.0));
    }

    fn peak(samples: &[i32]) -> f64 {
        samples
            .iter()
            .fold(0.0f64, |top, &s| top.max(f64::from(s).abs()))
            / FULL_SCALE
    }

    fn clipped(samples: &[i32]) -> usize {
        samples
            .iter()
            .filter(|&&s| s == i32::MAX || s == i32::MIN)
            .count()
    }

    #[test]
    fn queued_weaker_parametric_boost_keeps_headroom_until_first_fade_ends() {
        let rate = 48_000;
        let source = tone(rate, 1_000.0, 0.95, rate as usize / 2, 2);
        let strong = param_eq(
            &[param_filter(ParamFilterKind::Peak, 1_000.0, 12.0, 1.0)],
            true,
        );
        let weaker = param_eq(
            &[param_filter(ParamFilterKind::Peak, 1_000.0, 3.0, 1.0)],
            true,
        );
        let mut filter = EqFilter::new(rate);
        let mut out = source.clone();
        filter.set(Some(&strong));
        let switch_at = 512;
        filter.process_channels(&mut out[..switch_at * 2], 2);
        // The +12 dB target is still fading in; queue the +3 dB target now.
        filter.set(Some(&weaker));
        assert!(
            filter.preamp_db.target <= -12.0 + 1e-6,
            "queued +3 dB target released preamp to {} while +12 dB was active",
            filter.preamp_db.target
        );
        filter.process_channels(&mut out[switch_at * 2..], 2);
        assert_eq!(
            clipped(&out),
            0,
            "queued weaker boost clipped at peak {}",
            peak(&out)
        );
        // Once all crossfades settle the preamp is allowed to release to the +3 dB target.
        assert!(
            filter.preamp_db.target > -3.5 && filter.preamp_db.target < -2.5,
            "preamp never released to the final curve: {}",
            filter.preamp_db.target
        );
    }

    #[test]
    fn queued_graphic_and_flat_targets_preserve_active_parametric_headroom() {
        let rate = 48_000;
        let source = tone(rate, 1_000.0, 0.95, rate as usize / 2, 2);
        let strong = param_eq(
            &[param_filter(ParamFilterKind::Peak, 1_000.0, 12.0, 1.0)],
            true,
        );
        let mild_graphic = {
            let mut bands = [0.0f32; 10];
            bands[5] = 3.0;
            Equalizer {
                preamp_db: 0.0,
                auto_preamp: true,
                bands_db: bands,
                parametric: Default::default(),
            }
        };
        for (queued, name) in [
            (Some(mild_graphic), "+3 dB graphic"),
            (None, "flat"),
            (None, "flat-during-fade-in"),
        ] {
            let mut filter = EqFilter::new(rate);
            let mut out = source.clone();
            filter.set(Some(&strong));
            let switch_at = if name == "flat-during-fade-in" {
                512
            } else {
                1_600
            };
            filter.process_channels(&mut out[..switch_at * 2], 2);
            if name == "flat-during-fade-in" {
                // Strong crossfade still active; queue flat directly.
                filter.set_prepared(None);
            } else {
                filter.set(queued.as_ref());
            }
            assert!(
                filter.preamp_db.target <= -12.0 + 1e-6,
                "{name} released preamp to {} while +12 dB was still active",
                filter.preamp_db.target
            );
            filter.process_channels(&mut out[switch_at * 2..], 2);
            assert_eq!(clipped(&out), 0, "{name} clipped at peak {}", peak(&out));
        }
    }

    #[test]
    fn queued_weaker_graphic_boost_holds_preamp_until_band_glide_ends() {
        let rate = 48_000;
        let source = tone(rate, 1_000.0, 0.95, rate as usize / 2, 2);
        let strong = {
            let mut bands = [0.0f32; 10];
            bands[5] = 12.0;
            Equalizer {
                preamp_db: 0.0,
                auto_preamp: true,
                bands_db: bands,
                parametric: Default::default(),
            }
        };
        let weak = {
            let mut bands = [0.0f32; 10];
            bands[5] = 3.0;
            Equalizer {
                preamp_db: 0.0,
                auto_preamp: true,
                bands_db: bands,
                parametric: Default::default(),
            }
        };
        let mut filter = EqFilter::new(rate);
        let mut out = source.clone();
        filter.set(Some(&strong));
        let switch_at = 512;
        filter.process_channels(&mut out[..switch_at * 2], 2);
        filter.set(Some(&weak));
        assert!(
            filter.preamp_db.target <= -12.0 + 1e-6,
            "weaker graphic target released preamp to {} during band glide",
            filter.preamp_db.target
        );
        filter.process_channels(&mut out[switch_at * 2..], 2);
        assert_eq!(
            clipped(&out),
            0,
            "graphic glide clipped at peak {}",
            peak(&out)
        );
        assert!(
            filter.preamp_db.target > -3.5 && filter.preamp_db.target < -2.5,
            "graphic preamp never released: {}",
            filter.preamp_db.target
        );
    }
}
