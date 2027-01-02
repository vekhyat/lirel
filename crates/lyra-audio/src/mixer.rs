//! Track transition mixing: equal-power crossfades, bass-swap low-shelf crossover for AutoMix,
//! and testable PCM stitching.

#[cfg(test)]
use crate::Format;
use crate::automix::{plan::MixPlan, render};
use crate::fade::CosSinRamp;
use crate::{Decoder, LoudnessMeter, Result, automix, frames_time};
use lyra_core::TransitionMode;
use std::time::Duration;

const FULL_SCALE: f64 = 2_147_483_648.0;
const SOFT_KNEE: f64 = 0.95;
const MAX_CHANNELS: usize = 8;
/// Crossover frequency for AutoMix low-end bass-swap (Hz).
const BASS_SWAP_HZ: f64 = 150.0;

/// Converts a normalized `f64` sample (`±1.0` = full-scale `i32`) back to `i32` PCM
/// with transparent linear pass-through below ±0.95 and smooth `tanh` soft-clipping
/// above ±0.95 to prevent hard-clipping distortion when overlapping two loud masters.
#[inline]
pub fn soft_clip_to_i32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let abs = x.abs();
    let shaped = if abs <= SOFT_KNEE {
        x
    } else {
        let headroom = 1.0 - SOFT_KNEE;
        let over = (abs - SOFT_KNEE) / headroom;
        x.signum() * (SOFT_KNEE + headroom * over.tanh())
    };
    let scaled = shaped * FULL_SCALE;
    (scaled + 0.5_f64.copysign(scaled)).clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Equal-power crossfade gains `(gain_a, gain_b)` for progress `t` in `0.0..=1.0`.
/// Satisfies `gain_a^2 + gain_b^2 == 1.0` everywhere.
#[inline]
pub fn equal_power_gains(t: f64) -> (f64, f64) {
    let angle = t.clamp(0.0, 1.0) * std::f64::consts::FRAC_PI_2;
    (angle.cos(), angle.sin())
}

/// Complementary 1-pole low-pass / high-pass split filter for click-free, unconditionally
/// stable bass-swap transitions (`low + high == x` identically at every sample).
#[derive(Clone, Debug)]
pub struct BassSwapFilter {
    alpha: f64,
    low_state: [f64; MAX_CHANNELS],
}

impl BassSwapFilter {
    /// Constructs a crossover at `cutoff_hz` for `sample_rate`.
    pub fn new(sample_rate: u32, cutoff_hz: f64) -> Self {
        let rate = f64::from(sample_rate.max(1));
        let fc = cutoff_hz.clamp(20.0, rate * 0.45);
        let alpha = (1.0 - (-2.0 * std::f64::consts::PI * fc / rate).exp()).clamp(1e-6, 0.999_999);
        Self {
            alpha,
            low_state: [0.0; MAX_CHANNELS],
        }
    }

    /// Splits one sample on `channel` into `(low, high)` where `low + high == x`.
    #[inline]
    pub fn split(&mut self, channel: usize, x: f64) -> (f64, f64) {
        let state = &mut self.low_state[channel];
        let low = *state + self.alpha * (x - *state);
        *state = low;
        (low, x - low)
    }
}

/// Result of mixing an overlap region between Track A and Track B.
#[derive(Clone, Debug)]
pub struct MixedOverlap {
    /// Interleaved mixed PCM.
    pub samples: Vec<i32>,
    /// Exact number of frames consumed from Track B starting at `b_start_frame`.
    pub consumed_b_frames: usize,
}

/// Mixes `tail_a_overlap` with Track B (`head_b`, starting at `b_start_frame`) over
/// `overlap_frames` output frames. Both are already at `rate`: processed transitions match an
/// incoming track at another sample rate to the active output before pre-decoding, and keep that
/// matched decoder through the remainder so the output does not reopen mid-song.
///
/// When `bass_swap` is `true`, high frequencies crossfade smoothly over `[0, 1]` while low
/// frequencies (<150 Hz) swap cleanly over the central `[0.25, 0.75]` window.
#[allow(clippy::too_many_arguments)]
pub fn mix_overlap(
    tail_a_overlap: &[i32],
    head_b: &[i32],
    rate: u32,
    b_start_frame: usize,
    channels: usize,
    overlap_frames: usize,
    bass_swap: bool,
) -> MixedOverlap {
    mix_overlap_with_gains(
        tail_a_overlap,
        head_b,
        rate,
        b_start_frame,
        channels,
        overlap_frames,
        bass_swap,
        0.0,
        0.0,
    )
}

/// Computes non-boosting relative loudness compensation `(norm_a, norm_b, overlap_ref_db)`
/// for a crossfade between Track A (`gain_a_db`) and Track B (`gain_b_db`).
///
/// References `max(gain_a_db, gain_b_db)` so relative compensation is ALWAYS `<= 0 dB`
/// (`norm_a <= 1.0` and `norm_b <= 1.0`), attenuating the louder side instead of applying up
/// to +12 dB of pre-clipping boost inside the overlap mix. The RT [`crate::GainNormalizer`]
/// switches to `overlap_ref_db` at the exact overlap start frame and to `gain_b_db` at the
/// exact overlap end frame.
pub(crate) fn overlap_compensation_gains(gain_a_db: f32, gain_b_db: f32) -> (f64, f64, f32) {
    let ga_db = if gain_a_db.is_finite() {
        f64::from(gain_a_db.clamp(-18.0, 12.0))
    } else {
        0.0
    };
    let gb_db = if gain_b_db.is_finite() {
        f64::from(gain_b_db.clamp(-18.0, 12.0))
    } else {
        0.0
    };
    let ref_db = ga_db.max(gb_db);
    if (ga_db - gb_db).abs() <= 0.05 {
        return (1.0, 1.0, ref_db as f32);
    }
    let rel_a_db = (ga_db - ref_db).min(0.0);
    let rel_b_db = (gb_db - ref_db).min(0.0);
    (
        10.0_f64.powf(rel_a_db / 20.0),
        10.0_f64.powf(rel_b_db / 20.0),
        ref_db as f32,
    )
}

/// Like [`mix_overlap`], also compensating for distinct per-track loudness normalisation gains
/// (`gain_a_db`, `gain_b_db`) across the overlap using `max(gain_a_db, gain_b_db)` as reference
/// so compensation never exceeds `0 dB` (pure attenuation, zero clipping boost).
#[allow(clippy::too_many_arguments)]
pub(crate) fn mix_overlap_with_gains(
    tail_a_overlap: &[i32],
    head_b: &[i32],
    rate: u32,
    b_start_frame: usize,
    channels: usize,
    overlap_frames: usize,
    bass_swap: bool,
    gain_a_db: f32,
    gain_b_db: f32,
) -> MixedOverlap {
    if overlap_frames == 0 || channels == 0 || channels > MAX_CHANNELS {
        return MixedOverlap {
            samples: Vec::new(),
            consumed_b_frames: 0,
        };
    }
    let a_frames = tail_a_overlap.len() / channels;
    let b_total_frames = head_b.len() / channels;
    let b_avail = b_total_frames.saturating_sub(b_start_frame);
    let frames = overlap_frames.min(a_frames).min(b_avail);
    if frames == 0 {
        return MixedOverlap {
            samples: Vec::new(),
            consumed_b_frames: 0,
        };
    }

    let mut out = Vec::with_capacity(frames * channels);
    let denom = frames.max(1) as f64;
    let mut filter_a = bass_swap.then(|| BassSwapFilter::new(rate, BASS_SWAP_HZ));
    let mut filter_b = bass_swap.then(|| BassSwapFilter::new(rate, BASS_SWAP_HZ));
    let (norm_a, norm_b, _ref_db) = overlap_compensation_gains(gain_a_db, gain_b_db);
    let mut high_ramp = CosSinRamp::new(0.0, denom);
    let mut low_ramp = bass_swap.then(|| CosSinRamp::new(0.25 * denom, 0.5 * denom));

    for i in 0..frames {
        let (ga_hi, gb_hi) = high_ramp.next();
        let (ga_lo, gb_lo) = low_ramp.as_mut().map_or((ga_hi, gb_hi), CosSinRamp::next);

        let a_base = i * channels;
        let b_base = (b_start_frame + i) * channels;

        for c in 0..channels {
            let sa = (f64::from(tail_a_overlap[a_base + c]) / FULL_SCALE) * norm_a;
            let sb = (f64::from(head_b[b_base + c]) / FULL_SCALE) * norm_b;
            let mixed = if let (Some(fa), Some(fb)) = (filter_a.as_mut(), filter_b.as_mut()) {
                let (la, ha) = fa.split(c, sa);
                let (lb, hb) = fb.split(c, sb);
                (la * ga_lo + lb * gb_lo) + (ha * ga_hi + hb * gb_hi)
            } else {
                sa * ga_hi + sb * gb_hi
            };
            out.push(soft_clip_to_i32(mixed));
        }
    }

    MixedOverlap {
        samples: out,
        consumed_b_frames: frames,
    }
}

/// Computes the lookahead tail window in seconds required by
/// `(mode, same_album, rate_a, rate_b, channels_a, channels_b)`.
/// Returns `0.0` when the transition is purely gapless or when channel count differs
/// (no channel remapping; the PipeWire stream switches cleanly at the boundary).
/// Different sample rates are allowed: processed transitions match the incoming track
/// to the active output rate.
pub(crate) fn lookahead_secs(
    mode: TransitionMode,
    same_album: bool,
    _rate_a: u32,
    _rate_b: u32,
    channels_a: u8,
    channels_b: u8,
) -> f64 {
    if channels_a != channels_b || channels_a == 0 || usize::from(channels_a) > MAX_CHANNELS {
        return 0.0;
    }
    match mode.normalized() {
        TransitionMode::Gapless => 0.0,
        TransitionMode::Crossfade {
            secs,
            preserve_albums,
        } => {
            if preserve_albums && same_album {
                0.0
            } else {
                f64::from(secs)
            }
        }
        TransitionMode::AutoMix => {
            if same_album {
                0.0
            } else {
                automix::AUTOMIX_ANALYSIS_SECS
            }
        }
    }
}

/// Resolved PCM transition ready to push to PipeWire's ring buffer.
pub(crate) struct PreparedTransition {
    /// Dry trailing frames from Track A before the overlap starts.
    pub a_prefix: Vec<i32>,
    /// Mixed overlap frames. Empty for pure gapless.
    pub overlap: Vec<i32>,
    /// Number of frames into `overlap` where Track B becomes the active track (midpoint).
    pub flip_offset_in_overlap: usize,
    /// Elapsed duration inside Track B at the exact flip point.
    pub b_offset_at_flip: Duration,
    /// Remaining unconsumed frames of Track B already decoded into memory.
    pub b_remainder: Vec<i32>,
    /// How many frames of Track B come before whatever its decoder returns next.
    pub b_frames: u64,
    /// Reference loudness gain (`max(gain_a_db, gain_b_db)`) used during `overlap` when
    /// Track A and Track B have distinct Sound Check gains.
    pub overlap_ref_db: Option<f32>,
}

/// Pre-decodes up to `target_frames` of Track B from `decoder_b`, stopping on EOF or format
/// change. Returns `(pcm, hit_eof)`.
pub(crate) fn predecode_head(
    decoder_b: &mut Decoder,
    target_frames: usize,
) -> Result<(Vec<i32>, bool)> {
    let fmt = decoder_b.format();
    let ch = usize::from(fmt.channels).max(1);
    let mut pcm = Vec::with_capacity(target_frames.min(fmt.rate as usize * 15) * ch);
    while pcm.len() / ch < target_frames {
        match decoder_b.next_pcm()? {
            Some(block) => {
                if block.rate != fmt.rate || block.channels != fmt.channels {
                    // Format changed mid-predecode; stop here with what we have.
                    return Ok((pcm, false));
                }
                pcm.extend_from_slice(block.samples);
            }
            None => return Ok((pcm, true)),
        }
    }
    Ok((pcm, false))
}

/// Prepares a blend planned from Apple's analysis. `tail_a` ends on the plan's last frame of
/// Track A, and is long enough to hold the whole blend.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_planned(
    tail_a: &[i32],
    rate: u32,
    channels: u8,
    decoder_b: &mut Decoder,
    plan: &MixPlan,
    gain_a_db: f32,
    gain_b_db: f32,
    meter_b: Option<&mut LoudnessMeter>,
) -> Result<PreparedTransition> {
    let ch = usize::from(channels).max(1);
    let frames = |secs: f64| (secs * f64::from(rate)).round() as usize;
    let spare = if plan.beats {
        0.2
    } else {
        render::MAX_SILENCE_SECS + 0.2
    };
    let (head_b, _) = predecode_head(decoder_b, frames(plan.last().to + spare))?;
    if let Some(m) = meter_b {
        m.add_frames(&head_b);
    }
    let split = tail_a.len() / ch - planned_tail_frames(plan, rate);
    let (from_gain, to_gain, ref_db) = overlap_compensation_gains(gain_a_db, gain_b_db);
    let blend = render::render(
        plan,
        &render::Songs {
            from: &tail_a[split * ch..],
            to: &head_b,
            channels: ch,
            rate,
            from_gain,
            to_gain,
        },
    );
    let (overlap, b_start) = match blend {
        Some(blend) => (blend.samples, blend.to_frame),
        // Track B is shorter than Apple says.
        None => {
            let mixed = mix_overlap_with_gains(
                &tail_a[split * ch..],
                &head_b,
                rate,
                0,
                ch,
                (tail_a.len() / ch - split).min(head_b.len() / ch / 2),
                false,
                gain_a_db,
                gain_b_db,
            );
            (mixed.samples, mixed.consumed_b_frames)
        }
    };
    let length = overlap.len() / ch;
    let flip = length / 2;
    let has_gain_comp = (gain_a_db - gain_b_db).abs() > 0.05;
    Ok(PreparedTransition {
        a_prefix: tail_a[..split * ch].to_vec(),
        overlap,
        flip_offset_in_overlap: flip,
        // Exact from the blend's end on, where Track B is back at its own tempo.
        b_offset_at_flip: frames_time(
            (b_start as u64).saturating_sub((length - flip) as u64),
            rate,
        ),
        b_remainder: head_b[b_start * ch..].to_vec(),
        b_frames: (head_b.len() / ch) as u64,
        overlap_ref_db: (length > 0 && has_gain_comp).then_some(ref_db),
    })
}

/// The start of a track from its first sound on, and how far into the track that is.
pub(crate) fn skip_silence(decoder: &mut Decoder) -> Result<(Vec<i32>, Duration)> {
    let format = decoder.format();
    let ch = usize::from(format.channels).max(1);
    let most = (render::MAX_SILENCE_SECS * f64::from(format.rate)) as usize;
    let (mut pcm, _) = predecode_head(decoder, most)?;
    let skip = render::silence(&pcm, ch, format.rate, 0.0) * f64::from(format.rate);
    pcm.drain(..skip as usize * ch);
    Ok((pcm, frames_time(skip as u64, format.rate)))
}

/// Frames of Track A a planned blend runs over.
pub(crate) fn planned_tail_frames(plan: &MixPlan, rate: u32) -> usize {
    ((plan.last().from - plan.first().from) * f64::from(rate)).round() as usize
}

/// Prepares the complete transition between `tail_a` (Track A's buffered tail) and `decoder_b`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_transition(
    tail_a: &[i32],
    rate: u32,
    channels_a: u8,
    total_a_frames: usize,
    decoder_b: &mut Decoder,
    b_duration: Option<Duration>,
    mode: TransitionMode,
    same_album: bool,
    gain_a_db: f32,
    gain_b_db: f32,
    meter_b: Option<&mut LoudnessMeter>,
) -> Result<PreparedTransition> {
    let fmt_b = decoder_b.format();
    let ch = usize::from(channels_a).max(1);
    let mode = mode.normalized();

    // Channel mismatch or pure gapless: flush Track A unmodified and start Track B at frame 0
    // so any PipeWire format switch happens cleanly between songs. Sample-rate differences in
    // processed transitions are matched to the active output before this call.
    if lookahead_secs(
        mode,
        same_album,
        rate,
        fmt_b.rate,
        channels_a,
        fmt_b.channels,
    ) == 0.0
    {
        return Ok(PreparedTransition {
            a_prefix: tail_a.to_vec(),
            overlap: Vec::new(),
            flip_offset_in_overlap: 0,
            b_offset_at_flip: Duration::ZERO,
            b_remainder: Vec::new(),
            b_frames: 0,
            overlap_ref_db: None,
        });
    }

    let tail_frames = tail_a.len() / ch;
    let b_known_frames = b_duration
        .filter(|d| !d.is_zero())
        .map(|d| (d.as_secs_f64() * f64::from(rate)).round() as usize);
    let (_, _, ref_db) = overlap_compensation_gains(gain_a_db, gain_b_db);
    let has_gain_comp = (gain_a_db - gain_b_db).abs() > 0.05;

    match mode {
        TransitionMode::Gapless => Ok(PreparedTransition {
            a_prefix: tail_a.to_vec(),
            overlap: Vec::new(),
            flip_offset_in_overlap: 0,
            b_offset_at_flip: Duration::ZERO,
            b_remainder: Vec::new(),
            b_frames: 0,
            overlap_ref_db: None,
        }),
        TransitionMode::Crossfade { secs, .. } => {
            let wanted = (f64::from(secs) * f64::from(rate)).round() as usize;
            let mut target = wanted.min(total_a_frames / 2).min(tail_frames);
            if let Some(total_b) = b_known_frames {
                target = target.min(total_b / 2);
            }
            if target == 0 {
                return Ok(PreparedTransition {
                    a_prefix: tail_a.to_vec(),
                    overlap: Vec::new(),
                    flip_offset_in_overlap: 0,
                    b_offset_at_flip: Duration::ZERO,
                    b_remainder: Vec::new(),
                    b_frames: 0,
                    overlap_ref_db: None,
                });
            }

            let (head_b, b_eof) = predecode_head(decoder_b, target)?;
            if let Some(m) = meter_b {
                m.add_frames(&head_b);
            }
            let head_b_frames = head_b.len() / ch;
            let effective_b_total = if b_eof {
                Some(head_b_frames)
            } else {
                b_known_frames
            };
            let overlap_frames = effective_b_total
                .map_or(target, |total_b| target.min(total_b / 2))
                .min(head_b_frames);

            let split = tail_frames.saturating_sub(overlap_frames);
            let mixed = mix_overlap_with_gains(
                &tail_a[split * ch..],
                &head_b,
                rate,
                0,
                ch,
                overlap_frames,
                false,
                gain_a_db,
                gain_b_db,
            );
            let actual_overlap_frames = mixed.samples.len() / ch;
            let flip_offset = actual_overlap_frames / 2;
            let b_remainder = head_b[mixed.consumed_b_frames * ch..].to_vec();

            Ok(PreparedTransition {
                a_prefix: tail_a[..split * ch].to_vec(),
                overlap: mixed.samples,
                flip_offset_in_overlap: flip_offset,
                b_offset_at_flip: frames_time(flip_offset as u64, rate),
                b_remainder,
                b_frames: head_b_frames as u64,
                overlap_ref_db: (actual_overlap_frames > 0 && has_gain_comp).then_some(ref_db),
            })
        }
        TransitionMode::AutoMix => {
            let need_b = (automix::AUTOMIX_ANALYSIS_SECS * f64::from(rate)).ceil() as usize;
            let (head_b, b_eof) = predecode_head(decoder_b, need_b)?;
            if let Some(m) = meter_b {
                m.add_frames(&head_b);
            }
            let head_b_frames = head_b.len() / ch;
            let effective_b_total = if b_eof {
                Some(head_b_frames)
            } else {
                b_known_frames
            };
            let plan = automix::plan_transition(
                tail_a,
                total_a_frames,
                &head_b,
                rate,
                effective_b_total,
                ch,
                same_album,
            );

            let prefix_end = plan.a_fade_start_in_tail.min(tail_frames);
            let a_prefix = tail_a[..prefix_end * ch].to_vec();
            let fade_end = (prefix_end + plan.overlap_frames_a).min(tail_frames);
            let actual_a_len = fade_end.saturating_sub(prefix_end);
            let mixed = mix_overlap_with_gains(
                &tail_a[prefix_end * ch..fade_end * ch],
                &head_b,
                rate,
                plan.b_intro_skip_frames,
                ch,
                actual_a_len,
                plan.bass_swap,
                gain_a_db,
                gain_b_db,
            );
            let actual_overlap_frames = mixed.samples.len() / ch;
            let flip_offset = actual_overlap_frames / 2;
            let b_consumed_total =
                (plan.b_intro_skip_frames + mixed.consumed_b_frames).min(head_b_frames);
            let b_offset_at_flip =
                frames_time((plan.b_intro_skip_frames + flip_offset) as u64, rate);
            let b_remainder = head_b[b_consumed_total * ch..].to_vec();

            Ok(PreparedTransition {
                a_prefix,
                overlap: mixed.samples,
                flip_offset_in_overlap: flip_offset,
                b_offset_at_flip,
                b_remainder,
                b_frames: head_b_frames as u64,
                overlap_ref_db: (actual_overlap_frames > 0 && has_gain_comp).then_some(ref_db),
            })
        }
    }
}

/// Output of [`stitch_decoders`] for headless unit testing of the transition pipeline.
#[cfg(test)]
pub(crate) struct StitchedOutput {
    /// Segment 1 PCM at Track A's format (includes Track B too for matched-rate or
    /// same-rate processed transitions).
    pub segment_a: Vec<i32>,
    /// Segment 2 PCM at Track B's native format, populated only when the handoff
    /// stays gapless or channels differ and the output must reopen.
    pub segment_b: Vec<i32>,
    /// Frame index in `segment_a` where Track B becomes active (or `segment_a.len() / ch`
    /// when Track B starts in `segment_b`).
    pub flip_frame_in_a: usize,
    pub format_a: Format,
    pub format_b: Format,
}

/// Headless driver exercising the exact same rolling-tail + [`prepare_transition`] pipeline
/// that `output::feed` runs on the decode thread.
#[cfg(test)]
pub(crate) fn stitch_decoders(
    mut decoder_a: Decoder,
    mut decoder_b: Decoder,
    mode: TransitionMode,
    same_album: bool,
    b_duration: Option<Duration>,
) -> Result<StitchedOutput> {
    let format_a = decoder_a.format();
    let mut format_b = decoder_b.format();
    let ch_a = usize::from(format_a.channels).max(1);
    let lookahead = lookahead_secs(
        mode,
        same_album,
        format_a.rate,
        format_b.rate,
        format_a.channels,
        format_b.channels,
    );
    // Mirror `output::feed`: processed transitions match an incoming track
    // at another sample rate to Track A's output rate before overlapping.
    if lookahead > 0.0 && format_b.channels == format_a.channels && format_b.rate != format_a.rate {
        decoder_b.matched_rate(format_a.rate)?;
        format_b = decoder_b.format();
    }
    let max_tail_samples = (lookahead * f64::from(format_a.rate)).round() as usize * ch_a;

    let mut segment_a = Vec::new();
    let mut tail_a: Vec<i32> = Vec::new();
    let mut total_a_frames = 0usize;

    while let Some(block) = decoder_a.next_pcm()? {
        total_a_frames += block.samples.len() / ch_a;
        if max_tail_samples == 0 {
            segment_a.extend_from_slice(block.samples);
        } else {
            tail_a.extend_from_slice(block.samples);
            if tail_a.len() > max_tail_samples {
                let excess = tail_a.len() - max_tail_samples;
                segment_a.extend_from_slice(&tail_a[..excess]);
                tail_a.drain(..excess);
            }
        }
    }

    let prepared = prepare_transition(
        &tail_a,
        format_a.rate,
        format_a.channels,
        total_a_frames,
        &mut decoder_b,
        b_duration,
        mode,
        same_album,
        0.0,
        0.0,
        None,
    )?;

    segment_a.extend_from_slice(&prepared.a_prefix);
    let overlap_start_frame = segment_a.len() / ch_a;
    segment_a.extend_from_slice(&prepared.overlap);
    let flip_frame_in_a = overlap_start_frame + prepared.flip_offset_in_overlap;

    let mut segment_b = Vec::new();
    if format_a.rate == format_b.rate && format_a.channels == format_b.channels {
        segment_a.extend_from_slice(&prepared.b_remainder);
        while let Some(block) = decoder_b.next_pcm()? {
            segment_a.extend_from_slice(block.samples);
        }
    } else {
        segment_b.extend_from_slice(&prepared.b_remainder);
        while let Some(block) = decoder_b.next_pcm()? {
            segment_b.extend_from_slice(block.samples);
        }
    }

    Ok(StitchedOutput {
        segment_a,
        segment_b,
        flip_frame_in_a,
        format_a,
        format_b,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    const ALAC_44100: &[u8] = include_bytes!("../tests/fixtures/44100-16.m4a");
    const ALAC_192000: &[u8] = include_bytes!("../tests/fixtures/192000-24.m4a");

    fn alac_decoder(bytes: &'static [u8]) -> Decoder {
        Decoder::media(Box::new(Cursor::new(bytes)), Duration::ZERO, false).unwrap()
    }

    fn drain_all(mut d: Decoder) -> Vec<i32> {
        let mut out = Vec::new();
        while let Some(b) = d.next_pcm().unwrap() {
            out.extend_from_slice(b.samples);
        }
        out
    }

    /// Creates a valid 32-bit signed PCM WAV container in memory for any sample rate & length.
    pub(crate) fn wav_32bit_stereo(rate: u32, samples: &[i32]) -> Vec<u8> {
        let data_bytes = (samples.len() * 4) as u32;
        let riff_size = 36 + data_bytes;
        let byte_rate = rate * 2 * 4;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&2u16.to_le_bytes()); // stereo
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&8u16.to_le_bytes()); // block align
        buf.extend_from_slice(&32u16.to_le_bytes()); // bits per sample
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf
    }

    fn wav_decoder(rate: u32, samples: &[i32]) -> Decoder {
        let bytes = wav_32bit_stereo(rate, samples);
        Decoder::media(Box::new(Cursor::new(bytes)), Duration::ZERO, false).unwrap()
    }

    fn sine_stereo(rate: u32, freq: f64, amp: f64, frames: usize) -> Vec<i32> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let x = (2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin();
            let s = soft_clip_to_i32(x * amp);
            out.push(s);
            out.push(s);
        }
        out
    }

    #[test]
    fn crossfade_pcm_matches_direct_trig() {
        let direct_gains = |t: f64| {
            let angle = t.clamp(0.0, 1.0) * std::f64::consts::FRAC_PI_2;
            (angle.cos(), angle.sin())
        };
        for (channels, a_frames, b_frames, skip, requested, bass_swap, a_db, b_db) in [
            (2, 192_013, 192_011, 7, 192_023, false, 0.0, 0.0),
            (8, 385, 399, 3, 400, true, -2.0, 1.0),
            (1, 1, 2, 1, 1, true, 0.0, 0.0),
            (2, 10, 2, 2, 10, false, 0.0, 0.0),
        ] {
            let signal = |frames: usize, polarity: f64| {
                (0..frames * channels)
                    .map(|i| {
                        let low = (i / (channels * 95) % 2) as f64 * 1.4 - 0.7;
                        let high = (i % 7) as f64 * 0.09 - 0.27;
                        ((low + high * polarity) * FULL_SCALE) as i32
                    })
                    .collect::<Vec<_>>()
            };
            let a = signal(a_frames, 1.0);
            let b = signal(b_frames, -1.0);
            let rate = 48_000;
            let mixed = mix_overlap_with_gains(
                &a, &b, rate, skip, channels, requested, bass_swap, a_db, b_db,
            );
            let frames = requested.min(a_frames).min(b_frames - skip);
            assert_eq!(mixed.consumed_b_frames, frames);
            assert_eq!(mixed.samples.len(), frames * channels);

            let (norm_a, norm_b, _) = overlap_compensation_gains(a_db, b_db);
            let mut filter_a = BassSwapFilter::new(rate, BASS_SWAP_HZ);
            let mut filter_b = BassSwapFilter::new(rate, BASS_SWAP_HZ);
            for (f, frame) in mixed.samples.chunks_exact(channels).enumerate() {
                let t = (f as f64 + 0.5) / frames as f64;
                let (a_high, b_high) = direct_gains(t);
                let (a_low, b_low) = direct_gains((t - 0.25) / 0.5);
                for (c, &actual) in frame.iter().enumerate() {
                    let a = f64::from(a[f * channels + c]) / FULL_SCALE * norm_a;
                    let b = f64::from(b[(skip + f) * channels + c]) / FULL_SCALE * norm_b;
                    let expected = if bass_swap {
                        let (la, ha) = filter_a.split(c, a);
                        let (lb, hb) = filter_b.split(c, b);
                        (la * a_low + lb * b_low) + (ha * a_high + hb * b_high)
                    } else {
                        a * a_high + b * b_high
                    };
                    let expected = soft_clip_to_i32(expected);
                    assert!(
                        actual.abs_diff(expected) <= 1,
                        "bass swap {bass_swap}, {frames} frames, sample ({f}, {c}): {actual} vs {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn gapless_stitching_is_bit_exact_with_zero_dropped_or_silent_frames() {
        let expected_a = drain_all(alac_decoder(ALAC_44100));
        let expected_b = drain_all(alac_decoder(ALAC_44100));
        let mut expected = expected_a.clone();
        expected.extend_from_slice(&expected_b);

        let stitched = stitch_decoders(
            alac_decoder(ALAC_44100),
            alac_decoder(ALAC_44100),
            TransitionMode::Gapless,
            false,
            None,
        )
        .unwrap();

        assert!(stitched.segment_b.is_empty());
        assert_eq!(stitched.flip_frame_in_a, expected_a.len() / 2);
        assert_eq!(stitched.segment_a.len(), expected.len());
        assert_eq!(stitched.segment_a, expected);

        // Crossfade with preserve_albums = true on same_album = true must also be bit-exact gapless.
        let preserved = stitch_decoders(
            alac_decoder(ALAC_44100),
            alac_decoder(ALAC_44100),
            TransitionMode::crossfade(4.0, true),
            true,
            None,
        )
        .unwrap();
        assert_eq!(preserved.segment_a, expected);
        assert_eq!(preserved.flip_frame_in_a, expected_a.len() / 2);
    }

    #[test]
    fn gapless_mismatched_rates_preserve_both_tracks_bit_exact() {
        let expected_a = drain_all(alac_decoder(ALAC_44100));
        let expected_b = drain_all(alac_decoder(ALAC_192000));

        let stitched = stitch_decoders(
            alac_decoder(ALAC_44100),
            alac_decoder(ALAC_192000),
            TransitionMode::Gapless,
            false,
            None,
        )
        .unwrap();

        assert_eq!(stitched.format_a.rate, 44_100);
        assert_eq!(stitched.format_b.rate, 192_000);
        assert_eq!(stitched.segment_a, expected_a);
        assert_eq!(stitched.segment_b, expected_b);
    }

    #[test]
    fn same_album_mixed_rates_stay_bit_exact_gapless() {
        let a_pcm = sine_stereo(44_100, 300.0, 0.3, 44_100);
        let b_pcm = sine_stereo(96_000, 500.0, 0.3, 96_000);
        for mode in [
            TransitionMode::crossfade(2.0, true),
            TransitionMode::AutoMix,
        ] {
            let stitched = stitch_decoders(
                wav_decoder(44_100, &a_pcm),
                wav_decoder(96_000, &b_pcm),
                mode,
                true,
                Some(Duration::from_secs(1)),
            )
            .unwrap();
            assert_eq!(stitched.format_a.rate, 44_100);
            assert_eq!(stitched.format_b.rate, 96_000);
            assert_eq!(stitched.segment_a, a_pcm);
            assert_eq!(stitched.segment_b, b_pcm);
        }
    }

    #[test]
    fn equal_power_crossfade_preserves_rms_energy_across_uncorrelated_signals() {
        // Orthogonal frequencies (440 Hz and 731 Hz) at equal RMS amplitude 0.4:
        // equal-power cos/sin curves must keep total RMS constant across every window of the fade.
        let rate = 44_100;
        let frames = rate as usize * 4;
        let a = sine_stereo(rate, 440.0, 0.4, frames);
        let b = sine_stereo(rate, 731.0, 0.4, frames);

        let mixed = mix_overlap(&a, &b, rate, 0, 2, frames, false);
        assert_eq!(mixed.consumed_b_frames, frames);
        assert_eq!(mixed.samples.len(), frames * 2);

        let ref_rms = 0.4 / std::f64::consts::SQRT_2;
        // Measure RMS across 8 slices spanning the whole crossfade.
        let chunk_frames = frames / 8;
        for slice in 0..8 {
            let lo = slice * chunk_frames * 2;
            let hi = (slice + 1) * chunk_frames * 2;
            let sum_sq: f64 = mixed.samples[lo..hi]
                .iter()
                .map(|&s| (f64::from(s) / FULL_SCALE).powi(2))
                .sum();
            let rms = (sum_sq / (hi - lo) as f64).sqrt();
            assert!(
                (rms - ref_rms).abs() < 0.015,
                "slice {slice}: RMS {rms:.4} deviated from equal-power {ref_rms:.4}"
            );
        }

        // Verify soft-clip protection on extreme hot sums (two full-scale peaks).
        let clipped = soft_clip_to_i32(1.8);
        assert!(clipped > (0.95 * FULL_SCALE) as i32);
        assert_eq!(soft_clip_to_i32(f64::NAN), 0);
        assert_eq!(soft_clip_to_i32(-1.02), -soft_clip_to_i32(1.02));
        assert!(soft_clip_to_i32(-2.0) < -(0.95 * FULL_SCALE) as i32);
    }

    #[test]
    fn mismatched_rate_crossfade_and_automix_overlap_at_the_active_rate() {
        // Both directions convert the incoming track to the active output
        // rate, leave Track A untouched before the transition, create a real
        // overlap and keep the output in one format through Track B.
        for (rate_a, rate_b) in [
            (44_100u32, 48_000u32),
            (48_000, 44_100),
            (44_100, 96_000),
            (96_000, 44_100),
        ] {
            let a_frames = rate_a as usize * 6;
            let b_frames = rate_b as usize * 6;
            let a_pcm = sine_stereo(rate_a, 300.0, 0.35, a_frames);
            let b_pcm = sine_stereo(rate_b, 600.0, 0.35, b_frames);
            let converted_b_frames = ((b_frames as u128 * u128::from(rate_a)
                + u128::from(rate_b) / 2)
                / u128::from(rate_b)) as usize;
            let expected_total = a_frames + converted_b_frames - 2 * rate_a as usize;

            let crossfade = stitch_decoders(
                wav_decoder(rate_a, &a_pcm),
                wav_decoder(rate_b, &b_pcm),
                TransitionMode::crossfade(2.0, false),
                false,
                Some(Duration::from_secs(6)),
            )
            .unwrap();
            assert_eq!(crossfade.format_a.rate, rate_a);
            assert_eq!(crossfade.format_b.rate, rate_a);
            assert!(crossfade.segment_b.is_empty());
            assert_eq!(crossfade.segment_a.len() / 2, expected_total);
            assert!(crossfade.flip_frame_in_a < a_frames);
            let prefix = (6 - 2) * rate_a as usize * 2;
            assert_eq!(&crossfade.segment_a[..prefix], &a_pcm[..prefix]);

            let automix = stitch_decoders(
                wav_decoder(rate_a, &a_pcm),
                wav_decoder(rate_b, &b_pcm),
                TransitionMode::AutoMix,
                false,
                Some(Duration::from_secs(6)),
            )
            .unwrap();
            assert_eq!(automix.format_a.rate, rate_a);
            assert_eq!(automix.format_b.rate, rate_a);
            assert!(automix.segment_b.is_empty());
            assert!(automix.flip_frame_in_a < a_frames);
            let total_frames = automix.segment_a.len() / 2;
            assert!(total_frames > a_frames);
            assert!(total_frames < a_frames + converted_b_frames);
            let intro = rate_a as usize * 2;
            assert_eq!(&automix.segment_a[..intro], &a_pcm[..intro]);
        }
    }

    #[test]
    fn crossfade_rate_match_keeps_converter_history_into_the_remainder() {
        const RATE_A: u32 = 44_100;
        const RATE_B: u32 = 96_000;
        const SECS: usize = 6;
        // A non-periodic synthetic signal makes a reset converter history show
        // up at the overlap/remainder boundary.
        let a_pcm = sine_stereo(RATE_A, 300.0, 0.35, RATE_A as usize * SECS);
        let frames_b = RATE_B as usize * SECS;
        let b_pcm: Vec<i32> = (0..frames_b)
            .flat_map(|i| {
                let t = i as f64 / f64::from(RATE_B);
                let x = (std::f64::consts::TAU * 431.0 * t).sin() * 0.2
                    + (std::f64::consts::TAU * 1_777.0 * t).sin() * 0.15
                    + (std::f64::consts::TAU * 7.3 * t).sin() * 0.1;
                let sample = soft_clip_to_i32(x);
                [sample, sample]
            })
            .collect();
        let mut expected_decoder = wav_decoder(RATE_B, &b_pcm);
        expected_decoder.matched_rate(RATE_A).unwrap();
        let expected = drain_all(expected_decoder);

        let stitched = stitch_decoders(
            wav_decoder(RATE_A, &a_pcm),
            wav_decoder(RATE_B, &b_pcm),
            TransitionMode::crossfade(2.0, false),
            false,
            Some(Duration::from_secs(SECS as u64)),
        )
        .unwrap();
        let a_end = RATE_A as usize * SECS;
        let overlap = RATE_A as usize * 2;
        assert_eq!(
            stitched.segment_a.len() / 2,
            a_end + (expected.len() / 2 - overlap)
        );
        assert_eq!(
            &stitched.segment_a[a_end * 2..],
            &expected[overlap * 2..],
            "Track B remainder after the overlap must continue the same filter history"
        );
    }

    #[test]
    fn matched_decoder_rejects_alias_and_preserves_duration() {
        let rate_b = 96_000;
        let rate_a = 44_100;
        let pcm = sine_stereo(rate_b, 30_000.0, 0.5, rate_b as usize);
        let mut decoder = wav_decoder(rate_b, &pcm);
        decoder.matched_rate(rate_a).unwrap();
        assert_eq!(decoder.format().rate, rate_a);
        let output = drain_all(decoder);
        let expected =
            (rate_b as u128 * u128::from(rate_a) + u128::from(rate_b) / 2) / u128::from(rate_b);
        assert_eq!(output.len() / 2, expected as usize);
        let start = 2_000;
        let end = output.len() - 2_000;
        let rms = (output[start..end]
            .iter()
            .map(|&s| (f64::from(s) / FULL_SCALE).powi(2))
            .sum::<f64>()
            / (end - start) as f64)
            .sqrt();
        assert!(rms < 0.003, "alias energy survived matched decoding: {rms}");
    }

    #[test]
    fn matched_decoder_seek_preserves_time_and_waveform() {
        const RATE_B: u32 = 96_000;
        const RATE_A: u32 = 44_100;
        let pcm: Vec<i32> = (0..RATE_B as usize * 3)
            .flat_map(|i| {
                let t = i as f64 / f64::from(RATE_B);
                let x = (std::f64::consts::TAU * 440.0 * t).sin() * 0.25
                    + (std::f64::consts::TAU * 1_100.0 * t).sin() * 0.15;
                let sample = (x * FULL_SCALE) as i32;
                [sample, sample]
            })
            .collect();
        let bytes = wav_32bit_stereo(RATE_B, &pcm);
        let mut full_decoder = wav_decoder(RATE_B, &pcm);
        full_decoder.matched_rate(RATE_A).unwrap();
        let full = drain_all(full_decoder);

        let start = Duration::from_millis(1_000);
        let mut seeked = Decoder::media(Box::new(Cursor::new(bytes)), start, false).unwrap();
        seeked.matched_rate(RATE_A).unwrap();
        let got = drain_all(seeked);
        let start_frame_a = (start.as_secs_f64() * f64::from(RATE_A)).round() as usize;
        let expected_frames = ((RATE_B as usize * 3 - RATE_B as usize) as u128
            * u128::from(RATE_A)
            + u128::from(RATE_B) / 2)
            / u128::from(RATE_B);
        assert!((got.len() / 2).abs_diff(expected_frames as usize) <= 2);
        let settle = 4_096usize;
        let full_tail = &full[(start_frame_a + settle) * 2..];
        let compared = (got.len() / 2)
            .saturating_sub(settle)
            .min(full_tail.len() / 2);
        assert!(
            compared > 40_000,
            "too little seeked audio to compare: {compared}"
        );
        assert_eq!(
            &got[settle * 2..(settle + compared) * 2],
            &full_tail[..compared * 2],
            "seeked matched stream must align with the resampled full stream"
        );
    }

    #[test]
    fn channel_mismatch_and_gapless_report_no_processed_overlap() {
        assert_eq!(
            lookahead_secs(
                TransitionMode::crossfade(2.0, false),
                false,
                44_100,
                96_000,
                2,
                6
            ),
            0.0
        );
        assert_eq!(
            lookahead_secs(TransitionMode::AutoMix, false, 44_100, 96_000, 2, 6),
            0.0
        );
        assert!(
            lookahead_secs(
                TransitionMode::crossfade(2.0, false),
                false,
                44_100,
                96_000,
                2,
                2
            ) > 1.9
        );
        assert_eq!(
            lookahead_secs(TransitionMode::Gapless, false, 44_100, 96_000, 2, 2),
            0.0
        );
    }

    #[test]
    fn crossfade_gain_compensation_never_exceeds_zero_db_and_avoids_clipping() {
        // Loud Track A (-10 dB Sound Check) -> quiet Track B (+2 dB Sound Check):
        // reference must be max(-10, +2) = +2 dB so Track A is attenuated by -12 dB and Track B
        // stays at 0 dB (NEVER boosted by +12 dB into soft-clipping!).
        let (na, nb, ref_db) = overlap_compensation_gains(-10.0, 2.0);
        assert!((ref_db - 2.0).abs() < 1e-4);
        assert!(
            na <= 1.0 && nb <= 1.0,
            "compensation exceeded 0 dB: na={na}, nb={nb}"
        );
        assert!((nb - 1.0).abs() < 1e-6);
        assert!((na - 10.0_f64.powf(-12.0 / 20.0)).abs() < 1e-6);

        // Reverse direction: quiet Track A (+6 dB) -> loud Track B (-8 dB).
        let (na2, nb2, ref_db2) = overlap_compensation_gains(6.0, -8.0);
        assert!((ref_db2 - 6.0).abs() < 1e-4);
        assert!(
            na2 <= 1.0 && nb2 <= 1.0,
            "compensation exceeded 0 dB: na2={na2}, nb2={nb2}"
        );
        assert!((na2 - 1.0).abs() < 1e-6);
        assert!((nb2 - 10.0_f64.powf(-14.0 / 20.0)).abs() < 1e-6);

        // Verify hot Track B (0.85 peak) mixed against Track A (-10 dB -> +2 dB) never exceeds
        // Track B's own peak / enters soft-clipping at the end of the overlap!
        let rate = 48_000;
        let frames = rate as usize;
        let a = sine_stereo(rate, 440.0, 0.85, frames);
        let b = sine_stereo(rate, 880.0, 0.85, frames);
        let mixed = mix_overlap_with_gains(&a, &b, rate, 0, 2, frames, false, -10.0, 2.0);
        let max_sample = mixed
            .samples
            .iter()
            .map(|&s| (f64::from(s) / FULL_SCALE).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_sample <= 0.90,
            "overlap compensation clipped or boosted past headroom: peak={max_sample:.4}"
        );
    }

    #[test]
    fn bass_swap_filter_is_all_pass_identity_and_unconditionally_stable() {
        for rate in [8_000, 44_100, 48_000, 96_000, 192_000] {
            let mut filter = BassSwapFilter::new(rate, BASS_SWAP_HZ);
            let input = sine_stereo(rate, 80.0, 0.5, rate as usize);
            let mut max_err = 0.0_f64;
            let mut low_energy = 0.0_f64;
            let mut high_energy = 0.0_f64;
            for (idx, &s) in input.iter().enumerate() {
                let x = f64::from(s) / FULL_SCALE;
                let (lo, hi) = filter.split(idx % 2, x);
                assert!(lo.is_finite() && hi.is_finite());
                max_err = max_err.max((lo + hi - x).abs());
                low_energy += lo * lo;
                high_energy += hi * hi;
            }
            assert!(
                max_err < 1e-12,
                "rate {rate}: low + high != x (err = {max_err})"
            );
            // 80 Hz is below the 150 Hz crossover, so the low band must dominate.
            assert!(
                low_energy > high_energy,
                "rate {rate}: expected 80 Hz energy mostly in low band ({low_energy} vs {high_energy})"
            );
        }

        // Mix two tracks with bass_swap = true and verify finite, bounded, smooth output.
        let rate = 48_000;
        let frames = rate as usize * 4;
        let a = sine_stereo(rate, 60.0, 0.5, frames);
        let b = sine_stereo(rate, 1000.0, 0.5, frames);
        let mixed = mix_overlap(&a, &b, rate, 0, 2, frames, true);
        assert_eq!(mixed.samples.len(), frames * 2);
        assert!(mixed.samples.iter().any(|&s| s != 0));
    }

    #[test]
    fn offline_automix_fallback_renders_bounded_beat_blend_without_analysis() {
        const RATE: u32 = 44_100;
        fn clicks(rate: u32, bpm: f64, secs: usize, hz: f64, phase: f64) -> Vec<i32> {
            let frames = rate as usize * secs;
            let period = 60.0 / bpm * f64::from(rate);
            let phase_frames = phase * f64::from(rate);
            (0..frames)
                .flat_map(|i| {
                    let t = i as f64 - phase_frames;
                    let dt = t.rem_euclid(period) / f64::from(rate);
                    let env = (-dt / 0.02).exp();
                    let x = env * (2.0 * std::f64::consts::PI * hz * dt).sin() * 0.4;
                    let s = (x * 2_143_000_000.0) as i32;
                    [s, s]
                })
                .collect()
        }
        let a = clicks(RATE, 120.0, 6, 180.0, 0.0);
        let b = clicks(RATE, 120.0, 6, 260.0, 0.13);
        let (a_frames, b_frames) = (a.len() / 2, b.len() / 2);
        let plan =
            crate::automix::plan_transition(&a, a_frames, &b, RATE, Some(b_frames), 2, false);
        assert!(
            plan.beat_matched,
            "offline fallback should beat-match: {plan:?}"
        );
        let stitched = stitch_decoders(
            wav_decoder(RATE, &a),
            wav_decoder(RATE, &b),
            TransitionMode::AutoMix,
            false,
            Some(Duration::from_secs(6)),
        )
        .unwrap();
        assert_eq!(stitched.format_a.rate, RATE);
        assert!(stitched.segment_b.is_empty());
        let prefix = plan.a_fade_start_in_tail;
        let overlap = plan
            .overlap_frames_a
            .min(a_frames.saturating_sub(prefix))
            .min(b_frames.saturating_sub(plan.b_intro_skip_frames));
        assert!(overlap > 0);
        let total = stitched.segment_a.len() / 2;
        assert_eq!(total, prefix + b_frames - plan.b_intro_skip_frames);
        assert!(stitched.flip_frame_in_a < a_frames);
        assert_eq!(&stitched.segment_a[..prefix * 2], &a[..prefix * 2]);
        let mixed_end = prefix + overlap;
        assert_ne!(
            &stitched.segment_a[prefix * 2..mixed_end * 2],
            &a[prefix * 2..mixed_end * 2]
        );
        let b_from = plan.b_intro_skip_frames + overlap;
        assert_eq!(stitched.segment_a[mixed_end * 2..], b[b_from * 2..]);
    }
}
