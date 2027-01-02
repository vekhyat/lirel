//! Parametric equalizer filters, profile import/export, and shared biquad math.
//!
//! The stored curve has a fixed capacity so it stays allocation-free all the way to the audio
//! callback. Profiles come from Equalizer APO, AutoEq and Peace: `Preamp: -6 dB` and
//! `Filter 1: ON PK Fc 105 Hz Gain 5.5 dB Q 0.70` lines. Unsupported lines are counted and
//! skipped instead of rejecting the rest of a headphone profile.

use serde::{Serialize, Serializer};
use std::fmt;

use super::{EQ_PREAMP_FLOOR_DB, EQ_PREAMP_MAX_DB, preamp_for_peak_db};

/// Most parametric filters kept on one curve.
pub const EQ_PARAM_MAX_FILTERS: usize = 24;
/// Lowest editable filter frequency, in Hz.
pub const EQ_PARAM_FREQ_MIN: f32 = 20.0;
/// Highest editable filter frequency, in Hz.
pub const EQ_PARAM_FREQ_MAX: f32 = 20_000.0;
/// Largest boost or cut of one filter, in dB.
pub const EQ_PARAM_GAIN_MAX_DB: f32 = 24.0;
/// Narrowest and widest filter Q.
pub const EQ_PARAM_Q_MIN: f32 = 0.1;
pub const EQ_PARAM_Q_MAX: f32 = 20.0;
/// Largest profile accepted from a file or the clipboard.
pub const EQ_PROFILE_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EqualizerMode {
    #[default]
    Graphic,
    Parametric,
}

#[derive(Clone, Copy, Debug, Default, Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ParamFilterKind {
    #[default]
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    Notch,
}

impl ParamFilterKind {
    pub const ALL: [Self; 6] = [
        Self::Peak,
        Self::LowShelf,
        Self::HighShelf,
        Self::LowPass,
        Self::HighPass,
        Self::Notch,
    ];

    /// Whether this filter uses its gain field.
    pub fn has_gain(self) -> bool {
        matches!(self, Self::Peak | Self::LowShelf | Self::HighShelf)
    }

    /// Equalizer APO's short name for the filter.
    pub fn apo_name(self) -> &'static str {
        match self {
            Self::Peak => "PK",
            Self::LowShelf => "LSC",
            Self::HighShelf => "HSC",
            Self::LowPass => "LPQ",
            Self::HighPass => "HPQ",
            Self::Notch => "NO",
        }
    }
}

/// One editable parametric filter.
#[derive(Clone, Copy, Debug, serde::Deserialize, PartialEq)]
#[serde(default)]
pub struct ParamFilter {
    pub enabled: bool,
    pub kind: ParamFilterKind,
    pub frequency: f32,
    pub gain: f32,
    pub q: f32,
}

impl Default for ParamFilter {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: 0.0,
            q: 1.0,
        }
    }
}

impl Serialize for ParamFilter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ParamFilter", 5)?;
        state.serialize_field("enabled", &self.enabled)?;
        state.serialize_field("kind", &self.kind)?;
        state.serialize_field("frequency", &self.frequency)?;
        state.serialize_field("gain", &self.gain)?;
        state.serialize_field("q", &self.q)?;
        state.end()
    }
}

impl ParamFilter {
    /// Clamps every field into the editable range; non-finite values return to their defaults.
    pub fn sane(self) -> Self {
        let within = |value: f32, least: f32, most: f32, usual: f32| {
            if value.is_finite() {
                value.clamp(least, most)
            } else {
                usual
            }
        };
        let frequency = within(
            self.frequency,
            EQ_PARAM_FREQ_MIN,
            EQ_PARAM_FREQ_MAX,
            1_000.0,
        );
        let q = within(self.q, EQ_PARAM_Q_MIN, EQ_PARAM_Q_MAX, 1.0);
        let gain = within(self.gain, -EQ_PARAM_GAIN_MAX_DB, EQ_PARAM_GAIN_MAX_DB, 0.0);
        Self {
            frequency,
            gain,
            q,
            ..self
        }
    }

    /// A filter that leaves the signal untouched: off, or a zero-gain bell/shelf.
    pub fn is_noop(self) -> bool {
        let filter = self.sane();
        !filter.enabled || (filter.kind.has_gain() && filter.gain.abs() < 1e-4)
    }
}

/// Fixed-capacity ordered filters. Serialized as a plain JSON array.
#[derive(Clone, Copy, Debug)]
pub struct ParamEq {
    filters: [ParamFilter; EQ_PARAM_MAX_FILTERS],
    len: usize,
}

impl PartialEq for ParamEq {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Default for ParamEq {
    fn default() -> Self {
        Self {
            filters: [ParamFilter::default(); EQ_PARAM_MAX_FILTERS],
            len: 0,
        }
    }
}

impl Serialize for ParamEq {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.as_slice())
    }
}

impl<'de> serde::Deserialize<'de> for ParamEq {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let list = <Vec<ParamFilter> as serde::Deserialize>::deserialize(deserializer)?;
        let mut eq = Self::default();
        eq.replace_from(&list);
        Ok(eq)
    }
}

impl ParamEq {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[ParamFilter] {
        &self.filters[..self.len]
    }

    pub fn as_mut_slice(&mut self) -> &mut [ParamFilter] {
        &mut self.filters[..self.len]
    }

    pub fn get(&self, index: usize) -> Option<&ParamFilter> {
        self.as_slice().get(index)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut ParamFilter> {
        self.as_mut_slice().get_mut(index)
    }

    /// Appends a filter, clamped to the editable range. False when full.
    pub fn push(&mut self, filter: ParamFilter) -> bool {
        if self.len >= EQ_PARAM_MAX_FILTERS {
            return false;
        }
        self.filters[self.len] = filter.sane();
        self.len += 1;
        true
    }

    /// Inserts at `index`, clamped to the editable range. False when full or out of range.
    pub fn insert(&mut self, index: usize, filter: ParamFilter) -> bool {
        if self.len >= EQ_PARAM_MAX_FILTERS || index > self.len {
            return false;
        }
        let mut at = self.len;
        while at > index {
            self.filters[at] = self.filters[at - 1];
            at -= 1;
        }
        self.filters[index] = filter.sane();
        self.len += 1;
        true
    }

    pub fn remove(&mut self, index: usize) -> Option<ParamFilter> {
        if index >= self.len {
            return None;
        }
        let removed = self.filters[index];
        let old_len = self.len;
        let new_len = old_len - 1;
        self.filters.copy_within(index + 1..old_len, index);
        self.filters[new_len] = ParamFilter::default();
        self.len = new_len;
        Some(removed)
    }

    pub fn clear(&mut self) {
        self.filters = [ParamFilter::default(); EQ_PARAM_MAX_FILTERS];
        self.len = 0;
    }

    /// Replaces all filters from `filters`, keeping at most the fixed capacity.
    /// Returns how many input filters did not fit.
    pub fn replace_from(&mut self, filters: &[ParamFilter]) -> usize {
        self.filters = [ParamFilter::default(); EQ_PARAM_MAX_FILTERS];
        self.len = 0;
        let keep = filters.len().min(EQ_PARAM_MAX_FILTERS);
        for &filter in &filters[..keep] {
            self.push(filter);
        }
        filters.len().saturating_sub(keep)
    }

    /// True when every filter is disabled or leaves the response at 0 dB.
    pub fn is_flat(&self) -> bool {
        self.as_slice().iter().all(|f| f.is_noop())
    }
}

/// A parsed Equalizer APO / AutoEq profile.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EqProfile {
    /// Preamp in dB, already clamped to the storable range (including deeper automatic
    /// attenuation than the manual controls offer).
    pub preamp_db: f32,
    pub filters: ParamEq,
    /// Lines that were malformed, unsupported, or did not fit the 24-filter capacity.
    pub skipped: usize,
}

impl EqProfile {
    /// Reads a profile text. Returns `None` when the text has no valid profile lines.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > EQ_PROFILE_MAX_BYTES {
            return None;
        }
        let mut preamp = 0.0_f64;
        let mut filters = ParamEq::default();
        let mut skipped = 0usize;
        let mut known = false;
        for raw in text.lines() {
            let line = clean_profile_line(raw);
            if line.is_empty() {
                continue;
            }
            let Some((name, rest)) = line.split_once(':') else {
                // Plain prose and blank labels are not profile settings.
                continue;
            };
            let name = name.trim();
            if name.eq_ignore_ascii_case("preamp") {
                match rest.split_whitespace().next().and_then(parse_number) {
                    Some(gain) => {
                        preamp += f64::from(gain);
                        known = true;
                    }
                    None => skipped += 1,
                }
            } else if is_filter_label(name) {
                let words = rest.split_whitespace().collect::<Vec<_>>();
                if words.is_empty() {
                    skipped += 1;
                    continue;
                }
                if is_empty_filter(&words) {
                    // `Filter 1: ON None`: Equalizer APO's empty slot.
                    continue;
                }
                match parse_filter(&words) {
                    Some(filter) if filters.push(filter) => known = true,
                    Some(_) => skipped += 1,
                    None => skipped += 1,
                }
            } else {
                skipped += 1;
            }
        }
        if !known {
            return None;
        }
        let preamp_db = if preamp.is_finite() {
            preamp.clamp(f64::from(EQ_PREAMP_FLOOR_DB), f64::from(EQ_PREAMP_MAX_DB)) as f32
        } else {
            0.0
        };
        Some(Self {
            preamp_db,
            filters,
            skipped,
        })
    }

    /// Writes the profile in Equalizer APO's text format.
    pub fn write(&self) -> String {
        let mut text = format!("Preamp: {} dB\n", format_f32(self.preamp_db, 1));
        for (index, filter) in self.filters.as_slice().iter().enumerate() {
            let state = if filter.enabled { "ON" } else { "OFF" };
            let gain = if filter.kind.has_gain() {
                format!(" Gain {} dB", format_f32(filter.gain, 1))
            } else {
                String::new()
            };
            text.push_str(&format!(
                "Filter {}: {state} {} Fc {} Hz{gain} Q {}\n",
                index + 1,
                filter.kind.apo_name(),
                format_f32(filter.frequency, 0),
                format_f32(filter.q, 3)
            ));
        }
        text
    }
}

fn format_f32(value: f32, minimum_decimals: usize) -> String {
    let formatted = match minimum_decimals {
        0 => format!("{value:.0}"),
        1 => format!("{value:.1}"),
        _ => format!("{value:.3}"),
    };
    if formatted.parse::<f32>().ok() == Some(value) {
        formatted
    } else {
        format!("{value}")
    }
}

fn clean_profile_line(raw: &str) -> &str {
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let comment = match (trimmed.find('#'), trimmed.find("//")) {
        (Some(hash), Some(slashes)) => hash.min(slashes),
        (Some(hash), None) => hash,
        (None, Some(slashes)) => slashes,
        (None, None) => trimmed.len(),
    };
    trimmed[..comment].trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn is_filter_label(name: &str) -> bool {
    name.split_whitespace()
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("filter"))
}

fn is_empty_filter(words: &[&str]) -> bool {
    words
        .first()
        .is_some_and(|word| word.eq_ignore_ascii_case("none"))
        || words
            .get(1)
            .is_some_and(|word| word.eq_ignore_ascii_case("none"))
}

fn parse_number(word: &str) -> Option<f32> {
    fn parse_plain(word: &str) -> Option<f32> {
        let value: f32 = word.replace(',', ".").parse().ok()?;
        value.is_finite().then_some(value)
    }
    let word = word.trim();
    if word.is_empty() {
        return None;
    }
    if let Some(value) = parse_plain(word) {
        return Some(value);
    }
    for suffix in ["db", "hz"] {
        if word.len() <= suffix.len() {
            continue;
        }
        let split = word.len() - suffix.len();
        if let Some((number, unit)) = word.split_at_checked(split)
            && unit.eq_ignore_ascii_case(suffix)
        {
            return parse_plain(number.trim());
        }
    }
    None
}

fn parse_filter(words: &[&str]) -> Option<ParamFilter> {
    let on = match *words.first()? {
        word if word.eq_ignore_ascii_case("on") => true,
        word if word.eq_ignore_ascii_case("off") => false,
        _ => return None,
    };
    let kind = match words.get(1)?.to_ascii_uppercase().as_str() {
        "PK" | "PEQ" | "MODAL" | "PEAK" | "BELL" => ParamFilterKind::Peak,
        "LS" | "LSC" | "LSQ" | "LOWSHELF" | "LOW_SHELF" | "LOW-SHELF" => ParamFilterKind::LowShelf,
        "HS" | "HSC" | "HSQ" | "HIGHSHELF" | "HIGH_SHELF" | "HIGH-SHELF" => {
            ParamFilterKind::HighShelf
        }
        "LP" | "LPQ" | "LPF" | "LOWPASS" | "LOW_PASS" | "LOW-PASS" => ParamFilterKind::LowPass,
        "HP" | "HPQ" | "HPF" | "HIGHPASS" | "HIGH_PASS" | "HIGH-PASS" => ParamFilterKind::HighPass,
        "NO" | "NOTCH" => ParamFilterKind::Notch,
        _ => return None,
    };
    let after = |key: &str| -> Option<Option<f32>> {
        let at = words.iter().position(|w| w.eq_ignore_ascii_case(key))?;
        Some(words.get(at + 1).copied().and_then(parse_number))
    };
    let frequency = match after("Fc") {
        Some(Some(value)) => value,
        Some(None) => return None,
        None => return None,
    };
    let gain = if kind.has_gain() {
        match after("Gain") {
            Some(Some(value)) => value,
            Some(None) | None => return None,
        }
    } else {
        0.0
    };
    let has_q = words.iter().any(|w| w.eq_ignore_ascii_case("Q"));
    let q = if has_q { Some(after("Q")??) } else { None };
    let has_bandwidth = words
        .iter()
        .any(|w| w.eq_ignore_ascii_case("BW") || w.eq_ignore_ascii_case("Oct"));
    let bandwidth_q = if has_bandwidth {
        Some(parse_octaves(words)?)
    } else {
        None
    };
    let q = q.or(bandwidth_q).unwrap_or(match kind {
        ParamFilterKind::Peak => 1.0,
        ParamFilterKind::Notch => 8.0,
        _ => std::f32::consts::FRAC_1_SQRT_2,
    });
    if !q.is_finite() || q <= 0.0 {
        return None;
    }
    Some(
        ParamFilter {
            enabled: on,
            kind,
            frequency,
            gain,
            q,
        }
        .sane(),
    )
}

fn parse_octaves(words: &[&str]) -> Option<f32> {
    let at = words.iter().position(|w| w.eq_ignore_ascii_case("Oct"))?;
    let width = words
        .get(at + 1)
        .and_then(|w| parse_number(w))
        .or_else(|| {
            at.checked_sub(1)
                .and_then(|i| words.get(i))
                .and_then(|w| parse_number(w))
        })?;
    if width <= 0.0 {
        return None;
    }
    let q = 1.0 / (2.0 * (std::f32::consts::LN_2 / 2.0 * width).sinh());
    q.is_finite().then_some(q)
}

/// Normalized second-order section, `a0` divided out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Biquad {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl Biquad {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    pub fn is_identity(&self) -> bool {
        self.b0 == 1.0 && self.b1 == 0.0 && self.b2 == 0.0 && self.a1 == 0.0 && self.a2 == 0.0
    }

    /// Power response at normalized angular frequency `turn` (radians per sample).
    pub fn magnitude_db_at_turn(&self, turn: f64) -> f64 {
        let half = (turn * 0.5).sin();
        let s = half * half;
        let power = |c0: f64, c1: f64, c2: f64| {
            let sum = c0 + c1 + c2;
            sum * sum - 4.0 * (c0 * c1 + c1 * c2 + 4.0 * c0 * c2) * s + 16.0 * c0 * c2 * s * s
        };
        let num = power(self.b0, self.b1, self.b2);
        let den = power(1.0, self.a1, self.a2);
        10.0 * (num / den.max(1e-300)).max(1e-30).log10()
    }

    /// Gain in dB at `frequency` Hz for a stream at `rate` Hz.
    pub fn magnitude_db(&self, rate: u32, frequency: f32) -> f64 {
        if rate == 0 || !frequency.is_finite() || frequency <= 0.0 {
            return 0.0;
        }
        let omega = std::f64::consts::TAU * f64::from(frequency) / f64::from(rate);
        self.magnitude_db_at_turn(omega)
    }
}

/// Biquad coefficients for one filter at `rate` Hz, or `None` when it does nothing
/// (disabled, zero gain, above Nyquist, or unusable rate).
pub fn filter_biquad(filter: ParamFilter, rate: u32) -> Option<Biquad> {
    if rate == 0 || !filter.enabled {
        return None;
    }
    let filter = filter.sane();
    if filter.kind.has_gain() && filter.gain.abs() < 1e-4 {
        return None;
    }
    let rate = f64::from(rate);
    let frequency = f64::from(filter.frequency);
    if frequency <= 0.0 || frequency >= 0.49 * rate {
        return None;
    }
    let turn = std::f64::consts::TAU * frequency / rate;
    let (sin, cos) = turn.sin_cos();
    let q = f64::from(filter.q);
    let alpha = sin / (2.0 * q);
    let a = 10f64.powf(f64::from(filter.gain) / 40.0);
    let sqrt_a = a.sqrt();
    let (b, a) = match filter.kind {
        ParamFilterKind::Peak => (
            [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
            [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
        ),
        ParamFilterKind::LowShelf => {
            let up = a + 1.0;
            let down = a - 1.0;
            let slope = 2.0 * sqrt_a * alpha;
            (
                [
                    a * (up - down * cos + slope),
                    2.0 * a * (down - up * cos),
                    a * (up - down * cos - slope),
                ],
                [
                    up + down * cos + slope,
                    -2.0 * (down + up * cos),
                    up + down * cos - slope,
                ],
            )
        }
        ParamFilterKind::HighShelf => {
            let up = a + 1.0;
            let down = a - 1.0;
            let slope = 2.0 * sqrt_a * alpha;
            (
                [
                    a * (up + down * cos + slope),
                    -2.0 * a * (down + up * cos),
                    a * (up + down * cos - slope),
                ],
                [
                    up - down * cos + slope,
                    2.0 * (down - up * cos),
                    up - down * cos - slope,
                ],
            )
        }
        ParamFilterKind::LowPass => (
            [(1.0 - cos) * 0.5, 1.0 - cos, (1.0 - cos) * 0.5],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        ),
        ParamFilterKind::HighPass => (
            [(1.0 + cos) * 0.5, -(1.0 + cos), (1.0 + cos) * 0.5],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        ),
        ParamFilterKind::Notch => (
            [1.0, -2.0 * cos, 1.0],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        ),
    };
    if !a[0].is_finite() || a[0].abs() < 1e-30 {
        return None;
    }
    let section = Biquad {
        b0: b[0] / a[0],
        b1: b[1] / a[0],
        b2: b[2] / a[0],
        a1: a[1] / a[0],
        a2: a[2] / a[0],
    };
    if ![section.b0, section.b1, section.b2, section.a1, section.a2]
        .iter()
        .all(|value| value.is_finite())
    {
        return None;
    }
    // Reject anything that could blow up rather than sending it to the audio callback.
    if section.a2.abs() >= 1.0 || section.a1.abs() >= 1.0 + section.a2 {
        return None;
    }
    Some(section)
}

/// Summed response of a parametric curve at `frequency` Hz, in dB.
pub fn parametric_gain_db(curve: &ParamEq, rate: u32, frequency: f32) -> f32 {
    let sections = curve
        .as_slice()
        .iter()
        .filter_map(|&filter| filter_biquad(filter, rate));
    response_at(sections, rate, frequency)
}

fn response_at(sections: impl Iterator<Item = Biquad>, rate: u32, frequency: f32) -> f32 {
    if rate == 0 || !frequency.is_finite() || frequency <= 0.0 {
        return 0.0;
    }
    let nyquist = f64::from(rate) * 0.5;
    let frequency = f64::from(frequency).clamp(0.0, nyquist * 0.999);
    let turn = std::f64::consts::TAU * frequency / f64::from(rate);
    let mut db = 0.0;
    for biquad in sections {
        db += biquad.magnitude_db_at_turn(turn);
    }
    db as f32
}

/// Fills `out` with the summed curve response for each frequency in `freqs`.
/// `out` and `freqs` are paired from the start; extra elements of `out` are left alone.
pub fn parametric_response_db(curve: &ParamEq, rate: u32, freqs: &[f32], out: &mut [f32]) {
    // Each graph point uses the same coefficients. Prepare the cascade once per draw.
    let mut sections = [Biquad::IDENTITY; EQ_PARAM_MAX_FILTERS];
    let mut used = 0;
    for &filter in curve.as_slice() {
        if let Some(section) = filter_biquad(filter, rate) {
            sections[used] = section;
            used += 1;
        }
    }
    for (frequency, slot) in freqs.iter().zip(out.iter_mut()) {
        *slot = response_at(sections[..used].iter().copied(), rate, *frequency);
    }
}

/// Worst-case preamp across the standard streaming rates, for UI display with no active stream.
pub fn parametric_auto_preamp_db(curve: &ParamEq) -> f32 {
    const RATES: [u32; 4] = [44_100, 48_000, 96_000, 192_000];
    let peak = RATES
        .into_iter()
        .map(|rate| parametric_peak_db_for_rate(curve, rate))
        .fold(0.0_f64, f64::max);
    preamp_for_peak_db(peak)
}

/// Preamp in dB that keeps the highest point of a parametric curve at or below unity.
/// Allocation-free so it can be precomputed on the control thread.
pub fn parametric_auto_preamp_db_for_rate(curve: &ParamEq, rate: u32) -> f32 {
    preamp_for_peak_db(parametric_peak_db_for_rate(curve, rate))
}

fn parametric_peak_db_for_rate(curve: &ParamEq, rate: u32) -> f64 {
    if rate == 0 {
        return 0.0;
    }
    let nyquist = f64::from(rate) * 0.5;
    let mut sections = [Biquad::IDENTITY; EQ_PARAM_MAX_FILTERS];
    let mut used = 0usize;
    let mut any_boost = false;
    for filter in curve.as_slice() {
        let Some(section) = filter_biquad(*filter, rate) else {
            continue;
        };
        let filter = filter.sane();
        let resonant = filter.q > std::f32::consts::FRAC_1_SQRT_2;
        let may_boost = match filter.kind {
            ParamFilterKind::Peak => filter.gain > 0.0,
            ParamFilterKind::LowShelf | ParamFilterKind::HighShelf => filter.gain > 0.0 || resonant,
            ParamFilterKind::LowPass | ParamFilterKind::HighPass => resonant,
            ParamFilterKind::Notch => false,
        };
        if may_boost {
            any_boost = true;
        }
        sections[used] = section;
        used += 1;
    }
    if used == 0 || !any_boost {
        return 0.0;
    }
    let sections = &sections[..used];
    // Scan the whole stream band, not just 20 Hz..20 kHz: a resonant filter at the edge of
    // the editable range can peak below 20 Hz or between 20 kHz and Nyquist.
    let highest = nyquist * 0.999;
    let lowest = 1.0_f64.min(highest);
    let ratio = (highest / lowest).max(1.0);
    let at = |frequency: f64| -> f64 {
        let turn = std::f64::consts::TAU * frequency / f64::from(rate);
        sections
            .iter()
            .map(|section| section.magnitude_db_at_turn(turn))
            .sum()
    };
    // Include DC and Nyquist: shelves reach their full plateau at the edges of the band,
    // beyond any log grid that stops at 20 Hz / 20 kHz.
    let mut peak = at(0.0).max(at(nyquist));
    let mut probe_frequency = lowest;
    let mut probe_peak = f64::NEG_INFINITY;
    const GRID: usize = 512;
    for step in 0..GRID {
        let fraction = step as f64 / (GRID - 1) as f64;
        let frequency = if ratio > 1.0 {
            lowest * ratio.powf(fraction)
        } else {
            lowest
        };
        let db = at(frequency);
        peak = peak.max(db);
        if db > probe_peak {
            probe_peak = db;
            probe_frequency = frequency;
        }
    }
    // Resonant shelves and pass filters can peak well away from their cutoff. Probe the
    // usual ratios around every active filter, then refine the best candidate locally.
    const SCALES: [f64; 13] = [
        0.25,
        0.35,
        0.5,
        std::f64::consts::FRAC_1_SQRT_2,
        0.94,
        0.99,
        1.0,
        1.01,
        1.06,
        std::f64::consts::SQRT_2,
        2.0,
        2.8,
        4.0,
    ];
    for filter in curve.as_slice() {
        if filter.is_noop() {
            continue;
        }
        let centre = f64::from(filter.sane().frequency);
        for scale in SCALES {
            let frequency = centre * scale;
            if (lowest..=highest).contains(&frequency) {
                let db = at(frequency);
                peak = peak.max(db);
                if db > probe_peak {
                    probe_peak = db;
                    probe_frequency = frequency;
                }
            }
        }
    }
    // Near Nyquist, digital warping can move a resonant peak far from its cutoff. The pole
    // angle tracks it closely, so probe every section there too.
    for section in sections {
        if section.a2 <= 0.0 || !section.a2.is_finite() {
            continue;
        }
        let radius = section.a2.sqrt();
        let cos = -section.a1 / (2.0 * radius);
        if !cos.is_finite() || cos.abs() > 1.0 {
            continue;
        }
        let frequency = cos.acos() / std::f64::consts::TAU * f64::from(rate);
        if (lowest..=highest).contains(&frequency) {
            let db = at(frequency);
            peak = peak.max(db);
            if db > probe_peak {
                probe_peak = db;
                probe_frequency = frequency;
            }
        }
    }
    if ratio > 1.0 && probe_peak.is_finite() {
        let mut span = ratio.powf(1.5 / (GRID - 1) as f64);
        let mut best_frequency = probe_frequency;
        let mut best_db = probe_peak;
        const LOCAL: usize = 33;
        for _ in 0..3 {
            let low = (best_frequency / span).max(lowest);
            let high = (best_frequency * span).min(highest);
            if high <= low {
                break;
            }
            let log_low = low.ln();
            let log_step = (high.ln() - log_low) / (LOCAL - 1) as f64;
            for step in 0..LOCAL {
                let frequency = (log_low + log_step * step as f64).exp();
                let db = at(frequency);
                peak = peak.max(db);
                if db > best_db {
                    best_db = db;
                    best_frequency = frequency;
                }
            }
            span = (log_step * 1.5).exp();
        }
    }
    peak
}

impl fmt::Display for ParamFilterKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.apo_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_parser_handles_headphone_profiles_and_disabled_lines() {
        // UTF-8 BOM, CRLF, comma decimal, disabled line, bandwidth, unsupported lines.
        let text = "\u{feff}# AutoEq profile\r\nPreamp: -6,2 dB\r\n\
            Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n\
            Filter 2: OFF PK Fc 2134 Hz Gain -3.1 dB Q 1.41\r\n\
            Filter 3: ON None\r\n\
            Filter 4: ON PK Fc 100 Hz Gain 1 dB BW Oct 1.0\r\n\
            Filter 5: ON HPQ Fc 5 Hz Q 0.7\r\n\
            Filter 6: ON IIR Order 2\r\n\
            Channel: L\r\n";
        let profile = EqProfile::parse(text).expect("profile");
        assert_eq!((profile.preamp_db, profile.skipped), (-6.2, 2));
        assert_eq!(profile.filters.len(), 4);
        assert_eq!(
            profile.filters.get(0).unwrap().kind,
            ParamFilterKind::LowShelf
        );
        assert!(!profile.filters.get(1).unwrap().enabled);
        assert_eq!(profile.filters.get(1).unwrap().gain, -3.1);
        assert!((profile.filters.get(2).unwrap().q - std::f32::consts::SQRT_2).abs() < 0.001);
        assert_eq!(profile.filters.get(3).unwrap().frequency, 20.0);

        let again = EqProfile::parse(&profile.write()).expect("round trip");
        assert_eq!(again.preamp_db, profile.preamp_db);
        assert_eq!(again.skipped, 0);
        assert_eq!(again.filters.len(), profile.filters.len());
        for (before, after) in profile
            .filters
            .as_slice()
            .iter()
            .zip(again.filters.as_slice())
        {
            assert_eq!(before.enabled, after.enabled);
            assert_eq!(before.kind, after.kind);
            assert!((before.frequency - after.frequency).abs() < 1.0);
            assert!((before.gain - after.gain).abs() < 0.1);
            assert!((before.q - after.q).abs() < 0.01);
        }
    }

    #[test]
    fn profile_parser_rejects_non_profiles_and_reports_bad_lines() {
        for text in [
            "",
            "ciao",
            "Title: song\nArtist: x",
            "Filter 1: ON PK Fc x Hz",
            "Filter 1: ON PK Gain 5 dB Q 1",
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB Q 0",
            "Preamp: loud dB",
        ] {
            assert_eq!(EqProfile::parse(text), None, "{text}");
        }
        let only_bad = "Filter 1: ON PK Fc nope Hz\nChannel: L\n";
        assert_eq!(EqProfile::parse(only_bad), None);

        let mixed = "Preamp: -3 dB\nFilter 1: ON PK Fc 1000 Hz Gain 3 dB Q 1\n\
            Filter 2: ON PK Fc bad Hz Gain 3 dB Q 1\nGraphicEQ: 20 0; 20000 0\n";
        let profile = EqProfile::parse(mixed).expect("profile");
        assert_eq!(profile.filters.len(), 1);
        assert_eq!(profile.skipped, 2);
    }

    #[test]
    fn profile_parser_clamps_values_and_capacity() {
        let far = EqProfile::parse("Filter: ON PK Fc 1e9 Hz Gain 900 dB Q 0.01").expect("profile");
        let point = far.filters.get(0).unwrap();
        assert_eq!(
            (point.frequency, point.gain, point.q),
            (EQ_PARAM_FREQ_MAX, EQ_PARAM_GAIN_MAX_DB, EQ_PARAM_Q_MIN)
        );
        let strong_preamp = EqProfile::parse("Preamp: -80 dB").unwrap();
        assert_eq!(strong_preamp.preamp_db, -80.0);
        let floored_preamp = EqProfile::parse("Preamp: -5000 dB").unwrap();
        assert_eq!(floored_preamp.preamp_db, EQ_PREAMP_FLOOR_DB);
        let boosted_preamp = EqProfile::parse("Preamp: 80 dB").unwrap();
        assert_eq!(boosted_preamp.preamp_db, EQ_PREAMP_MAX_DB);

        let mut text = String::from("Preamp: 0 dB\n");
        for index in 0..30 {
            text.push_str(&format!(
                "Filter {index}: ON PK Fc {} Hz Gain 2 dB Q 1\n",
                100.0 + index as f32 * 100.0
            ));
        }
        let many = EqProfile::parse(&text).expect("profile");
        assert_eq!(many.filters.len(), EQ_PARAM_MAX_FILTERS);
        assert_eq!(many.skipped, 6);
    }

    #[test]
    fn malformed_explicit_bandwidth_is_rejected_not_defaulted() {
        for text in [
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB BW Oct 0",
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB BW Oct bad",
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB BW Oct -1",
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB BW Oct",
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB BW bad",
            "Filter 1: ON PK Fc 1000 Hz Gain 5 dB Q 1 BW Oct 0",
        ] {
            assert_eq!(EqProfile::parse(text), None, "{text}");
        }
        let mixed = "Preamp: -3 dB\n\
            Filter 1: ON PK Fc 1000 Hz Gain 3 dB Q 1\n\
            Filter 2: ON PK Fc 2000 Hz Gain 2 dB BW Oct 0\n\
            Filter 3: ON PK Fc 3000 Hz Gain 2 dB BW Oct bad\n";
        let profile = EqProfile::parse(mixed).expect("profile");
        assert_eq!(profile.filters.len(), 1);
        assert_eq!(profile.skipped, 2);
    }

    #[test]
    fn fixed_capacity_curve_edits_stay_bounded() {
        let mut eq = ParamEq::default();
        for index in 0..EQ_PARAM_MAX_FILTERS {
            assert!(eq.push(ParamFilter {
                frequency: 100.0 + index as f32,
                ..ParamFilter::default()
            }));
        }
        assert!(!eq.push(ParamFilter::default()));
        assert!(!eq.insert(0, ParamFilter::default()));
        assert_eq!(eq.remove(3).unwrap().frequency, 103.0);
        assert_eq!(eq.len(), EQ_PARAM_MAX_FILTERS - 1);
        assert!(eq.insert(
            0,
            ParamFilter {
                frequency: 440.0,
                ..ParamFilter::default()
            }
        ));
        assert_eq!(eq.get(0).unwrap().frequency, 440.0);
        assert_eq!(eq.len(), EQ_PARAM_MAX_FILTERS);
        let mut many = [ParamFilter::default(); EQ_PARAM_MAX_FILTERS + 2];
        many[0].frequency = 42.0;
        assert_eq!(eq.replace_from(&many), 2);
        assert_eq!(eq.len(), EQ_PARAM_MAX_FILTERS);
        assert_eq!(eq.get(0).unwrap().frequency, 42.0);
    }

    #[test]
    fn filters_have_the_expected_response_and_stay_stable() {
        let rate = 48_000;
        for kind in ParamFilterKind::ALL {
            if kind.has_gain() {
                let boost = ParamFilter {
                    kind,
                    frequency: 1_000.0,
                    gain: 6.0,
                    q: std::f32::consts::FRAC_1_SQRT_2,
                    ..ParamFilter::default()
                };
                let down = ParamFilter {
                    gain: -6.0,
                    ..boost
                };
                for (sign, filter) in [(1.0_f32, boost), (-1.0_f32, down)] {
                    let mut curve = ParamEq::default();
                    assert!(curve.push(filter));
                    let midpoint = if kind == ParamFilterKind::Peak {
                        6.0 * sign
                    } else {
                        3.0 * sign
                    };
                    let at_centre = parametric_gain_db(&curve, rate, 1_000.0);
                    assert!(
                        (at_centre - midpoint).abs() < 0.2,
                        "{kind:?} centre gain {at_centre}, expected {midpoint}"
                    );
                    let low = parametric_gain_db(&curve, rate, 50.0);
                    let high = parametric_gain_db(&curve, rate, 12_000.0);
                    let (want_low, want_high) = match kind {
                        ParamFilterKind::Peak => (0.0, 0.0),
                        ParamFilterKind::LowShelf => (6.0 * sign, 0.0),
                        ParamFilterKind::HighShelf => (0.0, 6.0 * sign),
                        _ => unreachable!(),
                    };
                    assert!(
                        (low - want_low).abs() < 0.5,
                        "{kind:?} {sign:+} low edge {low}, expected {want_low}"
                    );
                    assert!(
                        (high - want_high).abs() < 0.5,
                        "{kind:?} {sign:+} high edge {high}, expected {want_high}"
                    );
                }
            } else {
                let filter = ParamFilter {
                    kind,
                    frequency: 1_000.0,
                    q: 0.707,
                    ..ParamFilter::default()
                };
                let mut curve = ParamEq::default();
                assert!(curve.push(filter));
                let low = parametric_gain_db(&curve, rate, 100.0);
                let high = parametric_gain_db(&curve, rate, 10_000.0);
                match kind {
                    ParamFilterKind::LowPass => {
                        assert!(low.abs() < 0.2);
                        assert!(high < -20.0);
                    }
                    ParamFilterKind::HighPass => {
                        assert!(low < -20.0);
                        assert!(high.abs() < 0.2);
                    }
                    ParamFilterKind::Notch => {
                        assert!(low.abs() < 0.2);
                        assert!(high.abs() < 0.2);
                        assert!(parametric_gain_db(&curve, rate, 1_000.0) < -40.0);
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    #[test]
    fn extreme_filters_and_rates_remain_stable_and_flat_is_exact() {
        for rate in [8_000, 44_100, 48_000, 192_000] {
            for kind in ParamFilterKind::ALL {
                for frequency in [20.0, 300.0, 15_000.0, 20_000.0] {
                    for (gain, q) in [(24.0, 0.1), (-24.0, 0.1), (24.0, 20.0), (-24.0, 20.0)] {
                        let filter = ParamFilter {
                            kind,
                            frequency,
                            gain,
                            q,
                            ..ParamFilter::default()
                        };
                        if let Some(section) = filter_biquad(filter, rate) {
                            assert!(section.b0.is_finite() && section.a2.is_finite());
                            assert!(section.a2.abs() < 1.0);
                            assert!(section.a1.abs() < 1.0 + section.a2);
                        }
                    }
                }
            }
        }
        let mut curve = ParamEq::default();
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::Peak,
            gain: 0.0,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            enabled: false,
            kind: ParamFilterKind::LowPass,
            ..ParamFilter::default()
        }));
        assert!(curve.is_flat());
        assert_eq!(parametric_gain_db(&curve, 48_000, 1_000.0), 0.0);
        assert_eq!(parametric_auto_preamp_db_for_rate(&curve, 48_000), 0.0);
        assert_eq!(parametric_auto_preamp_db_for_rate(&curve, 0), 0.0);
    }

    #[test]
    fn automatic_preamp_makes_room_for_parametric_boosts() {
        let mut curve = ParamEq::default();
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: 12.0,
            q: 1.0,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::HighShelf,
            frequency: 8_000.0,
            gain: 6.0,
            q: 0.707,
            ..ParamFilter::default()
        }));
        let preamp = parametric_auto_preamp_db_for_rate(&curve, 48_000);
        assert!((-20.0..-12.0).contains(&preamp), "{preamp}");
        // The boosted curve shifted by the auto preamp stays at or below unity.
        for step in 0..80 {
            let frequency = 20.0 * (1_000.0_f32).powf(step as f32 / 79.0);
            let gain = parametric_gain_db(&curve, 48_000, frequency) + preamp;
            assert!(gain <= 0.05, "{frequency} Hz: {gain}");
        }
        let mut cuts = ParamEq::default();
        assert!(cuts.push(ParamFilter {
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: -12.0,
            ..ParamFilter::default()
        }));
        assert_eq!(parametric_auto_preamp_db_for_rate(&cuts, 48_000), 0.0);
    }

    #[test]
    fn profile_round_trip_preserves_stacked_boost_headroom_below_manual_range() {
        let mut curve = ParamEq::default();
        for _ in 0..3 {
            assert!(curve.push(ParamFilter {
                kind: ParamFilterKind::Peak,
                frequency: 1_000.0,
                gain: 24.0,
                q: 1.0,
                ..ParamFilter::default()
            }));
        }
        let automatic = parametric_auto_preamp_db(&curve);
        assert!(
            automatic < crate::EQ_PREAMP_MIN_DB,
            "stacked boosts need stronger attenuation than the manual minimum: {automatic}"
        );
        let profile = EqProfile {
            preamp_db: automatic,
            filters: curve,
            skipped: 0,
        };
        let written = profile.write();
        let parsed = EqProfile::parse(&written).expect("round trip");
        assert!(
            (parsed.preamp_db - automatic).abs() < 0.051,
            "APO round trip lost headroom: {automatic} -> {} ({written})",
            parsed.preamp_db
        );
        assert_eq!(parsed.filters, curve);
    }

    #[test]
    fn automatic_preamp_covers_dc_and_nyquist_shelf_plateaus() {
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let mut low = ParamEq::default();
            assert!(low.push(ParamFilter {
                kind: ParamFilterKind::LowShelf,
                frequency: EQ_PARAM_FREQ_MIN,
                gain: 12.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
                ..ParamFilter::default()
            }));
            let preamp = parametric_auto_preamp_db_for_rate(&low, rate);
            assert!(
                (-12.2..=-12.0).contains(&preamp),
                "20 Hz low shelf plateau at DC, {rate} Hz: preamp {preamp}"
            );
            let low_section = filter_biquad(*low.get(0).unwrap(), rate).expect("section");
            assert!(low_section.magnitude_db_at_turn(0.0) >= 11.9);

            let mut high = ParamEq::default();
            assert!(high.push(ParamFilter {
                kind: ParamFilterKind::HighShelf,
                frequency: EQ_PARAM_FREQ_MAX,
                gain: 12.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
                ..ParamFilter::default()
            }));
            let preamp = parametric_auto_preamp_db_for_rate(&high, rate);
            assert!(
                (-12.2..=-12.0).contains(&preamp),
                "20 kHz high shelf plateau at Nyquist, {rate} Hz: preamp {preamp}"
            );
            let high_section = filter_biquad(*high.get(0).unwrap(), rate).expect("section");
            assert!(high_section.magnitude_db_at_turn(std::f64::consts::PI) >= 11.9);
        }
        // At 32 kHz the 20 kHz high shelf is above Nyquist and contributes no boost.
        let mut high = ParamEq::default();
        assert!(high.push(ParamFilter {
            kind: ParamFilterKind::HighShelf,
            frequency: EQ_PARAM_FREQ_MAX,
            gain: 12.0,
            q: std::f32::consts::FRAC_1_SQRT_2,
            ..ParamFilter::default()
        }));
        assert_eq!(parametric_auto_preamp_db_for_rate(&high, 32_000), 0.0);
    }

    #[test]
    fn saved_equalizer_preferences_stay_backward_compatible() {
        use crate::EqualizerSettings;

        let old: EqualizerSettings = serde_json::from_str(
            r#"{"enabled":true,"preset":"Dance","auto_preamp":true,"preamp":0.0,"bands":[4.0,7.0,5.0,0.0,2.0,3.5,5.0,4.5,3.5,0.0]}"#,
        )
        .unwrap();
        assert_eq!(old.mode, EqualizerMode::Graphic);
        assert!(old.parametric.is_empty());
        assert_eq!(
            old.bands,
            [4.0, 7.0, 5.0, 0.0, 2.0, 3.5, 5.0, 4.5, 3.5, 0.0]
        );

        let mut eq = old.clone();
        eq.mode = EqualizerMode::Parametric;
        assert!(eq.parametric.push(ParamFilter {
            kind: ParamFilterKind::LowShelf,
            frequency: 105.0,
            gain: 5.5,
            q: 0.7,
            ..ParamFilter::default()
        }));
        assert!(eq.parametric.push(ParamFilter {
            enabled: false,
            kind: ParamFilterKind::Notch,
            frequency: 2_000.0,
            q: 4.0,
            ..ParamFilter::default()
        }));
        eq.auto_preamp = false;
        eq.preamp = -4.5;
        let json = serde_json::to_string(&eq).unwrap();
        let back: EqualizerSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, eq);
        assert_eq!(
            back.bands, old.bands,
            "the 10-band curve stays alongside the filters"
        );

        // An unknown or oversized saved list is bounded when loaded.
        let mut many = String::from(r#"{"enabled":true,"mode":"parametric","parametric":["#);
        for index in 0..30 {
            if index > 0 {
                many.push(',');
            }
            many.push_str(&format!(
                r#"{{"enabled":true,"kind":"peak","frequency":{},"gain":2.0,"q":1.0}}"#,
                100.0 + index as f32 * 100.0
            ));
        }
        many.push_str("]}");
        let loaded: EqualizerSettings = serde_json::from_str(&many).unwrap();
        assert_eq!(loaded.mode, EqualizerMode::Parametric);
        assert_eq!(loaded.parametric.len(), EQ_PARAM_MAX_FILTERS);
    }

    #[test]
    fn profile_parser_handles_real_autoeq_and_squiglink_profiles() {
        let text = "\u{feff}// Squiglink export\r\n\
            # AutoEq ParametricEQ.txt\r\n\
            Preamp: -6.2 dB # headroom\r\n\
            Filter 1: ON PK Fc 105 Hz Gain -3.1 dB Q 0.70 # none of these are empty\r\n\
            Filter 2: OFF PK Fc 2134.5 Hz Gain 1.25 dB Q 1.41\r\n\
            Filter\t3:\tON\tLSQ\tFc\t105 Hz\tGain\t5.5 dB\tQ\t0.70\r\n\
            Filter 4: ON HSQ Fc 8000 Hz Gain -2.5 dB Q 0.70\r\n\
            Filter 5: ON LPQ Fc 12000 Hz Q 0.707\r\n\
            Filter 6: ON HPQ Fc 30 Hz Q 0.71\r\n\
            Filter 7: ON NO Fc 1000 Hz Q 4\r\n\
            Filter 8: ON None\r\n\
            Filter 9: ON PK Fc 100,5 Hz Gain -1,5 dB Q 1,2\r\n";
        let profile = EqProfile::parse(text).expect("AutoEq profile");
        assert_eq!(profile.preamp_db, -6.2);
        assert_eq!(profile.skipped, 0);
        assert_eq!(profile.filters.len(), 8);
        let filters = profile.filters.as_slice();

        assert_eq!(filters[0].kind, ParamFilterKind::Peak);
        assert_eq!(
            (filters[0].frequency, filters[0].gain, filters[0].q),
            (105.0, -3.1, 0.7)
        );
        assert!(!filters[1].enabled);
        assert_eq!(filters[1].kind, ParamFilterKind::Peak);
        assert_eq!(
            (filters[1].frequency, filters[1].gain, filters[1].q),
            (2134.5, 1.25, 1.41)
        );
        assert_eq!(filters[2].kind, ParamFilterKind::LowShelf);
        assert_eq!((filters[2].frequency, filters[2].gain), (105.0, 5.5));
        assert_eq!(filters[3].kind, ParamFilterKind::HighShelf);
        assert_eq!((filters[3].frequency, filters[3].gain), (8000.0, -2.5));
        assert_eq!(filters[4].kind, ParamFilterKind::LowPass);
        assert_eq!(filters[4].frequency, 12000.0);
        assert_eq!(filters[4].gain, 0.0);
        assert!((filters[4].q - 0.707).abs() < 1e-4);
        assert_eq!(filters[5].kind, ParamFilterKind::HighPass);
        assert_eq!(filters[5].frequency, 30.0);
        assert_eq!(filters[6].kind, ParamFilterKind::Notch);
        assert_eq!(filters[6].frequency, 1000.0);
        assert_eq!(filters[6].q, 4.0);
        assert_eq!(filters[7].kind, ParamFilterKind::Peak);
        assert_eq!(
            (filters[7].frequency, filters[7].gain, filters[7].q),
            (100.5, -1.5, 1.2)
        );

        let written = profile.write();
        assert!(written.starts_with("Preamp: -6.2 dB\n"), "{written}");
        assert!(
            written.contains("Filter 2: OFF PK Fc 2134.5 Hz Gain 1.25 dB Q 1.410\n"),
            "{written}"
        );
        assert!(
            written.contains("Filter 3: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.700\n"),
            "{written}"
        );
        assert!(
            written.contains("Filter 5: ON LPQ Fc 12000 Hz Q 0.707\n"),
            "{written}"
        );
        assert!(
            written.contains("Filter 7: ON NO Fc 1000 Hz Q 4.000\n"),
            "{written}"
        );
        let again = EqProfile::parse(&written).expect("round trip");
        assert_eq!(again, profile);
    }

    #[test]
    fn profile_write_round_trips_precise_values_exactly() {
        let mut filters = ParamEq::default();
        assert!(filters.push(ParamFilter {
            enabled: false,
            kind: ParamFilterKind::HighShelf,
            frequency: 123.456,
            gain: -2.345,
            q: 1.2345,
        }));
        assert!(filters.push(ParamFilter {
            kind: ParamFilterKind::Notch,
            frequency: 4321.75,
            q: 3.75,
            ..ParamFilter::default()
        }));
        let profile = EqProfile {
            preamp_db: -4.567,
            filters,
            skipped: 0,
        };
        let written = profile.write();
        let again = EqProfile::parse(&written).expect("round trip");
        assert_eq!(again, profile, "{written}");
    }

    #[test]
    fn profile_parser_accepts_bandwidth_octave_forms() {
        for text in [
            "Filter 1: ON PK Fc 100 Hz Gain 3 dB BW Oct 1.0",
            "Filter 1: ON PK Fc 100 Hz Gain 3 dB BW 1.0 Oct",
        ] {
            let profile = EqProfile::parse(text).expect("bandwidth profile");
            let q = profile.filters.get(0).expect("filter").q;
            assert!(
                (q - std::f32::consts::SQRT_2).abs() < 0.001,
                "{text}: Q {q}"
            );
        }
    }

    #[test]
    fn profile_parser_rejects_oversized_text() {
        let mut text = String::from("Preamp: 0 dB\n");
        text.push_str(&"#".repeat(EQ_PROFILE_MAX_BYTES));
        assert!(text.len() > EQ_PROFILE_MAX_BYTES);
        assert_eq!(EqProfile::parse(&text), None);
    }

    #[test]
    fn filter_biquads_match_known_rbj_coefficients_and_responses() {
        check_vector(
            48_000,
            ParamFilter {
                kind: ParamFilterKind::Peak,
                frequency: 1_000.0,
                gain: 6.0,
                q: 1.0,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 1.043_953_086_990_335,
                b1: -1.8953207239365961,
                b2: 0.867_722_284_759_856_6,
                a1: -1.8953207239365961,
                a2: 0.911_675_371_750_191_5,
            },
            &[
                (50.0, 0.016205812799),
                (1_000.0, 6.0),
                (4_000.0, 0.405311744389),
            ],
        );
        check_vector(
            48_000,
            ParamFilter {
                kind: ParamFilterKind::LowShelf,
                frequency: 200.0,
                gain: 6.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 1.006445577957727,
                b1: -1.9686123518033387,
                b2: 0.963_120_057_649_312_6,
                a1: -1.968_850_106_868_97,
                a2: 0.969_327_880_541_408_6,
            },
            &[
                (20.0, 5.999351357042),
                (200.0, 3.0),
                (1_000.0, 0.010304614611),
                (12_000.0, 0.000000190587),
            ],
        );
        check_vector(
            48_000,
            ParamFilter {
                kind: ParamFilterKind::HighShelf,
                frequency: 4_000.0,
                gain: -6.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 0.567_828_271_671_234_1,
                b1: -0.6576195550945696,
                b2: 0.23823122021615709,
                a1: -1.3859918534299243,
                a2: 0.534_431_790_222_746,
            },
            &[
                (50.0, -0.000000144398),
                (1_000.0, -0.023127528150),
                (4_000.0, -3.0),
                (16_000.0, -5.996286236282),
            ],
        );
        check_vector(
            48_000,
            ParamFilter {
                kind: ParamFilterKind::LowPass,
                frequency: 1_000.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 0.003_916_126_654_884_24,
                b1: 0.007_832_253_309_768_48,
                b2: 0.003_916_126_654_884_24,
                a1: -1.8153410800793885,
                a2: 0.831_005_586_698_925_5,
            },
            &[
                (100.0, -0.000431824738),
                (1_000.0, -3.010300105292),
                (4_000.0, -24.476443677479),
            ],
        );
        check_vector(
            48_000,
            ParamFilter {
                kind: ParamFilterKind::HighPass,
                frequency: 1_000.0,
                q: std::f32::consts::FRAC_1_SQRT_2,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 0.911_586_666_694_578_6,
                b1: -1.823_173_333_389_157,
                b2: 0.911_586_666_694_578_6,
                a1: -1.8153410800793885,
                a2: 0.831_005_586_698_925_5,
            },
            &[
                (100.0, -40.025013656939),
                (1_000.0, -3.010300105292),
                (4_000.0, -0.015520876854),
            ],
        );
        check_vector(
            48_000,
            ParamFilter {
                kind: ParamFilterKind::Notch,
                frequency: 1_000.0,
                q: 4.0,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 0.9839461568496084,
                b1: -1.951_056_722_154_107,
                b2: 0.9839461568496084,
                a1: -1.951_056_722_154_107,
                a2: 0.967_892_313_699_216_9,
            },
            &[(500.0, -0.118573671854), (2_000.0, -0.117323299171)],
        );
        check_vector(
            44_100,
            ParamFilter {
                kind: ParamFilterKind::Peak,
                frequency: 1_000.0,
                gain: 6.0,
                q: 1.0,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 1.0476300262002127,
                b1: -1.8849912524567818,
                b2: 0.856_656_460_922_125_7,
                a1: -1.8849912524567818,
                a2: 0.904_286_487_122_338_3,
            },
            &[(1_000.0, 6.0)],
        );
        check_vector(
            96_000,
            ParamFilter {
                kind: ParamFilterKind::Peak,
                frequency: 1_000.0,
                gain: 6.0,
                q: 1.0,
                ..ParamFilter::default()
            },
            Biquad {
                b0: 1.0225198963229445,
                b1: -1.950_560_546_420_164,
                b2: 0.932_225_910_919_543_8,
                a1: -1.950_560_546_420_164,
                a2: 0.954_745_807_242_488_4,
            },
            &[(1_000.0, 6.0), (5_000.0, 0.262541164210)],
        );
    }

    #[test]
    fn cascade_response_is_sum_of_sections_and_matches_complex_product() {
        let mut curve = ParamEq::default();
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::Peak,
            frequency: 105.0,
            gain: -3.1,
            q: 0.70,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::LowShelf,
            frequency: 200.0,
            gain: 5.5,
            q: std::f32::consts::FRAC_1_SQRT_2,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::HighShelf,
            frequency: 8_000.0,
            gain: -2.0,
            q: 0.707,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::HighPass,
            frequency: 30.0,
            q: 0.71,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            enabled: false,
            kind: ParamFilterKind::Peak,
            frequency: 1_000.0,
            gain: 12.0,
            ..ParamFilter::default()
        }));
        assert!(curve.push(ParamFilter {
            kind: ParamFilterKind::LowShelf,
            frequency: 500.0,
            gain: 0.0,
            ..ParamFilter::default()
        }));

        let freqs = [30.0_f32, 105.0, 500.0, 1_000.0, 4_000.0, 12_000.0];
        for rate in [44_100, 48_000, 96_000] {
            let sections = curve
                .as_slice()
                .iter()
                .filter_map(|filter| filter_biquad(*filter, rate))
                .collect::<Vec<_>>();
            assert_eq!(sections.len(), 4);
            let mut batch = [0.0; 6];
            parametric_response_db(&curve, rate, &freqs, &mut batch);
            assert_eq!(batch, freqs.map(|f| parametric_gain_db(&curve, rate, f)));
            for &frequency in &freqs {
                let mut response = (1.0_f64, 0.0_f64);
                for &section in &sections {
                    let section_response = direct_response(section, rate, frequency);
                    response = (
                        response.0 * section_response.0 - response.1 * section_response.1,
                        response.0 * section_response.1 + response.1 * section_response.0,
                    );
                }
                let direct_db = 20.0 * response.0.hypot(response.1).log10();
                let section_sum = sections
                    .iter()
                    .map(|section| section.magnitude_db(rate, frequency))
                    .sum::<f64>();
                assert!(
                    (direct_db - section_sum).abs() < 1e-9,
                    "{rate} Hz, {frequency} Hz: direct {direct_db}, sum {section_sum}"
                );
                let curve_db = f64::from(parametric_gain_db(&curve, rate, frequency));
                assert!(
                    (curve_db - direct_db).abs() < 1e-4,
                    "{rate} Hz, {frequency} Hz: curve {curve_db}, direct {direct_db}"
                );
            }
        }

        let mut out = [123.0_f32; 7];
        parametric_response_db(&curve, 48_000, &freqs, &mut out);
        for (frequency, slot) in freqs.iter().zip(out.iter()) {
            assert_eq!(*slot, parametric_gain_db(&curve, 48_000, *frequency));
        }
        assert_eq!(out[freqs.len()], 123.0);
    }

    #[test]
    fn automatic_preamp_covers_resonant_shelves_and_pass_filters_at_all_rates() {
        let filters = [
            ParamFilter {
                kind: ParamFilterKind::LowShelf,
                frequency: 1_000.0,
                gain: -12.0,
                q: 20.0,
                ..ParamFilter::default()
            },
            ParamFilter {
                kind: ParamFilterKind::HighShelf,
                frequency: 1_000.0,
                gain: 12.0,
                q: 20.0,
                ..ParamFilter::default()
            },
            ParamFilter {
                kind: ParamFilterKind::HighShelf,
                frequency: 1_000.0,
                gain: -12.0,
                q: 20.0,
                ..ParamFilter::default()
            },
            ParamFilter {
                kind: ParamFilterKind::LowPass,
                frequency: 1_000.0,
                q: 20.0,
                ..ParamFilter::default()
            },
            ParamFilter {
                kind: ParamFilterKind::HighPass,
                frequency: 1_000.0,
                q: 20.0,
                ..ParamFilter::default()
            },
        ];
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let nyquist = rate as f32 * 0.5;
            let highest = (nyquist * 0.999).min(EQ_PARAM_FREQ_MAX);
            for &filter in &filters {
                let mut curve = ParamEq::default();
                assert!(curve.push(filter));
                let preamp = parametric_auto_preamp_db_for_rate(&curve, rate);
                assert!(preamp < -15.0, "{filter:?} at {rate}: preamp {preamp}");
                let worst_rate = parametric_auto_preamp_db(&curve);
                assert!(
                    worst_rate <= preamp,
                    "{filter:?} at {rate}: shared preamp {worst_rate} > {preamp}"
                );

                const STEPS: usize = 400;
                for step in 0..STEPS {
                    let fraction = step as f32 / (STEPS - 1) as f32;
                    let frequency =
                        EQ_PARAM_FREQ_MIN * (highest / EQ_PARAM_FREQ_MIN).powf(fraction);
                    let gain = parametric_gain_db(&curve, rate, frequency) + preamp;
                    assert!(
                        gain <= 0.05,
                        "{filter:?} at {rate} Hz, {frequency} Hz: {gain} dB after preamp"
                    );
                }
                for ratio in [
                    0.5_f32,
                    std::f32::consts::FRAC_1_SQRT_2,
                    0.94,
                    0.99,
                    1.0,
                    1.01,
                    1.06,
                    std::f32::consts::SQRT_2,
                    2.0,
                ] {
                    let frequency = filter.frequency * ratio;
                    if frequency > 0.0 && frequency < nyquist {
                        let gain = parametric_gain_db(&curve, rate, frequency) + preamp;
                        assert!(
                            gain <= 0.05,
                            "{filter:?} at {rate} Hz, {frequency} Hz: {gain} dB after preamp"
                        );
                    }
                }
            }
        }
    }

    fn check_vector(rate: u32, filter: ParamFilter, expected: Biquad, responses: &[(f32, f64)]) {
        let section = filter_biquad(filter, rate).expect("biquad section");
        for (name, actual, wanted) in [
            ("b0", section.b0, expected.b0),
            ("b1", section.b1, expected.b1),
            ("b2", section.b2, expected.b2),
            ("a1", section.a1, expected.a1),
            ("a2", section.a2, expected.a2),
        ] {
            assert!(
                (actual - wanted).abs() < 1e-9,
                "{:?} at {rate} Hz: {name} {actual} != {wanted}",
                filter.kind
            );
        }
        for &(frequency, wanted) in responses {
            let actual = section.magnitude_db(rate, frequency);
            assert!(
                (actual - wanted).abs() < 1e-6,
                "{:?} at {rate} Hz, {frequency} Hz: {actual} != {wanted}",
                filter.kind
            );
        }
    }

    fn direct_response(section: Biquad, rate: u32, frequency: f32) -> (f64, f64) {
        let turn = std::f64::consts::TAU * f64::from(frequency) / f64::from(rate);
        let (sin, cos) = turn.sin_cos();
        let sin2 = 2.0 * sin * cos;
        let cos2 = cos * cos - sin * sin;
        let num_re = section.b0 + section.b1 * cos + section.b2 * cos2;
        let num_im = -section.b1 * sin - section.b2 * sin2;
        let den_re = 1.0 + section.a1 * cos + section.a2 * cos2;
        let den_im = -section.a1 * sin - section.a2 * sin2;
        let den_sq = den_re * den_re + den_im * den_im;
        (
            (num_re * den_re + num_im * den_im) / den_sq,
            (num_im * den_re - num_re * den_im) / den_sq,
        )
    }
}
