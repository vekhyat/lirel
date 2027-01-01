//! Pure-Rust DSP analyzer for AutoMix transitions.
//!
//! Inspects Track A's trailing window and Track B's leading window to:
//! - measure short-time RMS energy envelopes (outro decay & intro onset detection),
//! - estimate tempo (BPM) and beat phase via onset-flux autocorrelation,
//! - choose an adaptive 3–10 s beat-aligned bass-swap blend when tempos are compatible,
//!   or fall back cleanly to an energy-matched smooth equal-power crossfade when tempos
//!   diverge or passages are quiet, classical, or spoken-word.

pub mod plan;
pub(crate) mod render;
mod stretch;

const FULL_SCALE: f64 = 2_147_483_648.0;
const MIN_DB: f64 = -96.0;
/// Threshold below which Track A's outro is considered decaying out.
const OUTRO_DECAY_DB: f64 = -28.0;
/// Threshold below which audio is treated as dead silence at track boundaries.
const SILENCE_DB: f64 = -48.0;
/// Threshold above which Track B's musical intro has begun.
const INTRO_ONSET_DB: f64 = -42.0;
/// Quiet / sparse passage RMS threshold below which bass-swap beat-matching backs off.
const QUIET_PASSAGE_DB: f64 = -34.0;
/// Maximum relative tempo difference for beat-matched AutoMix (3%).
const MAX_TEMPO_DIFF_RATIO: f64 = 0.03;
/// Most a beat-matched PCM fallback may drift apart over an overlap without stretching.
const MAX_BEAT_DRIFT_BEATS: f64 = 0.25;
/// Minimum autocorrelation confidence to treat a track as rhythmically beat-driven.
const MIN_TEMPO_CONFIDENCE: f64 = 0.22;
/// Minimum contextual beat trust after checking energy coverage and grid hits.
const MIN_BEAT_TRUST: f64 = 0.20;
/// Minimum share of beat-grid positions that must carry an onset.
const MIN_BEAT_HITS: f64 = 0.35;
/// Minimum share of the bounded analysis window that must contain audible music.
const MIN_ACTIVE_RATIO: f64 = 0.55;
/// Accent contrast needed before a detected 4/4 downbeat is trusted over any beat.
const MIN_DOWNBEAT_STRENGTH: f64 = 0.15;
/// Adaptive AutoMix overlap window bounds in seconds.
pub const AUTOMIX_MIN_SECS: f64 = 3.0;
pub const AUTOMIX_MAX_SECS: f64 = 10.0;
/// Maximum trailing/leading lookahead window in seconds buffered for AutoMix analysis.
pub const AUTOMIX_ANALYSIS_SECS: f64 = 12.0;
/// Maximum leading silence skipped on Track B (seconds).
const MAX_INTRO_SKIP_SECS: f64 = 4.0;
/// Tempo search bounds in BPM, wide enough to keep half/double-time pairs in view.
const MIN_BPM: f64 = 55.0;
const MAX_BPM: f64 = 190.0;
/// Onset envelope sample rate in Hz (10 ms hop).
const ONSET_HZ: f64 = 100.0;

/// Tempo and beat-grid estimate from onset-flux autocorrelation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TempoEstimate {
    pub bpm: f64,
    /// Normalized peak prominence in `0.0..=1.0`.
    pub confidence: f64,
    /// Frame offset of the strongest beat-grid phase from the start of the analyzed window.
    pub phase_frames: usize,
}

/// Contextual rhythm analysis over the bounded transition window: tempo plus
/// energy coverage, beat-grid hit rate, and a detected 4/4 downbeat phase.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RhythmContext {
    tempo: TempoEstimate,
    trust: f64,
    downbeat: usize,
    downbeat_strength: f64,
    beat_ratio: f64,
    active_ratio: f64,
}

/// Bounded high-passed onset curve shared by tempo and contextual rhythm measurements.
struct OnsetCurve {
    centered: Vec<f64>,
    levels_db: Vec<f64>,
    hop: usize,
}

/// Matching pulse geometry for equal, half-time, or double-time tempo pairs.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PulseMatch {
    a_step: usize,
    b_step: usize,
    pulse_frames_a: f64,
    pulse_frames_b: f64,
    pulse_secs: f64,
}

/// Summary of Track A's outro energy profile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutroAnalysis {
    /// Trailing dead-silence frames at the end of `tail_a` that may be trimmed.
    pub trailing_silence_frames: usize,
    /// Frame offset inside `tail_a` where the outro drops below [`OUTRO_DECAY_DB`].
    pub decay_start_frame: usize,
    /// Representative active body level of `tail_a` in dBFS.
    pub body_rms_db: f64,
    /// RMS level of the final 150 ms of `tail_a` in dBFS.
    pub end_rms_db: f64,
}

/// Summary of Track B's intro energy profile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IntroAnalysis {
    /// Leading dead-silence frames to skip at the start of Track B.
    pub skip_frames: usize,
    /// Representative active body level of `head_b` in dBFS.
    pub body_rms_db: f64,
    /// RMS level of the first 150 ms of `head_b` in dBFS.
    pub start_rms_db: f64,
}

/// Concrete transition geometry produced by [`plan_transition`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoMixPlan {
    /// Frame offset inside `tail_a` where crossfading begins (frames before this play dry).
    pub a_fade_start_in_tail: usize,
    /// Overlap length in Track A's frame rate. `0` means gapless stitching.
    pub overlap_frames_a: usize,
    /// Trailing frames discarded from the very end of `tail_a` (dead silence / post-fade).
    pub a_trim_end_frames: usize,
    /// Leading silent frames skipped at the start of Track B (in Track B's frame rate).
    pub b_intro_skip_frames: usize,
    /// Whether to apply smooth low-end bass-swap crossover during the overlap.
    pub bass_swap: bool,
    /// Whether Track A and Track B had compatible tempos and were beat-aligned.
    pub beat_matched: bool,
    pub tempo_a: Option<TempoEstimate>,
    pub tempo_b: Option<TempoEstimate>,
}

/// Computes short-time RMS energy in dBFS for mono-summed `samples` with `hop_frames` step
/// and `win_frames` window length.
pub fn rms_envelope_db(
    samples: &[i32],
    channels: usize,
    win_frames: usize,
    hop_frames: usize,
) -> Vec<f64> {
    if channels == 0 || win_frames == 0 || hop_frames == 0 {
        return Vec::new();
    }
    let total_frames = samples.len() / channels;
    if total_frames == 0 {
        return Vec::new();
    }
    let mut env = Vec::with_capacity(total_frames / hop_frames + 1);
    let inv_ch = 1.0 / (channels as f64);
    let mut start = 0usize;
    while start < total_frames {
        let end = (start + win_frames).min(total_frames);
        let count = end - start;
        let mut sum_sq = 0.0_f64;
        for f in start..end {
            let base = f * channels;
            let mut mono = 0.0_f64;
            for c in 0..channels {
                mono += f64::from(samples[base + c]) / FULL_SCALE;
            }
            mono *= inv_ch;
            sum_sq += mono * mono;
        }
        let rms = (sum_sq / count as f64).sqrt();
        env.push(linear_to_db(rms));
        if end == total_frames {
            break;
        }
        start += hop_frames;
    }
    env
}

fn linear_to_db(rms: f64) -> f64 {
    if rms <= 1e-5 {
        MIN_DB
    } else {
        (20.0 * rms.log10()).clamp(MIN_DB, 0.0)
    }
}

fn slice_rms_db(samples: &[i32], channels: usize, start_frame: usize, end_frame: usize) -> f64 {
    if channels == 0 || end_frame <= start_frame {
        return MIN_DB;
    }
    let total = samples.len() / channels;
    let start = start_frame.min(total);
    let end = end_frame.min(total);
    if end <= start {
        return MIN_DB;
    }
    let inv_ch = 1.0 / channels as f64;
    let mut sum_sq = 0.0_f64;
    for f in start..end {
        let base = f * channels;
        let mut mono = 0.0_f64;
        for c in 0..channels {
            mono += f64::from(samples[base + c]) / FULL_SCALE;
        }
        mono *= inv_ch;
        sum_sq += mono * mono;
    }
    linear_to_db((sum_sq / (end - start) as f64).sqrt())
}

fn percentile_db(env: &[f64], p: f64) -> f64 {
    if env.is_empty() {
        return MIN_DB;
    }
    let mut sorted = env.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx]
}

/// Analyzes Track A's trailing window to locate trailing silence and outro energy decay.
pub fn analyze_outro(tail_a: &[i32], rate_a: u32, channels: usize) -> OutroAnalysis {
    let total_frames = tail_a.len().checked_div(channels).unwrap_or(0);
    if total_frames == 0 || rate_a == 0 {
        return OutroAnalysis {
            trailing_silence_frames: 0,
            decay_start_frame: 0,
            body_rms_db: MIN_DB,
            end_rms_db: MIN_DB,
        };
    }
    let hop = ((rate_a as usize) / 40).max(1); // 25 ms
    let win = (hop * 2).max(1); // 50 ms
    let env = rms_envelope_db(tail_a, channels, win, hop);
    let tail_edge = ((rate_a as usize) * 150 / 1000).max(1);
    let end_rms_db = slice_rms_db(
        tail_a,
        channels,
        total_frames.saturating_sub(tail_edge),
        total_frames,
    );

    // Find last non-silent frame block.
    let last_active_block = env.iter().rposition(|&db| db > SILENCE_DB);
    let active_end_frame = match last_active_block {
        Some(idx) if idx + 1 == env.len() => total_frames,
        Some(idx) => (idx * hop + win).min(total_frames),
        None => total_frames,
    };
    let max_trim = total_frames.saturating_sub((rate_a as usize / 10).max(1));
    let trailing_silence_frames = total_frames.saturating_sub(active_end_frame).min(max_trim);
    let active_len = total_frames.saturating_sub(trailing_silence_frames);
    let body_rms_db = slice_rms_db(tail_a, channels, 0, active_len).max(percentile_db(&env, 0.70));

    // Locate where the outro decays below OUTRO_DECAY_DB (or 10 dB below body level for quiet masters).
    let decay_thresh = OUTRO_DECAY_DB.min(body_rms_db - 8.0);
    let active_blocks = last_active_block.map_or(env.len(), |i| i + 1);
    let mut decay_block = active_blocks;
    for i in (0..active_blocks).rev() {
        if env[i] > decay_thresh {
            decay_block = i + 1;
            break;
        }
        decay_block = i;
    }
    let decay_start_frame =
        (decay_block * hop).min(total_frames.saturating_sub(trailing_silence_frames));

    OutroAnalysis {
        trailing_silence_frames,
        decay_start_frame,
        body_rms_db,
        end_rms_db,
    }
}

/// Analyzes Track B's leading window to locate the first musical onset and skip dead silence.
pub fn analyze_intro(head_b: &[i32], rate_b: u32, channels: usize) -> IntroAnalysis {
    let total_frames = head_b.len().checked_div(channels).unwrap_or(0);
    if total_frames == 0 || rate_b == 0 {
        return IntroAnalysis {
            skip_frames: 0,
            body_rms_db: MIN_DB,
            start_rms_db: MIN_DB,
        };
    }
    let hop = ((rate_b as usize) / 40).max(1); // 25 ms
    let win = (hop * 2).max(1); // 50 ms
    let env = rms_envelope_db(head_b, channels, win, hop);
    let head_edge = ((rate_b as usize) * 150 / 1000).max(1);
    let start_rms_db = slice_rms_db(head_b, channels, 0, head_edge.min(total_frames));

    let first_onset = env.iter().position(|&db| db > INTRO_ONSET_DB);
    let raw_skip = match first_onset {
        Some(idx) => {
            let backoff = (rate_b as usize * 15) / 1000; // preserve 15 ms pre-attack
            (idx * hop).saturating_sub(backoff)
        }
        None => 0,
    };
    let max_skip = ((MAX_INTRO_SKIP_SECS * f64::from(rate_b)) as usize).min(total_frames / 3);
    let skip_frames = raw_skip.min(max_skip);
    let body_rms_db =
        slice_rms_db(head_b, channels, skip_frames, total_frames).max(percentile_db(&env, 0.70));

    IntroAnalysis {
        skip_frames,
        body_rms_db,
        start_rms_db,
    }
}

/// Builds the bounded 100 Hz high-passed onset curve used for tempo and trust analysis.
fn onset_curve(samples: &[i32], rate: u32, channels: usize) -> Option<OnsetCurve> {
    if channels == 0 || rate < 8_000 {
        return None;
    }
    let total_frames = samples.len() / channels;
    let hop = ((f64::from(rate) / ONSET_HZ).round() as usize).max(1);
    let n_frames = total_frames / hop;
    let max_lag = (60.0 * ONSET_HZ / MIN_BPM).ceil() as usize;
    if n_frames < max_lag * 2 + 8 {
        return None;
    }

    // Build 100 Hz high-passed RMS energy curve.
    let hp_alpha = (-2.0 * std::f64::consts::PI * 60.0 / f64::from(rate)).exp();
    let inv_ch = 1.0 / channels as f64;
    let mut prev_in = 0.0_f64;
    let mut prev_hp = 0.0_f64;
    let mut log_energy = Vec::with_capacity(n_frames);
    let mut levels_db = Vec::with_capacity(n_frames);
    for k in 0..n_frames {
        let start = k * hop;
        let end = start + hop;
        let mut sum_sq = 0.0_f64;
        for f in start..end {
            let base = f * channels;
            let mut mono = 0.0_f64;
            for c in 0..channels {
                mono += f64::from(samples[base + c]) / FULL_SCALE;
            }
            mono *= inv_ch;
            let hp = hp_alpha * (prev_hp + mono - prev_in);
            prev_in = mono;
            prev_hp = hp;
            sum_sq += hp * hp;
        }
        let rms = (sum_sq / hop as f64).sqrt();
        log_energy.push((1.0 + 25.0 * rms).ln());
        levels_db.push(linear_to_db(rms));
    }

    // Half-wave rectified onset flux (positive energy increases).
    let mut flux = vec![0.0_f64; n_frames];
    for k in 1..n_frames {
        flux[k] = (log_energy[k] - log_energy[k - 1]).max(0.0);
    }

    // Subtract local moving average (over ~0.5 s) so steady tones yield zero flux.
    let local_rad = 25usize;
    let mut prefix = vec![0.0_f64; n_frames + 1];
    for k in 0..n_frames {
        prefix[k + 1] = prefix[k] + flux[k];
    }
    let mut centered = vec![0.0_f64; n_frames];
    let mut energy = 0.0_f64;
    for k in 0..n_frames {
        let lo = k.saturating_sub(local_rad);
        let hi = (k + local_rad + 1).min(n_frames);
        let local_mean = (prefix[hi] - prefix[lo]) / (hi - lo) as f64;
        let v = (flux[k] - local_mean).max(0.0);
        centered[k] = v;
        energy += v * v;
    }
    if energy < 1e-8 {
        return None;
    }
    Some(OnsetCurve {
        centered,
        levels_db,
        hop,
    })
}

/// Estimates tempo (BPM), rhythmic confidence, and beat-grid phase from PCM using a
/// lightweight high-passed onset-flux autocorrelation.
pub fn estimate_tempo(samples: &[i32], rate: u32, channels: usize) -> Option<TempoEstimate> {
    let curve = onset_curve(samples, rate, channels)?;
    Some(estimate_tempo_from_curve(&curve))
}

fn estimate_tempo_from_curve(curve: &OnsetCurve) -> TempoEstimate {
    let centered = &curve.centered;
    let n_frames = centered.len();
    let hop = curve.hop;
    let min_lag = ((60.0 * ONSET_HZ / MAX_BPM).floor() as usize).max(1);
    let max_lag = (60.0 * ONSET_HZ / MIN_BPM).ceil() as usize;

    // Normalized autocorrelation across [min_lag..=max_lag] with harmonic reinforcement
    // and gentle perceptual prior centered near 118 BPM.
    let acf_at = |lag: usize| -> f64 {
        if lag >= n_frames {
            return 0.0;
        }
        let n = n_frames - lag;
        let mut dot = 0.0_f64;
        let mut norm_a = 0.0_f64;
        let mut norm_b = 0.0_f64;
        for i in 0..n {
            let a = centered[i];
            let b = centered[i + lag];
            dot += a * b;
            norm_a += a * a;
            norm_b += b * b;
        }
        let denom = (norm_a * norm_b).sqrt();
        if denom < 1e-12 { 0.0 } else { dot / denom }
    };

    let mut raw_acf = vec![0.0_f64; max_lag + 1];
    let mut scores = vec![0.0_f64; max_lag + 1];
    let mut best_lag = min_lag;
    let mut best_score = -1.0_f64;
    let mut sum_raw = 0.0_f64;
    let mut count = 0usize;

    for lag in min_lag..=max_lag {
        let r1 = acf_at(lag);
        raw_acf[lag] = r1;
        sum_raw += r1;
        count += 1;
        let r2 = if lag * 2 < n_frames - 4 {
            acf_at(lag * 2)
        } else {
            r1
        };
        let bpm = 60.0 * ONSET_HZ / lag as f64;
        // Soft Gaussian log-tempo preference centered at 118 BPM (avoids half/double ambiguity).
        let oct_dist = (bpm / 118.0).log2();
        let prior = 0.85 + 0.15 * (-0.5 * (oct_dist / 0.65).powi(2)).exp();
        let score = (0.75 * r1 + 0.25 * r2) * prior;
        scores[lag] = score;
        if score > best_score {
            best_score = score;
            best_lag = lag;
        }
    }

    let mean_raw = if count > 0 {
        sum_raw / count as f64
    } else {
        0.0
    };
    let peak_raw = raw_acf[best_lag];
    let confidence = (peak_raw - mean_raw).clamp(0.0, 1.0);

    // Parabolic refinement around `best_lag` for sub-10ms BPM accuracy.
    let refined_lag = if best_lag > min_lag && best_lag < max_lag {
        let y0 = raw_acf[best_lag - 1];
        let y1 = raw_acf[best_lag];
        let y2 = raw_acf[best_lag + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-12 {
            let shift = (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5);
            best_lag as f64 + shift
        } else {
            best_lag as f64
        }
    } else {
        best_lag as f64
    };
    let bpm = (60.0 * ONSET_HZ / refined_lag).clamp(MIN_BPM, MAX_BPM);

    // Find strongest beat-grid phase modulo `refined_lag`.
    let period_steps = refined_lag.round().max(1.0) as usize;
    let mut best_phase_step = 0usize;
    let mut best_phase_sum = -1.0_f64;
    for phi in 0..period_steps {
        let mut s = 0.0_f64;
        let mut k = 0usize;
        loop {
            let idx = (phi as f64 + k as f64 * refined_lag).round() as usize;
            if idx >= n_frames {
                break;
            }
            // Small ±1 window captures transient jitter around the beat grid.
            let lo = idx.saturating_sub(1);
            let hi = (idx + 1).min(n_frames - 1);
            s += centered[lo..=hi].iter().copied().fold(0.0_f64, f64::max);
            k += 1;
        }
        if s > best_phase_sum {
            best_phase_sum = s;
            best_phase_step = phi;
        }
    }

    TempoEstimate {
        bpm,
        confidence,
        phase_frames: best_phase_step * hop,
    }
}

/// Share of sliding 1.5 s windows in the bounded analysis window that contain audible music.
/// Long dead gaps lower trust even when the surviving section has a clean pulse.
fn active_coverage(levels_db: &[f64]) -> f64 {
    if levels_db.is_empty() {
        return 0.0;
    }
    let win = ((1.5 * ONSET_HZ).round() as usize).max(1);
    if levels_db.len() <= win {
        return if levels_db.iter().any(|&db| db > SILENCE_DB) {
            1.0
        } else {
            0.0
        };
    }
    let stride = ((0.5 * ONSET_HZ).round() as usize).max(1);
    let mut active = 0usize;
    let mut total = 0usize;
    let mut start = 0usize;
    while start + win <= levels_db.len() {
        if levels_db[start..start + win]
            .iter()
            .any(|&db| db > SILENCE_DB)
        {
            active += 1;
        }
        total += 1;
        start += stride;
    }
    if total == 0 {
        0.0
    } else {
        active as f64 / total as f64
    }
}

/// Contextual rhythm measurement over the same bounded window as [`estimate_tempo`].
fn analyze_rhythm(samples: &[i32], rate: u32, channels: usize) -> Option<RhythmContext> {
    let curve = onset_curve(samples, rate, channels)?;
    let tempo = estimate_tempo_from_curve(&curve);
    let n_frames = curve.centered.len();
    let step_frames = curve.hop as f64;
    let beat_frames = (60.0 / tempo.bpm * f64::from(rate)).max(1.0);
    let period_steps = (beat_frames / step_frames).max(1.0);
    let phase_steps = tempo.phase_frames as f64 / step_frames;
    let mean_onset = curve.centered.iter().sum::<f64>() / n_frames as f64;
    let hit_threshold = mean_onset * 1.15;

    let mut strengths = Vec::new();
    let mut hits = 0usize;
    let mut k = 0usize;
    loop {
        let idx = (phase_steps + k as f64 * period_steps).round();
        if idx < 0.0 || idx >= n_frames as f64 {
            break;
        }
        let center = idx as usize;
        let lo = center.saturating_sub(1);
        let hi = (center + 1).min(n_frames - 1);
        let strength = curve.centered[lo..=hi]
            .iter()
            .copied()
            .fold(0.0_f64, f64::max);
        strengths.push(strength);
        if strength > hit_threshold && strength > 1e-6 {
            hits += 1;
        }
        k += 1;
    }
    let expected = strengths.len();
    let beat_ratio = if expected == 0 {
        0.0
    } else {
        hits as f64 / expected as f64
    };

    // A 4/4 downbeat should carry more accent than the average beat. Fold the beat
    // strengths over four residues so a noisy or unaccented rhythm stays neutral.
    let mut accent = [0.0_f64; 4];
    for (index, &strength) in strengths.iter().enumerate() {
        accent[index % 4] += strength;
    }
    let mut downbeat = 0usize;
    let mut max_accent = 0.0_f64;
    for (residue, &sum) in accent.iter().enumerate() {
        if sum > max_accent {
            max_accent = sum;
            downbeat = residue;
        }
    }
    let total_accent: f64 = accent.iter().sum();
    let mut downbeat_strength = if total_accent > 1e-9 {
        ((max_accent - total_accent / 4.0) / max_accent).clamp(0.0, 1.0)
    } else {
        0.0
    };
    if expected < 8 {
        downbeat_strength = 0.0;
        downbeat = 0;
    }

    let active_ratio = active_coverage(&curve.levels_db);
    let confidence = tempo.confidence.clamp(0.0, 1.0);
    let trust = confidence * (0.35 + 0.65 * beat_ratio) * (0.40 + 0.60 * active_ratio);
    Some(RhythmContext {
        tempo,
        trust,
        downbeat,
        downbeat_strength,
        beat_ratio,
        active_ratio,
    })
}

fn rhythm_beat_frames(ctx: &RhythmContext, rate: u32) -> f64 {
    (60.0 / ctx.tempo.bpm * f64::from(rate)).max(1.0)
}

fn rhythm_downbeat_frames(ctx: &RhythmContext, rate: u32) -> f64 {
    let beat = rhythm_beat_frames(ctx, rate);
    (ctx.tempo.phase_frames as f64 + ctx.downbeat as f64 * beat).rem_euclid(4.0 * beat)
}

fn lcm(a: usize, b: usize) -> usize {
    if a == 0 || b == 0 {
        return 0;
    }
    let (mut x, mut y) = (a, b);
    while y != 0 {
        let rem = x % y;
        x = y;
        y = rem;
    }
    a / x * b
}

/// Cumulative beat drift over an overlap without time stretching, measured in beats.
fn pulse_drift_beats(overlap_frames: usize, pulse: &PulseMatch) -> f64 {
    let a = pulse.pulse_frames_a.max(1.0);
    let b = pulse.pulse_frames_b.max(1.0);
    let mismatch = (a - b).abs() / a.max(b);
    (overlap_frames as f64 / a) * mismatch
}

/// Chooses a bar-aligned beat-matched overlap whose cumulative drift stays bounded.
fn beat_overlap_frames(
    pulse: &PulseMatch,
    min_overlap: usize,
    hard_max: usize,
    rate: u32,
) -> Option<usize> {
    if min_overlap == 0 || min_overlap > hard_max {
        return None;
    }
    let common_bar_pulses = lcm(
        (4 / pulse.a_step.max(1)).max(1),
        (4 / pulse.b_step.max(1)).max(1),
    )
    .max(1);
    let common_bar_frames = common_bar_pulses as f64 * pulse.pulse_frames_a;
    for pulses in [16usize, 8] {
        let target_secs = pulses as f64 * pulse.pulse_secs;
        let mut overlap =
            ((target_secs * f64::from(rate)).round() as usize).clamp(min_overlap, hard_max);
        if common_bar_frames >= 1.0 {
            let units = (overlap as f64 / common_bar_frames).floor();
            if units >= 1.0 {
                let rounded = (units * common_bar_frames).round() as usize;
                if rounded >= min_overlap {
                    overlap = rounded.min(hard_max);
                }
            }
        }
        if pulse_drift_beats(overlap, pulse) <= MAX_BEAT_DRIFT_BEATS {
            return Some(overlap);
        }
    }
    None
}

/// Matching pulse geometry for equal, half-time, or double-time tempo pairs.
fn match_pulses(a: &RhythmContext, b: &RhythmContext, rate: u32) -> Option<PulseMatch> {
    let beat_a = rhythm_beat_frames(a, rate);
    let beat_b = rhythm_beat_frames(b, rate);
    let mut best: Option<(f64, usize, usize)> = None;
    for (a_step, b_step) in [(1usize, 1usize), (2, 1), (1, 2)] {
        let pulse_a = beat_a * a_step as f64;
        let pulse_b = beat_b * b_step as f64;
        let diff = (pulse_a - pulse_b).abs() / pulse_a.max(pulse_b).max(1.0);
        if diff <= MAX_TEMPO_DIFF_RATIO && best.is_none_or(|(best_diff, _, _)| diff < best_diff) {
            best = Some((diff, a_step, b_step));
        }
    }
    let (_, a_step, b_step) = best?;
    let pulse_frames_a = beat_a * a_step as f64;
    let pulse_frames_b = beat_b * b_step as f64;
    Some(PulseMatch {
        a_step,
        b_step,
        pulse_frames_a,
        pulse_frames_b,
        pulse_secs: 0.5 * (pulse_frames_a + pulse_frames_b) / f64::from(rate),
    })
}

/// Returns the shared reference BPM when `bpm_a` and `bpm_b` are compatible within
/// [`MAX_TEMPO_DIFF_RATIO`] (including 2:1 / 1:2 half- and double-time matches).
pub fn compatible_tempo(bpm_a: f64, bpm_b: f64) -> Option<f64> {
    if bpm_a <= 0.0 || bpm_b <= 0.0 {
        return None;
    }
    for candidate_b in [bpm_b, bpm_b * 2.0, bpm_b * 0.5] {
        let max_bpm = bpm_a.max(candidate_b);
        if (bpm_a - candidate_b).abs() / max_bpm <= MAX_TEMPO_DIFF_RATIO {
            return Some(0.5 * (bpm_a + candidate_b));
        }
    }
    None
}

/// Plans an AutoMix transition between Track A's trailing PCM (`tail_a`) and Track B's
/// leading PCM (`head_b`).
#[allow(clippy::too_many_arguments)]
pub fn plan_transition(
    tail_a: &[i32],
    total_a_frames: usize,
    head_b: &[i32],
    rate: u32,
    total_b_frames: Option<usize>,
    channels: usize,
    same_album: bool,
) -> AutoMixPlan {
    let tail_frames = tail_a.len().checked_div(channels).unwrap_or(0);
    let head_frames_b = head_b.len().checked_div(channels).unwrap_or(0);
    if tail_frames == 0 || head_frames_b == 0 || rate == 0 || channels == 0 {
        return AutoMixPlan {
            a_fade_start_in_tail: tail_frames,
            overlap_frames_a: 0,
            a_trim_end_frames: 0,
            b_intro_skip_frames: 0,
            bass_swap: false,
            beat_matched: false,
            tempo_a: None,
            tempo_b: None,
        };
    }

    // Always preserve bit-exact gapless transitions on sequential tracks from the same album
    // (even when edges fade below -24 dB or have short quiet tails).
    if same_album {
        return AutoMixPlan {
            a_fade_start_in_tail: tail_frames,
            overlap_frames_a: 0,
            a_trim_end_frames: 0,
            b_intro_skip_frames: 0,
            bass_swap: false,
            beat_matched: false,
            tempo_a: None,
            tempo_b: None,
        };
    }

    let outro = analyze_outro(tail_a, rate, channels);
    let intro = analyze_intro(head_b, rate, channels);

    let a_active_end = tail_frames.saturating_sub(outro.trailing_silence_frames);
    let b_available_after_skip = head_frames_b.saturating_sub(intro.skip_frames);

    // Never exceed half of Track A or half of Track B.
    let max_a = (total_a_frames / 2).min(a_active_end);
    let max_b = match total_b_frames {
        Some(total_b) => {
            (total_b.saturating_sub(intro.skip_frames) / 2).min(b_available_after_skip)
        }
        None => b_available_after_skip,
    };
    let hard_max_overlap = max_a
        .min(max_b)
        .min((AUTOMIX_MAX_SECS * f64::from(rate)).round() as usize);

    if hard_max_overlap < (rate as usize / 4).max(1) {
        // Tracks are too short for an AutoMix overlap; stitch cleanly after trimming silence.
        return AutoMixPlan {
            a_fade_start_in_tail: a_active_end,
            overlap_frames_a: 0,
            a_trim_end_frames: outro.trailing_silence_frames,
            b_intro_skip_frames: intro.skip_frames,
            bass_swap: false,
            beat_matched: false,
            tempo_a: None,
            tempo_b: None,
        };
    }

    let active_a_slice = &tail_a[..a_active_end * channels];
    let active_b_slice = &head_b[intro.skip_frames * channels..];
    let rhythm_a = analyze_rhythm(active_a_slice, rate, channels);
    let rhythm_b = analyze_rhythm(active_b_slice, rate, channels);
    let tempo_a = rhythm_a.map(|rhythm| rhythm.tempo);
    let tempo_b = rhythm_b.map(|rhythm| rhythm.tempo);

    let energetic = outro.body_rms_db > QUIET_PASSAGE_DB && intro.body_rms_db > QUIET_PASSAGE_DB;
    let matched = match (rhythm_a, rhythm_b) {
        (Some(ra), Some(rb))
            if energetic
                && ra.tempo.confidence >= MIN_TEMPO_CONFIDENCE
                && rb.tempo.confidence >= MIN_TEMPO_CONFIDENCE
                && ra.trust >= MIN_BEAT_TRUST
                && rb.trust >= MIN_BEAT_TRUST
                && ra.beat_ratio >= MIN_BEAT_HITS
                && rb.beat_ratio >= MIN_BEAT_HITS
                && ra.active_ratio >= MIN_ACTIVE_RATIO
                && rb.active_ratio >= MIN_ACTIVE_RATIO =>
        {
            match_pulses(&ra, &rb, rate).map(|pulse| (pulse, ra, rb))
        }
        _ => None,
    };

    let min_overlap_a =
        ((AUTOMIX_MIN_SECS * f64::from(rate)).round() as usize).min(hard_max_overlap);

    if let Some((pulse, ra, rb)) = matched
        && let Some(overlap_frames_a) =
            beat_overlap_frames(&pulse, min_overlap_a, hard_max_overlap, rate)
    {
        // Beat-matched AutoMix: pick an overlap spanning 8 or 16 matched pulses inside 3–10 s,
        // aligned on a shared 4/4 bar grid so the bass swap can land on a bar line, while
        // bounding cumulative drift when the fallback cannot time-stretch.
        let common_bar_pulses = lcm(
            (4 / pulse.a_step.max(1)).max(1),
            (4 / pulse.b_step.max(1)).max(1),
        )
        .max(1);
        let nominal_start = a_active_end.saturating_sub(overlap_frames_a);
        let use_downbeats = ra.downbeat_strength >= MIN_DOWNBEAT_STRENGTH
            && rb.downbeat_strength >= MIN_DOWNBEAT_STRENGTH;
        let phase_a = if use_downbeats {
            rhythm_downbeat_frames(&ra, rate)
        } else {
            ra.tempo.phase_frames as f64
        };
        let phase_b = if use_downbeats {
            rhythm_downbeat_frames(&rb, rate)
        } else {
            rb.tempo.phase_frames as f64
        };
        let average_pulse = 0.5 * (pulse.pulse_frames_a + pulse.pulse_frames_b);
        let period = if use_downbeats {
            common_bar_pulses as f64 * average_pulse
        } else {
            average_pulse
        };
        // Align Track A's phase at `fade_start + b_phase` with Track B's phase grid.
        let base = nominal_start as f64;
        let delta = (base + phase_b - phase_a).rem_euclid(period);
        let aligned_start = if delta <= base + 0.5 {
            (base - delta).round().max(0.0) as usize
        } else {
            nominal_start
        };
        // Trim any extra tail frames past `aligned_start + overlap_frames_a` so Track A
        // finishes smoothly at the exact end of the beat-aligned overlap.
        let a_trim_end_frames = tail_frames.saturating_sub(aligned_start + overlap_frames_a);

        return AutoMixPlan {
            a_fade_start_in_tail: aligned_start,
            overlap_frames_a,
            a_trim_end_frames,
            b_intro_skip_frames: intro.skip_frames,
            bass_swap: true,
            beat_matched: true,
            tempo_a,
            tempo_b,
        };
    }

    // Fallback: energy-matched smooth equal-power crossfade without bass-swap.
    let decay_len = a_active_end.saturating_sub(outro.decay_start_frame);
    let fallback_min = min_overlap_a;
    let fallback_max = ((6.0 * f64::from(rate)).round() as usize).min(hard_max_overlap);
    let target_overlap = if decay_len >= (rate as usize * 2) {
        decay_len.clamp(fallback_min, fallback_max.max(fallback_min))
    } else {
        ((4.0 * f64::from(rate)).round() as usize)
            .clamp(fallback_min, fallback_max.max(fallback_min))
    };
    let overlap_frames_a = target_overlap.min(hard_max_overlap);
    let a_fade_start_in_tail = a_active_end.saturating_sub(overlap_frames_a);

    AutoMixPlan {
        a_fade_start_in_tail,
        overlap_frames_a,
        a_trim_end_frames: outro.trailing_silence_frames,
        b_intro_skip_frames: intro.skip_frames,
        bass_swap: false,
        beat_matched: false,
        tempo_a,
        tempo_b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo_tone(rate: u32, freq: f64, amp: f64, secs: f64) -> Vec<i32> {
        let frames = (f64::from(rate) * secs).round() as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let x = (2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin();
            let s = (x * amp * FULL_SCALE)
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
            out.push(s);
            out.push(s);
        }
        out
    }

    /// Generates a synthetic percussive beat track at `bpm` with a given initial `phase_secs`.
    fn beat_track(rate: u32, bpm: f64, secs: f64, phase_secs: f64, amp: f64) -> Vec<i32> {
        let frames = (f64::from(rate) * secs).round() as usize;
        let period = 60.0 / bpm * f64::from(rate);
        let phase = phase_secs * f64::from(rate);
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 - phase;
            let val = if t < 0.0 {
                0.0
            } else {
                let in_beat = t.rem_euclid(period);
                let dt = in_beat / f64::from(rate);
                // Short percussive kick/snare burst (~45 ms decay).
                let env = (-dt / 0.025).exp();
                let body = (2.0 * std::f64::consts::PI * 140.0 * dt).sin()
                    + 0.4 * (2.0 * std::f64::consts::PI * 620.0 * dt).sin();
                (body * env * amp).clamp(-0.95, 0.95)
            };
            let s = (val * FULL_SCALE).round() as i32;
            out.push(s);
            out.push(s);
        }
        out
    }

    #[test]
    fn outro_decay_and_intro_onset_detect_silence_and_energy_drop() {
        let rate = 44_100;
        // Track A: 4s loud (-6 dBFS), 3s quiet outro (-36 dBFS), 1.5s dead silence.
        let mut tail_a = stereo_tone(rate, 440.0, 0.5, 4.0);
        tail_a.extend(stereo_tone(rate, 440.0, 0.015, 3.0));
        tail_a.extend(vec![0i32; (rate as usize * 3 / 2) * 2]);

        let outro = analyze_outro(&tail_a, rate, 2);
        assert!(
            outro.trailing_silence_frames >= rate as usize,
            "expected >= 1s trailing silence trimmed, got {}",
            outro.trailing_silence_frames
        );
        let decay_secs = outro.decay_start_frame as f64 / f64::from(rate);
        assert!(
            (3.7..=4.3).contains(&decay_secs),
            "expected outro decay near 4.0 s, got {decay_secs:.2} s"
        );

        // Track B: 1.8s dead silence, then full-energy intro.
        let mut head_b = vec![0i32; ((rate as f64 * 1.8) as usize) * 2];
        head_b.extend(stereo_tone(rate, 520.0, 0.45, 5.0));

        let intro = analyze_intro(&head_b, rate, 2);
        let skip_secs = intro.skip_frames as f64 / f64::from(rate);
        assert!(
            (1.65..=1.85).contains(&skip_secs),
            "expected intro skip near 1.8 s, got {skip_secs:.2} s"
        );
    }

    #[test]
    fn tempo_estimation_and_beat_alignment_work_on_compatible_beats() {
        let rate = 44_100;
        // 120 BPM vs 122 BPM (~1.64% apart, inside the strict 3% tolerance).
        let tail_a = beat_track(rate, 120.0, 10.0, 0.0, 0.6);
        let head_b = beat_track(rate, 122.0, 10.0, 0.12, 0.6);

        let ta = estimate_tempo(&tail_a, rate, 2).expect("tempo A");
        let tb = estimate_tempo(&head_b, rate, 2).expect("tempo B");
        assert!(
            (ta.bpm - 120.0).abs() < 3.0,
            "expected ~120 BPM, got {:.1}",
            ta.bpm
        );
        assert!(
            (tb.bpm - 122.0).abs() < 3.0,
            "expected ~122 BPM, got {:.1}",
            tb.bpm
        );
        assert!(
            ta.confidence >= MIN_TEMPO_CONFIDENCE,
            "conf A = {}",
            ta.confidence
        );
        assert!(
            tb.confidence >= MIN_TEMPO_CONFIDENCE,
            "conf B = {}",
            tb.confidence
        );

        let plan = plan_transition(
            &tail_a,
            rate as usize * 180,
            &head_b,
            rate,
            Some(rate as usize * 180),
            2,
            false,
        );
        assert!(plan.beat_matched, "expected beat-matched AutoMix: {plan:?}");
        assert!(plan.bass_swap, "expected bass-swap enabled: {plan:?}");
        let overlap_secs = plan.overlap_frames_a as f64 / f64::from(rate);
        assert!(
            (AUTOMIX_MIN_SECS..=AUTOMIX_MAX_SECS).contains(&overlap_secs),
            "overlap {overlap_secs:.2}s outside 3..=10s"
        );
        // Verify beat phase alignment: Track B's first beat (after intro skip) lands close
        // to Track A's beat grid inside the overlap.
        let plan_ta = plan.tempo_a.expect("plan tempo A");
        let plan_tb = plan.tempo_b.expect("plan tempo B");
        let ref_bpm = compatible_tempo(plan_ta.bpm, plan_tb.bpm).expect("compatible");
        let beat_frames = 60.0 / ref_bpm * f64::from(rate);
        let aligned_pos = plan.a_fade_start_in_tail as f64 + plan_tb.phase_frames as f64;
        let phase_err = (aligned_pos - plan_ta.phase_frames as f64).rem_euclid(beat_frames);
        let dist = phase_err.min(beat_frames - phase_err);
        assert!(
            dist < beat_frames * 0.15,
            "beat alignment error too large: {dist:.1} frames (beat = {beat_frames:.1})"
        );
    }

    #[test]
    fn divergent_tempos_and_quiet_passages_fall_back_to_smooth_crossfade() {
        let rate = 44_100;
        // 80 BPM vs 130 BPM (>15% apart even across half/double-time: 80 vs 130 is 38% apart,
        // 160 vs 130 is 18.8% apart!).
        let tail_a = beat_track(rate, 80.0, 10.0, 0.0, 0.6);
        let head_b = beat_track(rate, 130.0, 10.0, 0.0, 0.6);
        let plan = plan_transition(
            &tail_a,
            rate as usize * 180,
            &head_b,
            rate,
            Some(rate as usize * 180),
            2,
            false,
        );
        assert!(!plan.beat_matched, "divergent tempos should not beat-match");
        assert!(!plan.bass_swap, "divergent tempos should disable bass-swap");
        assert!(plan.overlap_frames_a >= (AUTOMIX_MIN_SECS * f64::from(rate)) as usize - 10);

        // Quiet ambient / classical passage (steady soft tone, no beats).
        let quiet_a = stereo_tone(rate, 261.6, 0.01, 10.0);
        let quiet_b = stereo_tone(rate, 329.6, 0.01, 10.0);
        let quiet_plan = plan_transition(
            &quiet_a,
            rate as usize * 180,
            &quiet_b,
            rate,
            Some(rate as usize * 180),
            2,
            false,
        );
        assert!(!quiet_plan.beat_matched);
        assert!(!quiet_plan.bass_swap);
        assert!(quiet_plan.overlap_frames_a > 0);
    }

    #[test]
    fn tempo_tolerance_rejects_drift_above_three_percent() {
        assert!(compatible_tempo(120.0, 123.0).is_some()); // 2.44%
        assert!(compatible_tempo(120.0, 61.0).is_some()); // 1.64% half-time
        assert!(compatible_tempo(120.0, 125.0).is_none()); // 4.0% > 3%
        assert!(compatible_tempo(120.0, 130.0).is_none()); // 7.7% > 3%

        let rate = 44_100;
        // 120 BPM vs 130 BPM (~7.7% apart): must NOT beat-match under 3% tolerance.
        let tail_a = beat_track(rate, 120.0, 10.0, 0.0, 0.6);
        let head_b = beat_track(rate, 130.0, 10.0, 0.0, 0.6);
        let plan = plan_transition(
            &tail_a,
            rate as usize * 180,
            &head_b,
            rate,
            Some(rate as usize * 180),
            2,
            false,
        );
        assert!(
            !plan.beat_matched,
            "7.7% tempo difference must not beat-match"
        );
        assert!(
            !plan.bass_swap,
            "non-beat-matched fallback must disable bass-swap"
        );
    }

    #[test]
    fn sequential_same_album_tracks_always_stay_gapless_in_automix_even_with_quiet_edges() {
        let rate = 44_100;
        // Loud continuous segue.
        let tail_a = stereo_tone(rate, 440.0, 0.4, 8.0);
        let head_b = stereo_tone(rate, 440.0, 0.4, 8.0);
        let plan = plan_transition(
            &tail_a,
            rate as usize * 180,
            &head_b,
            rate,
            Some(rate as usize * 180),
            2,
            true,
        );
        assert_eq!(plan.overlap_frames_a, 0);
        assert_eq!(plan.b_intro_skip_frames, 0);
        assert_eq!(plan.a_trim_end_frames, 0);

        // Quiet edges well below -24 dB (e.g. -38 dB fade-out + silence + -38 dB intro):
        // must STILL remain bit-exact gapless for sequential same-album tracks!
        let mut quiet_tail_a = stereo_tone(rate, 440.0, 0.012, 6.0);
        quiet_tail_a.extend(vec![0i32; (rate as usize) * 2]);
        let mut quiet_head_b = vec![0i32; (rate as usize) * 2];
        quiet_head_b.extend(stereo_tone(rate, 520.0, 0.012, 6.0));
        let quiet_plan = plan_transition(
            &quiet_tail_a,
            rate as usize * 180,
            &quiet_head_b,
            rate,
            Some(rate as usize * 180),
            2,
            true,
        );
        assert_eq!(quiet_plan.overlap_frames_a, 0);
        assert_eq!(quiet_plan.b_intro_skip_frames, 0);
        assert_eq!(quiet_plan.a_trim_end_frames, 0);
        assert_eq!(quiet_plan.a_fade_start_in_tail, quiet_tail_a.len() / 2);
    }

    fn irregular_track(rate: u32, secs: f64, amp: f64) -> Vec<i32> {
        let frames = (f64::from(rate) * secs).round() as usize;
        let mut out = vec![0i32; frames * 2];
        let mut state = 0x9e37_79b9u32;
        let mut at = 0usize;
        while at < frames {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let step_secs = 0.27 + f64::from((state >> 8) & 0xffff) / 65535.0 * 0.72;
            let len = ((0.035 * f64::from(rate)) as usize).min(frames - at);
            for j in 0..len {
                let dt = j as f64 / f64::from(rate);
                let env = (-dt / 0.02).exp();
                let val = (2.0 * std::f64::consts::PI * 180.0 * dt).sin() * env * amp;
                let s = (val * FULL_SCALE).round() as i32;
                out[(at + j) * 2] = s;
                out[(at + j) * 2 + 1] = s;
            }
            at += ((step_secs * f64::from(rate)) as usize).max(len + 1);
        }
        out
    }

    #[test]
    fn half_and_double_time_tempos_match_on_a_shared_pulse() {
        let rate = 44_100;
        let fast = beat_track(rate, 120.0, 10.0, 0.0, 0.6);
        let slow = beat_track(rate, 60.0, 10.0, 0.0, 0.6);
        for (tail, head) in [(&fast, &slow), (&slow, &fast)] {
            let plan = plan_transition(
                tail,
                rate as usize * 180,
                head,
                rate,
                Some(rate as usize * 180),
                2,
                false,
            );
            assert!(
                plan.beat_matched,
                "half/double pair must beat-match: {plan:?}"
            );
            assert!(plan.bass_swap);
            let ta = plan.tempo_a.expect("tempo A");
            let tb = plan.tempo_b.expect("tempo B");
            let (fast_bpm, slow_bpm) = if ta.bpm > tb.bpm {
                (ta.bpm, tb.bpm)
            } else {
                (tb.bpm, ta.bpm)
            };
            assert!((fast_bpm - 120.0).abs() < 3.0, "{fast_bpm}");
            assert!((slow_bpm - 60.0).abs() < 3.0, "{slow_bpm}");
            let overlap = plan.overlap_frames_a as f64 / f64::from(rate);
            assert!((AUTOMIX_MIN_SECS..=AUTOMIX_MAX_SECS).contains(&overlap));
            // The overlap lands on whole shared 4/4 bars (a 1 s pulse here).
            assert!((overlap - (overlap / 4.0).round() * 4.0).abs() < 0.05);
        }
    }

    #[test]
    fn uncertain_rhythms_fall_back_without_beat_matching() {
        let rate = 44_100;
        let irregular = irregular_track(rate, 10.0, 0.6);
        let steady = beat_track(rate, 120.0, 10.0, 0.0, 0.6);
        let plan = plan_transition(
            &irregular,
            rate as usize * 180,
            &steady,
            rate,
            Some(rate as usize * 180),
            2,
            false,
        );
        assert!(!plan.beat_matched, "irregular pulse must not beat-match");
        assert!(!plan.bass_swap);
        assert!(plan.overlap_frames_a > 0);
    }

    #[test]
    fn fallback_bounds_cumulative_beat_drift_without_stretching() {
        let rate = 44_100;
        let tail = beat_track(rate, 120.0, 10.0, 0.0, 0.6);
        let head = beat_track(rate, 123.0, 10.0, 0.07, 0.6);
        let plan = plan_transition(
            &tail,
            rate as usize * 180,
            &head,
            rate,
            Some(rate as usize * 180),
            2,
            false,
        );
        assert!(
            plan.beat_matched,
            "close tempos should beat-match: {plan:?}"
        );
        let ta = plan.tempo_a.expect("tempo A");
        let tb = plan.tempo_b.expect("tempo B");
        let pulse_a = 60.0 / ta.bpm * f64::from(rate);
        let pulse_b = 60.0 / tb.bpm * f64::from(rate);
        let mismatch = (pulse_a - pulse_b).abs() / pulse_a.max(pulse_b);
        let drift = plan.overlap_frames_a as f64 / pulse_a * mismatch;
        assert!(
            drift <= MAX_BEAT_DRIFT_BEATS + 0.02,
            "drift {drift:.3} beats over {:?}",
            plan.overlap_frames_a as f64 / f64::from(rate)
        );
        assert!(
            plan.overlap_frames_a < 6 * rate as usize,
            "expected a shorter blend than 16 beats"
        );
    }

    #[test]
    fn quiet_and_short_tracks_keep_bounded_clean_fallbacks() {
        let rate = 44_100;
        let quiet = stereo_tone(rate, 220.0, 0.008, 8.0);
        let quiet_plan = plan_transition(
            &quiet,
            rate as usize * 8,
            &quiet,
            rate,
            Some(rate as usize * 8),
            2,
            false,
        );
        assert!(!quiet_plan.beat_matched);
        assert!(!quiet_plan.bass_swap);
        assert!(quiet_plan.overlap_frames_a > 0);
        assert!(quiet_plan.overlap_frames_a <= quiet.len() / 2 / 2);

        // Shorter than the minimum blend: trim only silence and stitch cleanly.
        let tiny = stereo_tone(rate, 440.0, 0.4, 0.3);
        let tiny_frames = tiny.len() / 2;
        let tiny_plan =
            plan_transition(&tiny, tiny_frames, &tiny, rate, Some(tiny_frames), 2, false);
        assert_eq!(tiny_plan.overlap_frames_a, 0);
        assert!(!tiny_plan.beat_matched);
        assert_eq!(tiny_plan.a_fade_start_in_tail, tiny_frames);

        // Short but overlap-capable: never exceed half the track and do not beat-match
        // when there is not enough context for a trusted pulse.
        let short = stereo_tone(rate, 330.0, 0.4, 1.6);
        let short_frames = short.len() / 2;
        let short_plan = plan_transition(
            &short,
            short_frames,
            &short,
            rate,
            Some(short_frames),
            2,
            false,
        );
        assert!(!short_plan.beat_matched);
        assert!(short_plan.overlap_frames_a > 0);
        assert!(short_plan.overlap_frames_a <= short_frames / 2);
    }
}
