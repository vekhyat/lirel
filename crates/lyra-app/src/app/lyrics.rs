//! Synchronised lyric selection, word-fill cadence, and auto-scroll following.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use lyra_core::{LyricLine, LyricWord, Lyrics, PlayerState};
use rune::Tx;
use unicode_segmentation::UnicodeSegmentation;

use super::{Load, Lyra, Panel};
use crate::theme::LyricsType;
use crate::ui::lyrics::shown;
use crate::ui::mini::MiniStyle;

/// How long a backing vocal takes to light up, and to go out after its last word.
const BACKING_FADE_MS: f64 = 250.0;

/// A single eased movement across the cue. Short lines share their available
/// time between the incoming and outgoing movements so the two never overlap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Glide {
    from: usize,
    to: usize,
    fraction: f32,
}

/// The line that the lyrics move to before or after line `i`. Backing vocals are not one.
fn lead_before(ly: &Lyrics, i: usize) -> Option<usize> {
    ly.lines[..i].iter().rposition(|l| !l.background)
}

fn lead_after(ly: &Lyrics, i: usize) -> Option<usize> {
    let rest = &ly.lines[i + 1..];
    rest.iter().position(|l| !l.background).map(|n| i + 1 + n)
}

/// When line `i` lights up. For a lead this is also when the lyrics move to it.
fn arrival(ly: &Lyrics, i: usize) -> (f64, f64) {
    let cue = ly.lines[i].start_ms as f64;
    if ly.lines[i].background {
        return (cue, cue + BACKING_FADE_MS);
    }
    let start = |i: usize| ly.lines[i].start_ms as f64;
    let before = cue - lead_before(ly, i).map_or(0.0, start);
    let after = lead_after(ly, i).map_or(1000.0, |next| start(next) - cue);
    (
        cue - (before.max(0.0) * 0.36).min(230.0),
        cue + (after.max(0.0) * 0.64).min(410.0),
    )
}

/// When line `i` goes out: as the next one arrives, or once it is sung if that is later.
fn departure(ly: &Lyrics, i: usize) -> Option<(f64, f64)> {
    let end = ly.lines[i].end_ms as f64;
    if ly.lines[i].background {
        return Some((end, end + BACKING_FADE_MS));
    }
    let (from, to) = arrival(ly, lead_after(ly, i)?);
    let late = (end - from).max(0.0);
    Some((from + late, to + late))
}

fn ease((from, to): (f64, f64), pos: f64) -> f32 {
    if pos >= to {
        return 1.0;
    }
    let f = ((pos - from) / (to - from)).max(0.0) as f32;
    f * f * (3.0 - 2.0 * f)
}

/// CSS cubic-bezier(0, 0, 0.58, 1).
fn ease_out(u: f32) -> f32 {
    if u <= 0.0 {
        return 0.0;
    }
    if u >= 1.0 {
        return 1.0;
    }
    let x = f64::from(u);
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..18 {
        let t = (lo + hi) * 0.5;
        let at = 1.74 * t * t - 0.74 * t * t * t;
        if at < x {
            lo = t;
        } else {
            hi = t;
        }
    }
    let t = (lo + hi) * 0.5;
    (3.0 * t * t - 2.0 * t * t * t) as f32
}

fn smooth(t: f64) -> f32 {
    let t = t.clamp(0.0, 1.0);
    (t * t * (3.0 - 2.0 * t)) as f32
}

// The times are the ones of Apple Music's phone app. A word rises for `RISE_MS` from its start;
// one held for `HOLD_MS` with at most `HOLD_GRAPHEMES` letters moves letter by letter.
const HOLD_MS: f64 = 1000.0;
const HOLD_GRAPHEMES: usize = 7;
const HOLD_STAGGER: f64 = 0.4;
const RISE_MS: f64 = 730.0;

/// The byte range and color sweep of one timed slice inside a word.
#[derive(Clone, Debug, PartialEq)]
pub struct PieceSlice {
    pub range: Range<usize>,
    pub sweep: (f64, f64),
}

/// The timed slices of a whole displayed word, shared by its held letters.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub range: Range<usize>,
    pub slices: Vec<PieceSlice>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Held {
    swell: f32,
    d_per_n: f32,
}

/// A part of a word-timed line that rises on its own.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    /// Byte range in the line text, trimmed of whitespace.
    pub range: Range<usize>,
    /// Start of the rise, in milliseconds.
    pub start: f64,
    held: Option<Held>,
    /// The whole word that this piece sweeps across.
    pub word: Rc<Word>,
}

impl Piece {
    /// How far the piece has risen, from 0 to 1.
    pub fn rise(&self, pos: f64) -> f32 {
        let u = ((pos - self.start) / RISE_MS).clamp(0.0, 1.0) as f32;
        ease_out(u)
    }

    /// Whether the piece has started to sweep or lift.
    pub fn begun(&self, pos: f64) -> bool {
        pos >= self.word.slices[0].sweep.0
    }

    /// The shared swell and glow envelope of a held letter, from 0 to 1 to 0.
    pub fn envelope(&self, pos: f64) -> f32 {
        let Some(held) = self.held else { return 0.0 };
        let t = (pos - self.start) / 1000.0;
        let up = 0.3 + 1.2 * f64::from(held.d_per_n);
        let down = RISE_MS / 1000.0;
        if t <= 0.0 || t >= up + down {
            0.0
        } else if t < up {
            smooth(t / up)
        } else {
            1.0 - smooth((t - up) / down)
        }
    }

    /// Peak swell of a held letter, as a fraction of the font size.
    pub fn swell(&self) -> f32 {
        self.held.map_or(0.0, |h| h.swell)
    }

    /// Seconds per letter, D / N, of a held word.
    pub fn d_per_n(&self) -> f32 {
        self.held.map_or(0.0, |h| h.d_per_n)
    }

    fn envelope_end(&self) -> Option<f64> {
        let held = self.held?;
        let up = 0.3 + 1.2 * f64::from(held.d_per_n);
        Some(self.start + (up + RISE_MS / 1000.0) * 1000.0)
    }
}

fn no_space_script(c: char) -> bool {
    matches!(
        c as u32,
        0x0E00..=0x0EFF
            | 0x1000..=0x109F
            | 0x1780..=0x17FF
            | 0x2E80..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF66..=0xFF9F
            | 0x20000..=0x3FFFF
    )
}

fn has_no_space(text: &str) -> bool {
    text.chars().any(no_space_script)
}

fn has_indic(text: &str) -> bool {
    text.chars().any(|c| matches!(c as u32, 0x0900..=0x0DFF))
}

fn has_rtl(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x0590..=0x08FF
                | 0xFB1D..=0xFDFF
                | 0xFE70..=0xFEFC
                | 0x10800..=0x10FFF
                | 0x1E800..=0x1EFFF
        )
    })
}

/// Splits a line's timed slices into the pieces that rise on their own. A line with text that
/// runs from right to left has none. `apart` tells whether the letters of a word can be drawn
/// one by one.
pub fn pieces(words: &[LyricWord], apart: impl Fn(&str) -> bool) -> Vec<Piece> {
    struct Slice<'a> {
        range: Range<usize>,
        text: &'a str,
        start: f64,
        end: f64,
    }
    if words.iter().any(|w| has_rtl(&w.text)) {
        return Vec::new();
    }
    let mut timed = Vec::with_capacity(words.len());
    let mut byte = 0;
    for w in words {
        let trimmed = w.text.trim();
        if !trimmed.is_empty() {
            let lead = w.text.len() - w.text.trim_start().len();
            let start = w.start_ms as f64;
            let end = w.end_ms.max(w.start_ms.saturating_add(1)) as f64;
            timed.push(Slice {
                range: byte + lead..byte + lead + trimmed.len(),
                text: trimmed,
                start,
                end,
            });
        }
        byte += w.text.len();
    }
    let mut out = Vec::with_capacity(timed.len());
    let mut i = 0;
    while i < timed.len() {
        let mut j = i + 1;
        while j < timed.len()
            && timed[j].range.start == timed[j - 1].range.end
            && !has_no_space(timed[j - 1].text)
            && !has_no_space(timed[j].text)
        {
            j += 1;
        }
        let cluster = &timed[i..j];
        let joined;
        let text = if cluster.len() == 1 {
            cluster[0].text
        } else {
            joined = cluster.iter().map(|s| s.text).collect::<String>();
            joined.as_str()
        };
        let range = cluster[0].range.start..cluster[cluster.len() - 1].range.end;
        let mut slices = cluster
            .iter()
            .map(|s| PieceSlice {
                range: s.range.clone(),
                sweep: (s.start, s.end),
            })
            .collect::<Vec<_>>();
        // One sweep crosses the word, so an overlapping slice hands over to the next one.
        for k in 1..slices.len() {
            let next = slices[k].sweep.0;
            let (start, end) = slices[k - 1].sweep;
            slices[k - 1].sweep.1 = end.min(next).max(start);
        }
        let word = Rc::new(Word {
            range: range.clone(),
            slices,
        });
        let start = cluster[0].start;
        let end = cluster.iter().map(|s| s.end).fold(start, f64::max);
        let duration = end - start;
        let graphemes = text.graphemes(true).count();
        let indic = cluster.iter().any(|s| has_indic(s.text));
        if !indic && duration >= HOLD_MS && graphemes <= HOLD_GRAPHEMES && apart(text) {
            let total = duration / 1000.0;
            let n = graphemes.max(1) as f64;
            let held = Held {
                swell: (0.038 * (total - 0.65)).clamp(0.0, 0.05) as f32,
                d_per_n: (total / n) as f32,
            };
            let stagger = HOLD_STAGGER * duration / n;
            for (l, (b, letter)) in text.grapheme_indices(true).enumerate() {
                let a = range.start + b;
                out.push(Piece {
                    range: a..a + letter.len(),
                    start: start + stagger * l as f64,
                    held: Some(held),
                    word: Rc::clone(&word),
                });
            }
        } else {
            out.push(Piece {
                range,
                start,
                held: None,
                word,
            });
        }
        i = j;
    }
    out
}

/// How lit a line is, from 0 to 1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Light {
    /// Its text. A line with word times is all here from its start, and its words light up one
    /// by one.
    pub text: f32,
    /// What is around the text, which comes in smoothly: its notes, and how sharp it is.
    pub rest: f32,
}

/// The light of line `i`. More than one can be lit: a singer often comes in before the last one
/// is done, and backing vocals are sung over the lead.
fn light(ly: &Lyrics, i: usize, pos: f64, ty: LyricsType, reduce_motion: bool) -> Light {
    let line = &ly.lines[i];
    let begun = pos >= line.start_ms as f64;
    let departure = departure(ly, i);
    if reduce_motion {
        let next = lead_after(ly, i).filter(|_| !line.background);
        let until = line.end_ms.max(next.map_or(0, |n| ly.lines[n].start_ms)) as f64;
        let on = f32::from(begun && (departure.is_none() || pos < until));
        return Light { text: on, rest: on };
    }
    let stays = 1.0 - departure.map_or(0.0, |d| ease(d, pos));
    let rest = ease(arrival(ly, i), pos).min(stays);
    let text = if shown(line, ty).words.is_empty() {
        rest
    } else {
        f32::from(begun).min(stays)
    };
    Light { text, rest }
}

/// The times at which the dots of an instrumental break light up.
pub fn dot_times(line: &LyricLine) -> [f64; 3] {
    let third = line.end_ms.saturating_sub(line.start_ms) as f64 / 3.0;
    [0.0, 1.0, 2.0].map(|k| line.start_ms as f64 + k * third)
}

/// The moment to draw at `pos`, and the time until the next one. While something moves that is
/// `pos` itself, at the rate of the display. Otherwise it is the last time that anything
/// changed, so that nothing is rebuilt until the next change.
fn moment(ly: &Lyrics, pos: f64, ty: LyricsType, reduce_motion: bool) -> (f64, Option<f64>) {
    let (mut last, mut next) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut change = |at: f64| {
        if at <= pos {
            last = last.max(at);
        } else {
            next = next.min(at);
        }
    };
    for (i, line) in ly.lines.iter().enumerate() {
        let mut period = |from: f64, to: f64| {
            change(from);
            change(to);
            // Once anything moves, no later event can shorten the wake.
            !reduce_motion && from <= pos && pos < to
        };
        if !reduce_motion {
            let (from, to) = arrival(ly, i);
            if period(from, to) || departure(ly, i).is_some_and(|(a, b)| period(a, b)) {
                return (pos, Some(0.0));
            }
        }
        let shown_line = shown(line, ty);
        // The words of a line only show while it is lit.
        if !shown_line.words.is_empty() && light(ly, i, pos, ty, reduce_motion).text > 0.0 {
            for word in shown_line.words {
                let end = word.end_ms.max(word.start_ms.saturating_add(1));
                if period(word.start_ms as f64, end as f64) {
                    return (pos, Some(0.0));
                }
            }
            if !reduce_motion {
                for piece in pieces(shown_line.words, |_| true) {
                    if period(piece.start, piece.start + RISE_MS)
                        || piece
                            .envelope_end()
                            .is_some_and(|end| period(piece.start, end))
                    {
                        return (pos, Some(0.0));
                    }
                }
            }
        }
        change(line.start_ms as f64);
        change(line.end_ms as f64);
        if line.text.is_empty() {
            dot_times(line).into_iter().for_each(&mut change);
        }
    }
    (last, next.is_finite().then_some(next - pos))
}

fn glide_at(ly: &Lyrics, current: usize, pos: f64) -> Option<Glide> {
    [Some(current), lead_after(ly, current)]
        .into_iter()
        .flatten()
        .find_map(|to| {
            let from = lead_before(ly, to)?;
            let (start, end) = arrival(ly, to);
            (start <= pos && pos < end).then(|| Glide {
                from,
                to,
                fraction: ease((start, end), pos),
            })
        })
}

impl Lyra {
    pub(super) fn update_lyric_glide(&mut self, pos: f64) -> bool {
        let next = if !self.reduce_motion
            && self.lyrics_on_screen()
            && !self.lyric_hand.held(self.clock)
        {
            self.lyric_line
                .and_then(|i| glide_at(self.current_lyrics()?, i, pos))
        } else {
            None
        };
        if next == self.lyric_glide {
            return false;
        }
        self.lyric_glide = next;
        self.lyric_scroll_pending = true;
        true
    }

    /// The time in the lyrics when the song is at `ms`. They are timed to the stereo mix.
    pub(super) fn lyric_time(&self, ms: f64) -> f64 {
        ms - self.lyric_shift()
    }

    fn lyric_shift(&self) -> f64 {
        let dolby = self.quality.as_ref().is_some_and(|q| q.is_dolby());
        self.current_lyrics()
            .filter(|_| dolby)
            .map_or(0.0, |ly| ly.atmos_offset_ms as f64)
    }

    /// Plays from a line that starts at `ms` in the lyrics.
    pub fn seek_to_lyric(&mut self, ms: u64, tx: &mut Tx) {
        self.lyric_hand.clear();
        self.seek_ms((ms as f64 + self.lyric_shift()).max(0.0));
        self.follow_lyrics(tx);
    }

    /// Marks only the mounted lyric column dirty for an isolated retained-region splice.
    /// Returns false when no lyric column is mounted, so the caller falls back to a view commit.
    pub(super) fn invalidate_lyric_region(&self, tx: &mut rune::Tx) -> bool {
        let region = if self.large_lyrics() {
            &self.lyric_big_region
        } else {
            &self.lyric_drawer_region
        };
        let Some(token) = region.mount_token() else {
            return false;
        };
        tx.invalidate_region(token);
        true
    }

    /// How lit line `i` is, from 0 to 1.
    pub fn lyric_light(&self, ly: &Lyrics, i: usize, ty: LyricsType) -> Light {
        self.lyric_fill_ms.map_or_else(Light::default, |pos| {
            light(ly, i, pos, ty, self.reduce_motion)
        })
    }

    /// Focus and scroll share one playhead, including when playback pauses.
    pub fn lyric_transition(&self) -> Option<(usize, usize, f32)> {
        self.lyric_glide.map(|g| (g.from, g.to, g.fraction))
    }

    fn lyric_target(&self, current: usize, y: impl Fn(usize) -> f32) -> f32 {
        if let Some(g) = self.lyric_glide {
            let start = y(g.from);
            start + (y(g.to) - start) * g.fraction
        } else {
            y(current)
        }
    }

    pub fn current_lyrics(&self) -> Option<&Lyrics> {
        self.now
            .as_ref()
            .and_then(|t| self.lyrics.get(&t.id))
            .and_then(Load::ready)
            .filter(|ly| !ly.lines.is_empty())
    }

    /// The current song's lyrics are on their way, so it is too early to say it has none.
    pub fn lyrics_loading(&self) -> bool {
        self.now
            .as_ref()
            .is_some_and(|t| match self.lyrics.get(&t.id) {
                Some(load) => matches!(load, Load::Loading),
                // They are asked for once the song is open.
                None => !self.offline_mode && self.status.state == PlayerState::Loading,
            })
    }

    /// The request for the current song's lyrics failed. It may have some.
    pub fn lyrics_failed(&self) -> bool {
        self.now
            .as_ref()
            .and_then(|t| self.lyrics.get(&t.id))
            .is_some_and(|load| matches!(load, Load::Failed(_)))
    }

    pub(super) fn lyrics_on_screen(&self) -> bool {
        self.window_visible
            && if self.mini.active {
                self.mini.panel == Panel::Lyrics
            } else if self.fullscreen {
                self.fs_panel == Panel::Lyrics
            } else {
                self.panel == Panel::Lyrics
            }
    }

    pub fn open_fullscreen(&mut self) {
        if !self.fullscreen {
            self.fullscreen_covered = false;
            self.fullscreen_landed = false;
            self.fullscreen_departed = false;
            self.fullscreen_session = self.fullscreen_session.wrapping_add(1).max(1);
            self.fullscreen_fallback_at = self.clock + 0.5;
            if !self.reduce_motion {
                self.catch_up_clock();
                self.fullscreen_detail_at = Some(self.clock + 0.42);
            }
        }
        self.fullscreen = true;
        if self.fs_panel == Panel::Lyrics {
            self.lyric_hand.clear();
            self.lyric_scroll_pending = true;
        }
    }

    pub fn toggle_fullscreen(&mut self) -> bool {
        if self.fullscreen {
            self.fullscreen = false;
            true
        } else if self.now.is_some() {
            self.open_fullscreen();
            true
        } else {
            false
        }
    }

    pub fn toggle_lyrics(&mut self, tx: &mut Tx) {
        if self.mini.active {
            self.toggle_mini_panel(Panel::Lyrics, tx);
        } else if self.fullscreen {
            self.toggle_fs_panel(Panel::Lyrics);
        } else {
            self.sidebar_overlay = false;
            self.panel = if self.panel == Panel::Lyrics {
                Panel::None
            } else {
                Panel::Lyrics
            };
            if self.panel == Panel::Lyrics {
                self.retry_lyrics();
                self.lyric_hand.clear();
                self.lyric_scroll_pending = true;
            }
        }
    }

    /// Opens `panel` in fullscreen Now Playing, or closes it if it is the open one.
    pub fn toggle_fs_panel(&mut self, panel: Panel) {
        self.set_fs_panel(if self.fs_panel == panel {
            Panel::None
        } else {
            panel
        });
    }

    pub fn set_fs_panel(&mut self, panel: Panel) {
        self.fs_panel = panel;
        self.lyrics_options_open = false;
        self.font_menu = None;
        if panel == Panel::Lyrics {
            self.retry_lyrics();
            self.lyric_hand.clear();
            self.lyric_scroll_pending = true;
        }
    }

    /// The moment that the lyrics on screen show, and how soon they next need a frame.
    pub(super) fn lyric_fill(&self, pos: f64, playing: bool) -> (Option<f64>, Option<Duration>) {
        let Some(ly) = self
            .current_lyrics()
            .filter(|ly| ly.synced && self.lyrics_on_screen())
        else {
            return (None, None);
        };
        let (at, wait) = moment(ly, pos, self.lyrics_type(), self.reduce_motion);
        let wake = wait.map(|ms| self.progress.wait(ms, self.clock));
        (Some(at), wake.filter(|_| playing))
    }

    /// Start at the current verse on the first layout, including a remount at the same size.
    /// The next playback tick may not have restored the hidden panel's line index yet.
    pub fn note_fs_lyric_box(&mut self, w: f32, h: f32, tx: &mut Tx) {
        self.fs_lyric_w = w;
        self.fs_lyric_h = h;
        tx.live_only();
        if self.lyric_hand.held(self.clock) {
            self.lyric_scroll_pending = true;
            return;
        }
        let pos = self.lyric_time(self.progress.position_ms(self.clock));
        if let Some(y) = self.fs_lyric_target(self.lyric_index(pos)) {
            tx.scroll_to_instant(crate::ui::lyrics::FS_SCROLL, 0.0, y);
        }
    }

    /// The lyrics drawer viewport changed size (in logical points). Follow once size is known.
    pub fn note_drawer_lyric_box(&mut self, w: f32, h: f32, tx: &mut Tx) {
        if (self.drawer_lyric_w - w).abs() < 0.5 && (self.drawer_lyric_h - h).abs() < 0.5 {
            tx.live_only();
            return;
        }
        self.drawer_lyric_w = w;
        self.drawer_lyric_h = h;
        self.lyric_scroll_pending = true;
        self.follow_lyrics(tx);
    }

    /// Whether the lyrics on screen are the large ones (`ui::lyrics::big`), not the drawer's.
    fn large_lyrics(&self) -> bool {
        if self.mini.active {
            self.mini.style == MiniStyle::Square
        } else {
            self.fullscreen
        }
    }

    /// Follow the interpolated line anchor, including during untimed word gaps.
    /// A recent hand scroll leaves the request pending instead.
    pub fn follow_lyrics(&mut self, tx: &mut Tx) {
        if self.lyric_hand.held(self.clock) {
            self.lyric_scroll_pending = true;
            return;
        }
        let done = !self.lyrics_on_screen()
            || if self.large_lyrics() {
                self.follow_fs_lyrics(tx)
            } else {
                self.follow_drawer_lyrics(tx)
            };
        if done {
            self.lyric_scroll_pending = false;
        }
    }

    fn scroll_lyrics(&self, tx: &mut Tx, key: &str, y: f32) {
        if self.reduce_motion || self.lyric_glide.is_some() {
            tx.scroll_to_instant(key, 0.0, y);
        } else {
            tx.scroll_to_with(key, 0.0, y, rune::Spring::new(0.56, 0.0));
        }
    }

    /// False when the fullscreen column has not been measured yet, so the caller keeps pending.
    fn follow_fs_lyrics(&self, tx: &mut Tx) -> bool {
        if self.fs_lyric_w < 1.0 || self.fs_lyric_h < 1.0 {
            return false;
        }
        if let Some(y) = self.fs_lyric_target(self.lyric_line) {
            self.scroll_lyrics(tx, crate::ui::lyrics::FS_SCROLL, y);
        }
        true
    }

    fn fs_lyric_target(&self, line: Option<usize>) -> Option<f32> {
        let lyrics = self.current_lyrics().filter(|ly| ly.synced)?;
        let Some(i) = line else {
            return Some(0.0);
        };
        Some(self.lyric_target(i, |n| {
            crate::ui::lyrics::fs_scroll_y(
                lyrics,
                self.fs_lyric_w,
                self.fs_lyric_h,
                n,
                self.lyrics_type(),
                self.fullscreen_lyrics_layout(),
                self.ui_scale.get(),
            )
        }))
    }

    fn follow_drawer_lyrics(&self, tx: &mut Tx) -> bool {
        use crate::ui::lyrics as ly;
        let Some(lyrics) = self.current_lyrics().filter(|ly| ly.synced) else {
            return true;
        };
        let Some(i) = self.lyric_line else {
            // Before the first line, such as after a seek back from the last verse.
            self.scroll_lyrics(tx, "drawer-scroll", 0.0);
            return true;
        };
        let drawer_w = if self.drawer_lyric_w >= 1.0 {
            self.drawer_lyric_w
        } else if self.mini.active {
            340.0
        } else {
            crate::ui::INSPECTOR_W
        };
        let w = (drawer_w - 2.0 * ly::DRAWER_PAD_X).max(120.0);
        let y = self.lyric_target(i, |n| {
            ly::drawer_scroll_y(
                lyrics,
                w,
                self.drawer_lyric_h,
                n,
                self.lyrics_type(),
                self.ui_scale.get(),
            )
        });
        self.scroll_lyrics(tx, "drawer-scroll", y);
        true
    }

    /// The line that the lyrics are at: the last one begun.
    pub(super) fn lyric_index(&self, pos_ms: f64) -> Option<usize> {
        let ly = self.current_lyrics().filter(|l| l.synced)?;
        ly.lines
            .iter()
            .rposition(|l| !l.background && l.start_ms as f64 <= pos_ms)
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::Track;
    use rune::Tx;

    use super::*;
    use crate::app::{Panel, Saved};
    use crate::backend::Backend;
    use crate::queue::Start;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    fn song(id: &str, dur: u64) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: dur,
            ..Default::default()
        }
    }

    #[test]
    fn glide_crosses_cue_without_a_jump_and_finishes_on_the_anchor() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        let mut samples = Vec::new();
        for ms in (3750..=4450).step_by(10) {
            let pos = f64::from(ms);
            app.lyric_line = app.lyric_index(pos);
            app.update_lyric_glide(pos);
            samples.push(app.lyric_target(app.lyric_line.unwrap(), |i| i as f32 * 110.0));
        }
        assert_eq!(samples[0], 0.0);
        assert_eq!(samples.last(), Some(&110.0));
        assert!(
            samples
                .windows(2)
                .all(|pair| (0.0..3.0).contains(&(pair[1] - pair[0])))
        );
        assert!((25.0..45.0).contains(&samples[25]));
        app.reduce_motion = true;
        app.update_lyric_glide(4000.0);
        assert!(app.lyric_glide.is_none());
    }

    fn line(start_ms: u64, end_ms: u64, text: &str) -> LyricLine {
        LyricLine {
            start_ms,
            end_ms,
            text: text.into(),
            ..Default::default()
        }
    }

    fn showing(lines: Vec<LyricLine>) -> Lyra {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        app.lyrics.insert(
            "a".into(),
            Load::Ready(Lyrics {
                synced: true,
                lines,
                atmos_offset_ms: 0,
            }),
        );
        app
    }

    fn lights(app: &mut Lyra, pos: f64) -> Vec<f32> {
        app.seek_ms(pos);
        let count = app.current_lyrics().unwrap().lines.len();
        (0..count)
            .map(|i| {
                app.lyric_light(app.current_lyrics().unwrap(), i, app.lyrics_type())
                    .text
            })
            .collect()
    }

    #[test]
    fn hidden_window_pauses_lyrics_ui_and_recomputes_when_shown() {
        let mut app = showing(vec![line(0, 10_000, "one"), line(10_000, 20_000, "two")]);
        app.status.state = PlayerState::Playing;
        app.progress.sync(0.0, 180_000.0, true, 0.0);
        let mut tx = Tx::default();
        app.set_window_visible(false, &mut tx);
        assert!(!app.lyrics_on_screen(), "hidden lyrics are not on screen");
        assert_eq!(
            app.lyric_fill(0.0, true),
            (None, None),
            "hidden lyric fill asks for no frames or wakes"
        );
        app.lyric_line = Some(0);
        app.lyric_glide = Some(Glide {
            from: 0,
            to: 1,
            fraction: 0.5,
        });
        app.lyric_fill_ms = Some(0.0);
        app.lyric_scroll_pending = false;

        app.tick(0.0, &mut tx);
        assert_eq!(app.lyric_line, None);
        assert_eq!(app.lyric_glide, None);
        assert_eq!(app.lyric_fill_ms, None);

        app.set_window_visible(true, &mut tx);
        assert!(app.lyrics_on_screen());
        app.tick(0.0, &mut tx);
        assert_eq!(app.lyric_line, Some(0), "line selection resumes when shown");
        assert!(
            app.lyric_fill_ms.is_some(),
            "lyric fill state recomputes when shown"
        );
    }

    #[test]
    fn word_animation_follows_seek_pause_and_reduced_motion() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        app.seek_ms(4_600.0);
        assert_eq!(app.lyric_line, Some(1));
        assert_eq!(app.lyric_fill(4600.0, false), (Some(4600.0), None));
        assert_eq!(app.lyric_fill(4600.0, true).1, Some(Duration::ZERO));
        app.reduce_motion = true;
        let (fill, wake) = app.lyric_fill(4600.0, true);
        assert_eq!(fill, Some(4566.0), "the last word begun");
        assert!(wake.unwrap() > Duration::ZERO);
    }

    #[test]
    fn word_animation_rests_between_words() {
        let word = |text: &str, start_ms, end_ms| lyra_core::LyricWord {
            text: text.into(),
            start_ms,
            end_ms,
        };
        let app = showing(vec![LyricLine {
            words: vec![word("One ", 1_000, 1_400), word("two", 2_000, 2_600)],
            ..line(1_000, 3_000, "One two")
        }]);
        let at = |pos| app.lyric_fill(pos, true);
        assert_eq!(at(1_200.0), (Some(1_200.0), Some(Duration::ZERO)));
        assert_eq!(at(1_500.0), (Some(1_500.0), Some(Duration::ZERO)));
        assert_eq!(
            at(1_800.0),
            (Some(1_730.0), Some(Duration::from_millis(200)))
        );
        assert_eq!(at(2_000.0).1, Some(Duration::ZERO));
        assert_eq!(at(3_100.0).1, None, "nothing is left to change");
    }

    #[test]
    fn ease_out_ends_exactly_and_is_monotonic() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert_eq!(ease_out(-1.0), 0.0);
        assert_eq!(ease_out(2.0), 1.0);
        let mut last = 0.0;
        for i in 0..=1_000 {
            let at = ease_out(i as f32 / 1_000.0);
            assert!(at >= last, "went down at {i}");
            assert!((0.0..=1.0).contains(&at));
            last = at;
        }
        assert!(ease_out(0.5) > 0.5);
    }

    #[test]
    fn moment_covers_word_tails_held_envelopes_and_ignores_unlit_lines() {
        let word = |text: &'static str, start_ms, end_ms| lyra_core::LyricWord {
            text: text.into(),
            start_ms,
            end_ms,
        };
        let ty = LyricsType::default();
        let single = |start_ms, end_ms, text: &str, words| Lyrics {
            synced: true,
            lines: vec![LyricLine {
                start_ms,
                end_ms,
                text: text.into(),
                words,
                ..Default::default()
            }],
            ..Default::default()
        };
        let tail = single(1_000, 3_000, "One", vec![word("One", 2_000, 2_500)]);
        assert_eq!(
            moment(&tail, 2_600.0, ty, false),
            (2_600.0, Some(0.0)),
            "still rising after the last slice"
        );
        let held = single(1_000, 2_000, "Home", vec![word("Home", 1_000, 2_000)]);
        assert_eq!(moment(&held, 2_629.0, ty, false), (2_629.0, Some(0.0)));
        assert_eq!(moment(&held, 2_630.0, ty, false), (2_630.0, None));
        assert_eq!(moment(&held, 2_700.0, ty, false), (2_630.0, None));
        assert_eq!(moment(&held, 1_500.0, ty, true), (1_000.0, Some(500.0)));
        let unlit = single(10_000, 20_000, "Home", vec![word("Home", 1_000, 2_000)]);
        assert_eq!(
            moment(&unlit, 1_500.0, ty, false),
            (f64::NEG_INFINITY, Some(8_270.0)),
            "the words of an unlit line ask for nothing"
        );
        let overlap = vec![
            word("supercalifra", 1_000, 2_500),
            word("gilistic", 1_700, 1_900),
        ];
        let overlap = single(1_000, 4_000, "supercalifragilistic", overlap);
        assert_eq!(
            moment(&overlap, 2_200.0, ty, false),
            (2_200.0, Some(0.0)),
            "the first syllable is still lighting up"
        );
        let instant = single(1_000, 5_000, "לא", vec![word("לא", 3_000, 3_000)]);
        assert_eq!(
            moment(&instant, 3_500.0, ty, false),
            (3_001.0, Some(1_500.0)),
            "a word with no length is lit"
        );
        let hebrew = single(1_000, 2_000, "לא", vec![word("לא", 1_000, 2_000)]);
        assert_eq!(moment(&hebrew, 1_500.0, ty, false), (1_500.0, Some(0.0)));
        assert_eq!(moment(&hebrew, 2_100.0, ty, false), (2_000.0, None));
    }

    #[test]
    fn a_line_stays_lit_until_it_is_sung_even_when_the_next_has_begun() {
        // "Agar Tum Saath Ho": one singer comes in over the other's last word.
        let mut app = showing(vec![
            line(1_000, 5_500, "One"),
            line(5_000, 8_000, "Two"),
            line(8_000, 9_000, "Three"),
        ]);
        assert_eq!(lights(&mut app, 3_000.0), [1.0, 0.0, 0.0]);
        assert_eq!(lights(&mut app, 5_450.0), [1.0, 1.0, 0.0]);
        assert_eq!(app.lyric_line, Some(1));
        let fading = lights(&mut app, 5_800.0)[0];
        assert!((0.1..0.9).contains(&fading), "{fading}");
        assert_eq!(lights(&mut app, 6_500.0), [0.0, 1.0, 0.0]);
        app.reduce_motion = true;
        assert_eq!(lights(&mut app, 5_450.0), [1.0, 1.0, 0.0]);
        assert_eq!(lights(&mut app, 5_550.0), [0.0, 1.0, 0.0]);
    }

    #[test]
    fn a_line_with_word_times_comes_into_focus_smoothly() {
        let mut app = showing(vec![
            line(1_000, 4_000, "One"),
            LyricLine {
                words: vec![lyra_core::LyricWord {
                    start_ms: 5_000,
                    end_ms: 6_000,
                    text: "Two".into(),
                }],
                ..line(5_000, 6_000, "Two")
            },
        ]);
        let mut last = 0.0;
        for ms in (4_700..5_500).step_by(10) {
            app.seek_ms(f64::from(ms));
            let light = app.lyric_light(app.current_lyrics().unwrap(), 1, app.lyrics_type());
            assert_eq!(light.text, f32::from(ms >= 5_000));
            assert!((0.0..0.05).contains(&(light.rest - last)), "a jump at {ms}");
            last = light.rest;
        }
        assert_eq!(last, 1.0);
    }

    #[test]
    fn backing_vocals_light_up_without_moving_the_lyrics() {
        let mut app = showing(vec![
            line(1_000, 4_000, "Lead"),
            LyricLine {
                background: true,
                ..line(2_000, 3_000, "backing")
            },
            line(6_000, 7_000, "Next"),
        ]);
        assert_eq!(lights(&mut app, 2_500.0), [1.0, 1.0, 0.0]);
        assert_eq!(app.lyric_line, Some(0));
        assert_eq!(lights(&mut app, 3_500.0), [1.0, 0.0, 0.0]);
        app.update_lyric_glide(6_000.0);
        let glide = app.lyric_glide.unwrap();
        assert_eq!((glide.from, glide.to), (0, 2));
    }

    #[test]
    fn the_atmos_mix_can_start_later_than_the_lyrics() {
        let mut app = showing(vec![line(1_000, 4_000, "One"), line(5_000, 9_000, "Two")]);
        let Some(Load::Ready(ly)) = app.lyrics.get_mut("a") else {
            panic!("no lyrics");
        };
        ly.atmos_offset_ms = 2_000;
        app.seek_ms(6_000.0);
        assert_eq!(app.lyric_line, Some(1));
        app.quality = Some(lyra_core::StreamQuality {
            codec: "atmos".into(),
            ..Default::default()
        });
        app.seek_ms(6_000.0);
        assert_eq!(app.lyric_line, Some(0));
        let Some(Load::Ready(ly)) = app.lyrics.get_mut("a") else {
            panic!("no lyrics");
        };
        ly.lines[0].start_ms = 0;
        assert_eq!(
            lights(&mut app, 1_000.0),
            [0.0, 0.0],
            "2 s before it starts"
        );
        app.seek_to_lyric(5_000, &mut Tx::default());
        assert_eq!(app.lyric_line, Some(1));
        assert_eq!(app.status.position, Duration::from_millis(7_000));
    }

    #[test]
    fn a_failed_request_is_not_a_song_without_lyrics() {
        let mut app = showing(Vec::new());
        assert!(app.current_lyrics().is_none(), "Apple has none");
        assert!(!app.lyrics_failed());
        app.lyrics
            .insert("a".into(), Load::Failed("HTTP 500".into()));
        assert!(app.lyrics_failed());
        // Opening the panel again asks again.
        let mut tx = Tx::default();
        app.toggle_lyrics(&mut tx);
        app.toggle_lyrics(&mut tx);
        assert!(!app.lyrics_failed());
        assert!(app.current_lyrics().is_some());
    }

    #[test]
    fn hidden_lyrics_skip_line_commits_and_catch_up_when_opened() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let mut tx = Tx::default();
        assert!(!app.tick(4.1, &mut tx));
        assert_eq!(app.lyric_line, None);
        app.panel = Panel::Lyrics;
        assert!(app.tick(4.1, &mut tx));
        assert_eq!(app.lyric_line, Some(1));
        assert!(app.lyric_fill_ms.is_some());
    }

    #[test]
    fn hand_scroll_defers_lyric_follow_until_it_expires() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        app.clock = 1.0;
        app.progress.sync(1_000.0, 180_000.0, true, 1.0);
        let mut tx = Tx::default();
        app.tick(1.0, &mut tx);
        assert!(app.lyric_line.is_some());
        assert!(!app.lyric_scroll_pending);
        // The follow above armed the next hand-scroll report; a glide clears that.
        app.lyric_hand.note(false, 1.0);
        app.lyric_hand.note(true, 1.0);
        app.progress.sync(13_000.0, 180_000.0, true, 3.0);
        app.tick(3.0, &mut tx);
        assert!(
            app.lyric_scroll_pending,
            "follow ran while the user was scrolling"
        );
        app.tick(7.0, &mut tx);
        assert!(!app.lyric_scroll_pending);
    }
}
