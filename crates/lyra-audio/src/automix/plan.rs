//! Where and how AutoMix blends two songs, decided from Apple's analysis of both.
//!
//! Songs with a steady pulse and tempos in reach are blended bar on bar: the tempo moves from the
//! first song's to the second's over the blend, and the bass changes hands on a bar line.
//! Any other pair keeps its ending: the next song comes in as the first one dies away.

use lyra_core::{LOUDNESS_STEP, SongAnalysis};

/// Furthest apart two tempos may be. At the middle of a blend each song is stretched half of it.
const MAX_TEMPO_GAP: f64 = 0.16;
/// How far one beat may be from the usual length in the stretch that is blended.
const MAX_BEAT_WOBBLE: f64 = 0.15;
/// Share of beats that must stay near the median gap before trusting a pulse.
const MIN_STEADY_SHARE: f64 = 0.85;
/// Plausible beat lengths in seconds (40–240 BPM) for tapping analysis data.
const MIN_BEAT_GAP: f64 = 0.25;
const MAX_BEAT_GAP: f64 = 1.5;
/// At most half of a blend may be filled by extrapolating past Apple's beat list.
const MAX_EXTRAPOLATED_SHARE: f64 = 0.5;
/// How many nearby phrase/bar starts to score for vocal avoidance.
const MAX_START_CANDIDATES: usize = 12;
/// Blend lengths in bars, longest first.
const BARS: [usize; 3] = [8, 4, 2];
const MIN_SECS: f64 = 4.0;
const MAX_SECS: f64 = 16.0;
/// The most of a song's ending a blend may leave out.
const MAX_CUT_SECS: f64 = 12.0;
/// How far a blend moves back to start with a phrase, and the most of the next song's opening it
/// skips so that the two songs do not sing over each other.
const PHRASE_REACH_SECS: f64 = 8.0;
/// A song has died away this far below its usual level.
const FADED_DB: f32 = 12.0;
const SILENT_DB: f32 = 30.0;
/// Longest the next song plays over a dying ending.
const MAX_ENDING_SECS: f64 = 6.0;
const MIN_ENDING_SECS: f64 = 0.5;
/// Shortest natural fade-out that counts as a dying ending; shorter endings crossfade smoothly.
const DYING_ENDING_SECS: f64 = 2.0;
/// Target equal-power blend length when tempos do not match and Track A ends abruptly.
const ABRUPT_ENDING_SECS: f64 = 3.5;
const MIN_ABRUPT_ENDING_SECS: f64 = 2.0;
/// Share of a blend in which both songs may sing before a shorter one is better.
const MAX_CLASH: f64 = 0.35;

/// One moment of a blend, in seconds: since its start, in the first song and in the second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moment {
    pub at: f64,
    pub from: f64,
    pub to: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MixPlan {
    /// The blend's start, every beat in it, and its end.
    pub grid: Vec<Moment>,
    /// Bar on bar. Otherwise the next song comes in over the ending.
    pub beats: bool,
    /// When `beats` is false: fade the incoming song in smoothly (abrupt loud ending) instead of
    /// entering immediately at full level over a quiet dying outro.
    pub fade_in: bool,
}

impl MixPlan {
    pub fn length(&self) -> f64 {
        self.last().at
    }

    pub fn first(&self) -> Moment {
        self.grid[0]
    }

    pub fn last(&self) -> Moment {
        self.grid[self.grid.len() - 1]
    }
}

/// What to do between two analysed songs.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Apple asks for one of the songs to be left whole.
    LeaveWhole,
    Mix(MixPlan),
    /// The analysis does not say enough, or the song is already past the point.
    Unknown,
}

/// `earliest` is the first second of `a` a blend can still start at. `apart` asks for a plan that
/// works without playing both songs at once.
pub fn decide(a: &SongAnalysis, b: &SongAnalysis, earliest: f64, apart: bool) -> Decision {
    if !a.mixable || !b.mixable {
        return Decision::LeaveWhole;
    }
    let on_the_beat = (!apart).then(|| blend(a, b, earliest)).flatten();
    let mix = on_the_beat.or_else(|| ending(a, b, earliest));
    mix.map_or(Decision::Unknown, Decision::Mix)
}

fn ordered(times: &[f64]) -> bool {
    times.iter().all(|t| t.is_finite()) && times.windows(2).all(|w| w[0] <= w[1])
}

fn add_start(starts: &mut Vec<f64>, t: f64, floor: f64, latest: f64, half: f64) {
    if t >= floor - 1e-6
        && t <= latest + half + 1e-6
        && !starts.iter().any(|&seen| (seen - t).abs() < 0.03)
    {
        starts.push(t);
    }
}

fn blend(a: &SongAnalysis, b: &SongAnalysis, earliest: f64) -> Option<MixPlan> {
    if !ordered(&a.beats) || !ordered(&b.beats) {
        return None;
    }
    let end = faded_at(a)?;
    // A long quiet ending is part of the song.
    if silent_at(a).is_some_and(|silent| silent - end > MAX_CUT_SECS) {
        return None;
    }
    let opening = b.bars.iter().position(|&bar| bar >= starts_at(b) - 0.05)?;
    let keys_fit = match (a.key_end, b.key_start) {
        (Some(x), Some(y)) => x.fits(y),
        _ => true,
    };
    let mut best: Option<(f64, MixPlan)> = None;
    for bars in BARS {
        // Over clashing keys, a long blend is a long dissonance.
        if !keys_fit && bars > 4 {
            continue;
        }
        let opening_bar = b.bars[opening];
        let reach_end = opening_bar + PHRASE_REACH_SECS;
        let first_heard = starts_at(b) - 0.05;
        // Consider the next song's phrases within reach, with bars as fallback.
        let mut entries: Vec<(f64, bool)> = b
            .phrases
            .iter()
            .copied()
            .filter(|&t| t >= first_heard && t <= reach_end + 1e-6)
            .map(|t| (t, true))
            .collect();
        entries.extend(
            b.bars[opening..]
                .iter()
                .copied()
                .take_while(|&entry| entry <= reach_end + 1e-6)
                .map(|t| (t, false)),
        );
        entries.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut deduped: Vec<(f64, bool)> = Vec::with_capacity(entries.len());
        for (time, is_phrase) in entries {
            if let Some(last) = deduped.last_mut()
                && (last.0 - time).abs() < 0.03
            {
                last.1 |= is_phrase;
            } else {
                deduped.push((time, is_phrase));
            }
        }
        let mut pick: Option<(f64, bool, Vec<Moment>)> = None;
        for (entry, is_phrase) in deduped {
            for grid in aligned_candidates(a, b, entry, bars, earliest, end) {
                let length = grid[grid.len() - 1].at;
                if !(MIN_SECS..=MAX_SECS).contains(&length) {
                    continue;
                }
                let voices = clash(a, b, &grid);
                let better = match &pick {
                    None => true,
                    Some((best_voices, best_is_phrase, best_grid)) => {
                        let best_len = best_grid[best_grid.len() - 1].at;
                        voices < *best_voices - 0.1
                            || (*best_voices > MAX_CLASH
                                && voices <= *best_voices + 0.02
                                && length < best_len - 1e-6)
                            || (!*best_is_phrase && is_phrase && voices <= *best_voices + 1e-9)
                    }
                };
                if better {
                    pick = Some((voices, is_phrase, grid));
                }
            }
        }
        let Some((voices, _, grid)) = pick else {
            continue;
        };
        let length = grid[grid.len() - 1].at;
        let better = match &best {
            None => true,
            Some((best_voices, best_plan)) => {
                voices < *best_voices - 0.1
                    || (*best_voices > MAX_CLASH
                        && voices <= *best_voices + 0.02
                        && length < best_plan.last().at - 1e-6)
            }
        };
        if better {
            best = Some((
                voices,
                MixPlan {
                    grid,
                    beats: true,
                    fade_in: false,
                },
            ));
        }
        if voices <= MAX_CLASH {
            break;
        }
    }
    best.map(|(_, plan)| plan)
}

fn tempo_steps(a_beat: f64, b_beat: f64) -> Option<(usize, usize)> {
    if !(MIN_BEAT_GAP..=MAX_BEAT_GAP).contains(&a_beat)
        || !(MIN_BEAT_GAP..=MAX_BEAT_GAP).contains(&b_beat)
    {
        return None;
    }
    // One song may count twice as fast as the other for the same pulse.
    [(1, 1), (2, 1), (1, 2)]
        .into_iter()
        .map(|(x, y)| ((x as f64 * a_beat / (y as f64 * b_beat)).ln().abs(), (x, y)))
        .min_by(|x, y| x.0.total_cmp(&y.0))
        .filter(|(gap, _)| *gap <= MAX_TEMPO_GAP)
        .map(|(_, steps)| steps)
}

/// Follows `count` beats of `a` from `from_idx`, extending Apple's pulse past the end
/// of its beat list only for a bounded part of the blend.
fn beat_path(
    beats: &[f64],
    from_idx: usize,
    step: usize,
    count: usize,
    usual: f64,
    duration: f64,
) -> Option<Vec<f64>> {
    let last_index = beats.len().checked_sub(1)?;
    let mut out = Vec::with_capacity(count + 1);
    let mut extrapolated = 0usize;
    for k in 0..=count {
        let index = from_idx.checked_add(k.checked_mul(step)?)?;
        let known = beats[index.min(last_index)];
        let past = (index + 1).saturating_sub(beats.len());
        if past > 0 {
            extrapolated += 1;
        }
        let t = known + past as f64 * usual;
        if t > duration {
            return None;
        }
        out.push(t);
    }
    if extrapolated as f64 > out.len() as f64 * MAX_EXTRAPOLATED_SHARE {
        return None;
    }
    Some(out)
}

fn grid_from_paths(from: &[f64], to: &[f64]) -> Option<Vec<Moment>> {
    if from.len() != to.len() || from.len() < 2 {
        return None;
    }
    let beats = from.len() - 1;
    let mut grid = Vec::with_capacity(beats + 1);
    grid.push(Moment {
        at: 0.0,
        from: from[0],
        to: to[0],
    });
    let mut at = 0.0;
    for k in 0..beats {
        let share = (k as f64 + 0.5) / beats as f64;
        at += (from[k + 1] - from[k]) * (1.0 - share) + (to[k + 1] - to[k]) * share;
        grid.push(Moment {
            at,
            from: from[k + 1],
            to: to[k + 1],
        });
    }
    Some(grid)
}

/// Candidate `bars`-bar grids ending near `end`, laid beat on beat over `b` from `entry`.
/// Phrase/bar starts in the first song are scored as well so a nearby instrumental phrase
/// can keep two vocal parts apart.
fn aligned_candidates(
    a: &SongAnalysis,
    b: &SongAnalysis,
    entry: f64,
    bars: usize,
    earliest: f64,
    end: f64,
) -> Vec<Vec<Moment>> {
    let Some(b_from) = b.beats.iter().position(|&t| (t - entry).abs() < 0.03) else {
        return Vec::new();
    };
    let Some(b_beat) = usual_gap(&b.beats[b_from..], 32) else {
        return Vec::new();
    };
    let a_until = a.beats.partition_point(|&t| t <= end);
    if a_until == 0 || a.beats.is_empty() {
        return Vec::new();
    }
    let Some(a_beat) = usual_gap(&a.beats[a_until.saturating_sub(32)..a_until], 32) else {
        return Vec::new();
    };
    let Some((a_step, b_step)) = tempo_steps(a_beat, b_beat) else {
        return Vec::new();
    };
    let beats = bars * 4;
    let mut to = Vec::with_capacity(beats + 1);
    for k in 0..=beats {
        let Some(&t) = b.beats.get(b_from + k * b_step) else {
            return Vec::new();
        };
        to.push(t);
    }
    if !steady(&to) {
        return Vec::new();
    }

    let span = beats as f64 * a_step as f64 * a_beat;
    let latest = end - span;
    let floor = earliest.max(latest - MAX_CUT_SECS);
    let reach_floor = floor.max(latest - PHRASE_REACH_SECS);
    let half = a_beat / 2.0;
    let mut starts = Vec::new();
    let mut phrases: Vec<f64> = a
        .phrases
        .iter()
        .copied()
        .filter(|&t| t >= reach_floor - 1e-6 && t <= latest + half + 1e-6)
        .collect();
    phrases.sort_by(f64::total_cmp);
    phrases.reverse();
    for t in phrases.into_iter().take(MAX_START_CANDIDATES) {
        add_start(&mut starts, t, floor, latest, half);
    }
    let mut bars_marks: Vec<f64> = a
        .bars
        .iter()
        .copied()
        .filter(|&t| t >= floor - 1e-6 && t <= latest + half + 1e-6)
        .collect();
    bars_marks.sort_by(f64::total_cmp);
    bars_marks.reverse();
    for t in bars_marks.into_iter().take(MAX_START_CANDIDATES) {
        add_start(&mut starts, t, floor, latest, half);
    }
    if starts.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    for start in starts {
        let Some(a_from) = a.beats.iter().position(|&t| (t - start).abs() < 0.03) else {
            continue;
        };
        let Some(from) = beat_path(&a.beats, a_from, a_step, beats, a_beat, a.duration) else {
            continue;
        };
        if !steady(&from) {
            continue;
        }
        if let Some(grid) = grid_from_paths(&from, &to) {
            out.push(grid);
        }
    }
    out
}

/// The next song under the first one's dying seconds, or a smooth equal-power blend across the
/// closing seconds when the first song ends loud without a natural fade-out.
fn ending(a: &SongAnalysis, b: &SongAnalysis, earliest: f64) -> Option<MixPlan> {
    let silent = silent_at(a)?;
    let faded = faded_at(a)?;
    let to = starts_at(b).min(b.bars.first().copied().unwrap_or(f64::MAX));
    let dying_span = silent - faded;

    let (start, fade_in) = if dying_span >= DYING_ENDING_SECS {
        let target = faded.max(silent - MAX_ENDING_SECS);
        let beat = a
            .beats
            .iter()
            .copied()
            .filter(|&t| {
                (t - target).abs() < 0.35
                    && t <= silent - MIN_ENDING_SECS
                    && t >= silent - MAX_ENDING_SECS
            })
            .min_by(|x, y| (x - target).abs().total_cmp(&(y - target).abs()));
        let start = beat.unwrap_or(target);
        if start < earliest {
            return None;
        }
        (start, false)
    } else {
        let target = (silent - ABRUPT_ENDING_SECS).max(0.0);
        let beat = a
            .beats
            .iter()
            .copied()
            .filter(|&t| {
                (t - target).abs() < 0.5
                    && t <= silent - MIN_ABRUPT_ENDING_SECS
                    && t >= silent - MAX_ENDING_SECS
            })
            .min_by(|x, y| (x - target).abs().total_cmp(&(y - target).abs()));
        let mut start = beat.unwrap_or(target).max(silent - MAX_ENDING_SECS);
        if start < earliest {
            if silent - earliest >= MIN_ABRUPT_ENDING_SECS {
                start = earliest;
            } else {
                return None;
            }
        }
        (start, true)
    };

    let length = silent - start;
    if length < MIN_ENDING_SECS || (b.duration > 0.0 && to + length > b.duration) {
        return None;
    }
    let grid = vec![
        Moment {
            at: 0.0,
            from: start,
            to,
        },
        Moment {
            at: length,
            from: silent,
            to: to + length,
        },
    ];
    // Over a natural dying ending the incoming song normally enters dry. If both
    // parts still sing through it, use the smoother equal-power entry instead.
    let fade_in = fade_in || clash(a, b, &grid) > MAX_CLASH;
    Some(MixPlan {
        grid,
        beats: false,
        fade_in,
    })
}

/// The level a song usually plays at.
fn usual_level(song: &SongAnalysis) -> Option<f32> {
    let mut levels = song.loudness.clone();
    levels.sort_by(f32::total_cmp);
    levels.get(levels.len() * 6 / 10).copied()
}

/// Where the song stays `below` its usual level until the end.
fn quiet_from(song: &SongAnalysis, below: f32) -> Option<f64> {
    let level = usual_level(song)? - below;
    let last = song.loudness.iter().rposition(|&db| db >= level)?;
    // A value covers the second it starts.
    Some(((last + 2) as f64 * LOUDNESS_STEP).min(song.duration))
}

fn faded_at(song: &SongAnalysis) -> Option<f64> {
    quiet_from(song, FADED_DB)
}

fn silent_at(song: &SongAnalysis) -> Option<f64> {
    quiet_from(song, SILENT_DB)
}

/// Where the song can first be heard.
fn starts_at(song: &SongAnalysis) -> f64 {
    let first = usual_level(song).and_then(|level| {
        let heard = |&db: &f32| db >= level - SILENT_DB;
        song.loudness.iter().position(heard)
    });
    first.unwrap_or(0) as f64 * LOUDNESS_STEP
}

/// The median gap over at most `count` beats, rejecting implausible pulse lengths.
fn usual_gap(beats: &[f64], count: usize) -> Option<f64> {
    let mut gaps: Vec<f64> = beats.windows(2).take(count).map(|w| w[1] - w[0]).collect();
    if gaps.len() < 7 {
        return None;
    }
    gaps.sort_by(f64::total_cmp);
    Some(gaps[gaps.len() / 2]).filter(|gap| (MIN_BEAT_GAP..=MAX_BEAT_GAP).contains(gap))
}

/// A pulse is steady when most consecutive gaps stay within [`MAX_BEAT_WOBBLE`]
/// of the median; isolated irregular or missing beats must not steer a blend.
fn steady(beats: &[f64]) -> bool {
    if beats.len() < 8 {
        return false;
    }
    let Some(usual) = usual_gap(beats, beats.len()) else {
        return false;
    };
    let mut near = 0usize;
    for w in beats.windows(2) {
        let gap = w[1] - w[0];
        if gap <= 0.0 {
            return false;
        }
        if ((gap / usual) - 1.0).abs() <= MAX_BEAT_WOBBLE {
            near += 1;
        }
    }
    near as f64 >= (beats.len() - 1) as f64 * MIN_STEADY_SHARE
}

/// Share of `[from, to]` covered by the union of a song's vocal intervals.
fn sung_share(song: &SongAnalysis, from: f64, to: f64) -> f64 {
    if to <= from {
        return 0.0;
    }
    let mut strengths: Vec<(f64, f64)> = song
        .vocals
        .iter()
        .copied()
        .filter(|&(start, end)| start.is_finite() && end.is_finite() && end > start)
        .map(|(start, end)| (start.max(from), end.min(to)))
        .filter(|&(start, end)| end > start)
        .collect();
    if strengths.is_empty() {
        return 0.0;
    }
    strengths.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut covered = 0.0;
    let (mut current_start, mut current_end) = strengths[0];
    for &(start, end) in &strengths[1..] {
        if start <= current_end {
            current_end = current_end.max(end);
        } else {
            covered += current_end - current_start;
            current_start = start;
            current_end = end;
        }
    }
    covered += current_end - current_start;
    (covered / (to - from)).clamp(0.0, 1.0)
}

/// The share of the blend in which both songs sing.
fn clash(a: &SongAnalysis, b: &SongAnalysis, grid: &[Moment]) -> f64 {
    let sings = |song: &SongAnalysis, from: f64, to: f64| sung_share(song, from, to) > 0.3;
    let both = grid
        .windows(2)
        .filter(|w| sings(a, w[0].from, w[1].from) && sings(b, w[0].to, w[1].to))
        .count();
    both as f64 / (grid.len() - 1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_core::MusicalKey;

    /// A steady song in four-four with a phrase every four bars, fading over its last `fade` seconds.
    fn song(bpm: f64, secs: f64, fade: f64) -> SongAnalysis {
        let beat = 60.0 / bpm;
        let beats: Vec<f64> = (0..)
            .map(|k| k as f64 * beat)
            .take_while(|t| *t < secs)
            .collect();
        let bars: Vec<f64> = beats.iter().copied().step_by(4).collect();
        let phrases = bars.iter().copied().step_by(4).collect();
        let loudness = (0..(secs / LOUDNESS_STEP) as usize)
            .map(|i| {
                let left = secs - i as f64 * LOUDNESS_STEP;
                if left < fade {
                    (-10.0 - 40.0 * (1.0 - left / fade)) as f32
                } else {
                    -10.0
                }
            })
            .collect();
        SongAnalysis {
            mixable: true,
            duration: secs,
            beats,
            bars,
            phrases,
            loudness,
            fade_out: (fade > 0.0).then_some((secs - fade, secs)),
            ..SongAnalysis::default()
        }
    }

    fn mix(a: &SongAnalysis, b: &SongAnalysis, earliest: f64) -> MixPlan {
        match decide(a, b, earliest, false) {
            Decision::Mix(plan) => plan,
            other => panic!("{other:?}"),
        }
    }

    fn on(marks: &[f64], t: f64) -> bool {
        marks.iter().any(|m| (m - t).abs() < 1e-6)
    }

    #[test]
    fn close_tempos_meet_bar_on_bar_from_a_phrase() {
        let (a, b) = (song(120.0, 200.0, 10.0), song(126.0, 200.0, 10.0));
        let plan = mix(&a, &b, 100.0);
        assert!(plan.beats);
        assert_eq!(plan.grid.len(), 33, "eight bars");
        assert!(on(&a.phrases, plan.first().from));
        assert_eq!(plan.first().to, 0.0);
        assert!(plan.last().from <= faded_at(&a).unwrap() + 0.3);
        // The first beat lasts as long as the first song's and the last as long as the second's.
        let gap = |k: usize| plan.grid[k + 1].at - plan.grid[k].at;
        assert!((gap(0) - 0.5).abs() < 1e-3);
        assert!((gap(31) - 60.0 / 126.0).abs() < 1e-3);
        assert!(plan.grid.windows(2).all(|w| w[1].at > w[0].at));
        // The bass can change hands in the middle, on a bar line of both songs.
        let middle = plan.grid[16];
        assert!(on(&a.bars, middle.from) && on(&b.bars, middle.to));
    }

    #[test]
    fn a_long_quiet_ending_is_played() {
        let (mut a, b) = (song(120.0, 200.0, 0.0), song(126.0, 200.0, 0.0));
        let quiet = a.loudness.len() - (30.0 / LOUDNESS_STEP) as usize;
        a.loudness[quiet..].fill(-24.0);
        let plan = mix(&a, &b, 100.0);
        assert!(!plan.beats);
        assert!(plan.last().from > 195.0, "cut at {}", plan.last().from);
    }

    #[test]
    fn half_time_counts_as_the_same_pulse() {
        let plan = mix(&song(172.0, 200.0, 0.0), &song(86.0, 200.0, 0.0), 100.0);
        assert!(plan.beats);
        let step = plan.grid[1];
        assert!((step.from - plan.first().from - 2.0 * 60.0 / 172.0).abs() < 1e-6);
        assert!((step.to - 60.0 / 86.0).abs() < 1e-6);
    }

    #[test]
    fn tempos_out_of_reach_keep_the_ending() {
        let (a, b) = (song(90.0, 200.0, 12.0), song(128.0, 200.0, 0.0));
        let plan = mix(&a, &b, 100.0);
        assert!(!plan.beats);
        assert!(!plan.fade_in, "natural dying fade keeps incoming song dry");
        let faded = faded_at(&a).unwrap();
        assert!((plan.first().from - faded).abs() < 0.4);
        assert!(plan.length() <= MAX_ENDING_SECS && plan.length() >= DYING_ENDING_SECS);
        // A song that ends loud without fading gets a smooth multi-second crossfade instead of a blink.
        let plan = mix(&song(90.0, 200.0, 0.0), &b, 100.0);
        assert!(!plan.beats);
        assert!(plan.fade_in);
        assert!(
            (MIN_ABRUPT_ENDING_SECS..=MAX_ENDING_SECS).contains(&plan.length()),
            "unexpected abrupt ending length: {}",
            plan.length()
        );
        assert!(plan.last().from > 199.0);
    }

    #[test]
    fn moderate_tempo_gaps_up_to_sixteen_percent_still_beat_match() {
        // 108 BPM into 122 BPM (~12.2% apart) stretches cleanly without pitch shift.
        let (a, b) = (song(108.0, 200.0, 8.0), song(122.0, 200.0, 8.0));
        let plan = mix(&a, &b, 100.0);
        assert!(plan.beats);
        assert!(!plan.fade_in);
    }

    #[test]
    fn a_song_that_loses_its_pulse_is_not_beat_matched() {
        let mut a = song(120.0, 200.0, 0.0);
        for (k, beat) in a.beats.iter_mut().enumerate() {
            *beat += if k % 2 == 0 { 0.1 } else { 0.0 };
        }
        a.bars = a.beats.iter().copied().step_by(4).collect();
        assert!(!mix(&a, &song(120.0, 200.0, 0.0), 100.0).beats);
    }

    #[test]
    fn clashing_keys_shorten_the_blend() {
        let (mut a, mut b) = (song(124.0, 200.0, 0.0), song(124.0, 200.0, 0.0));
        a.key_end = MusicalKey::parse("C", "major");
        b.key_start = MusicalKey::parse("G", "major");
        assert_eq!(mix(&a, &b, 100.0).grid.len(), 33);
        b.key_start = MusicalKey::parse("F#", "major");
        assert_eq!(mix(&a, &b, 100.0).grid.len(), 17);
    }

    #[test]
    fn the_voices_are_kept_apart_when_a_bar_nearby_allows_it() {
        let (mut a, mut b) = (song(120.0, 200.0, 0.0), song(120.0, 200.0, 0.0));
        a.vocals = vec![(0.0, 200.0)];
        // Sings for its first two bars, then plays on alone. The 8 s phrase and
        // 4 s bar are both vocal-free, so the phrase entry is preferred.
        b.vocals = vec![(0.0, 4.0), (60.0, 90.0)];
        let plan = mix(&a, &b, 100.0);
        assert_eq!(clash(&a, &b, &plan.grid), 0.0);
        assert_eq!(plan.first().to, 8.0);
    }

    #[test]
    fn songs_apple_protects_stay_whole_and_late_plans_are_refused() {
        let (mut a, b) = (song(120.0, 200.0, 0.0), song(120.0, 200.0, 0.0));
        assert_eq!(decide(&a, &b, 199.9, false), Decision::Unknown);
        a.mixable = false;
        assert_eq!(decide(&a, &b, 0.0, false), Decision::LeaveWhole);
        let unmeasured = SongAnalysis {
            mixable: true,
            ..SongAnalysis::default()
        };
        assert_eq!(decide(&unmeasured, &b, 0.0, false), Decision::Unknown);
    }

    #[test]
    fn a_blend_that_can_no_longer_start_early_starts_later() {
        let (a, b) = (song(120.0, 200.0, 0.0), song(120.0, 200.0, 0.0));
        let plan = mix(&a, &b, 189.0);
        assert!(plan.beats && plan.first().from >= 189.0);
    }

    #[test]
    fn double_time_incoming_song_matches_on_the_same_pulse() {
        let (a, b) = (song(86.0, 200.0, 0.0), song(172.0, 200.0, 0.0));
        let plan = mix(&a, &b, 100.0);
        assert!(plan.beats);
        let first = plan.first();
        assert!(on(&a.phrases, first.from) || on(&a.bars, first.from));
        let step = plan.grid[1];
        assert!((step.from - first.from - 60.0 / 86.0).abs() < 1e-6);
        assert!((step.to - first.to - 2.0 * 60.0 / 172.0).abs() < 1e-6);
    }

    #[test]
    fn missing_beats_and_short_songs_do_not_get_untrusted_beat_plans() {
        let (mut a, b) = (song(120.0, 200.0, 10.0), song(120.0, 200.0, 10.0));
        // Drop a quarter of the beats so the median still looks like 120 BPM,
        // but too many gaps are irregular to trust the grid.
        let mut dropped = 0usize;
        a.beats = a
            .beats
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(index, t)| {
                if index % 4 == 2 {
                    dropped += 1;
                    None
                } else {
                    Some(t)
                }
            })
            .collect();
        assert!(dropped > 0);
        a.bars = a.beats.iter().copied().step_by(4).collect();
        a.phrases = a.bars.iter().copied().step_by(4).collect();
        let plan = mix(&a, &b, 100.0);
        assert!(!plan.beats);
        assert!(!plan.fade_in);

        let short_a = song(120.0, 3.0, 0.0);
        let short_b = song(120.0, 3.0, 0.0);
        let short_plan = mix(&short_a, &short_b, 0.0);
        assert!(!short_plan.beats);
        assert!(short_plan.first().from >= 0.0);
        assert!(short_plan.last().from <= 3.0 + 1e-9);
        assert!(short_plan.last().to <= 3.0 + 1e-9);
    }

    #[test]
    fn b_entry_phrases_within_reach_are_preferred_over_equal_clash_bars() {
        let (mut a, mut b) = (song(120.0, 200.0, 0.0), song(120.0, 200.0, 0.0));
        a.vocals = vec![(0.0, 200.0)];
        b.vocals = vec![(0.0, 2.0)];
        // The 2 s bar is vocal-free and earlier, but the 3 s phrase has the same
        // clash and is preferred.
        b.phrases.push(3.0);
        let plan = mix(&a, &b, 100.0);
        assert_eq!(plan.first().to, 3.0);
        assert_eq!(clash(&a, &b, &plan.grid), 0.0);
    }

    #[test]
    fn overlapping_vocals_count_once_and_long_clashes_prefer_shorter_blends() {
        let song_with_lines = |lines: Vec<(f64, f64)>| {
            let mut s = song(120.0, 200.0, 0.0);
            s.vocals = lines;
            s
        };
        let overlapped = song_with_lines(vec![(10.0, 11.0), (10.5, 11.5)]);
        assert!((sung_share(&overlapped, 10.0, 12.0) - 0.75).abs() < 1e-6);
        // Overlapping lines count once, so their union saturates at full coverage.
        assert!((sung_share(&overlapped, 10.0, 11.5) - 1.0).abs() < 1e-6);

        let a = song_with_lines(vec![(0.0, 200.0)]);
        let b = song_with_lines(vec![(0.0, 200.0)]);
        let plan = mix(&a, &b, 100.0);
        assert!(plan.beats);
        assert!(clash(&a, &b, &plan.grid) > MAX_CLASH);
        assert_eq!(plan.grid.len(), 9, "two bars instead of sixteen seconds");
    }
}
