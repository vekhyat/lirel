//! Synced lyrics: the inspector drawer and full-screen Now Playing.
//!
//! Lines are laid out from measured wrapped heights so the active line rests at a steady anchor.
//! Word-timed lines sweep across glyphs with a soft feathered edge; unlit lines are memoized.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use lyra_core::{LyricLine, LyricWord, Lyrics};
use rune::text::Span;
use rune::{Beat, Color, El, LoopSpec, Sequence, col, el, memo, row, text};
use unicode_segmentation::UnicodeSegmentation;

use crate::app::{FullscreenLayout, Light, Lyra, Piece, dot_times, pieces};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ChildOpt};

pub const DRAWER_PAD_X: f32 = 20.0;
pub const DRAWER_PAD_Y: f32 = 16.0;
pub const DRAWER_GAP: f32 = 12.0;
const DRAWER_DOT: f32 = 6.0;
pub const DRAWER_ANCHOR: f32 = 96.0;

const BIG_GAP: f32 = 20.0;
const BIG_DOT: f32 = 11.0;
const BIG_ANCHOR: f32 = 0.40;
const FEATHER: f32 = 1.8;
/// Fraction of the font size that a word rises: 2 pt at 34 pt.
const WORD_RISE: f32 = 2.0 / 34.0;
/// The glow's opacity at its peak, for each second that a letter is held.
const GLOW: f32 = 1.5;
/// The glow's blur, as a fraction of the font size.
const GLOW_BLUR: f32 = 0.17;
/// Space beside the large lyrics, so that their clip does not cut the glow of a line's end.
const GLOW_ROOM: f32 = 22.0;
/// Rune rounds text to whole pixels unless it is scaled, and a rise of 2 to 4 px would step.
const GLIDE_SCALE: f32 = 1.001;
pub const HOLD_SECS: f64 = 5.0;
pub const FS_SCROLL: &str = "fs-lyric-scroll";
/// The size of a backing vocal, and of a pronunciation's original or a translation.
const BACKING_SCALE: f32 = 0.7;
const NOTE_SCALE: f32 = 0.68;
const NOTE_GAP: f32 = 3.0;

#[derive(Clone)]
struct ColumnMemo {
    key: u64,
    column: Column,
}

/// Where the lines are, and how wide each one's text is before it breaks into another row.
#[derive(Clone)]
struct Column {
    heights: Arc<[f32]>,
    tops: Arc<[f32]>,
    wraps: Arc<[f32]>,
    ends_right: Arc<[bool]>,
}

impl Column {
    fn new(lines: &[LyricLine], heights: Vec<f32>, wraps: Vec<f32>, gap: f32) -> Self {
        Self {
            tops: column_tops(lines, &heights, gap).into(),
            heights: heights.into(),
            wraps: wraps.into(),
            ends_right: ends_right(lines).into(),
        }
    }
}

#[derive(Clone)]
struct WordGeometry {
    x: f32,
    width: f32,
    slices: Vec<(f32, f32)>,
}

#[derive(Clone)]
struct PieceGeometry {
    x: f32,
    width: f32,
    top: f32,
    word: Arc<WordGeometry>,
}

#[derive(Clone)]
struct LineGeometry {
    key: u64,
    /// None for a piece whose word does not fit on one row.
    pieces: Arc<[Option<PieceGeometry>]>,
}

thread_local! {
    static COLUMN_MEMO: RefCell<[Option<ColumnMemo>; 2]> = const { RefCell::new([None, None]) };
    static SWEEP_MEMO: RefCell<[Option<LineGeometry>; 6]> = const { RefCell::new([None, None, None, None, None, None]) };
}

/// What is on screen for a line: the text that lights up, and the notes under it.
pub struct Shown<'a> {
    pub text: &'a str,
    pub words: &'a [LyricWord],
    pub notes: [Option<&'a str>; 2],
}

pub fn shown(l: &LyricLine, ty: theme::LyricsType) -> Shown<'_> {
    let translation = l.translation.as_deref().filter(|_| ty.translation);
    match l.pronunciation.as_ref().filter(|_| ty.pronunciation) {
        Some(said) => Shown {
            text: &said.text,
            words: &said.words,
            notes: [Some(&l.text), translation],
        },
        None => Shown {
            text: &l.text,
            words: &l.words,
            notes: [None, translation],
        },
    }
}

/// `style` at `k` times its size, with rows a whole number of points high, so that a row measured
/// in points is where the display draws it.
fn scaled(style: rune::TextStyle, k: f32) -> rune::TextStyle {
    rune::TextStyle {
        size: style.size * k,
        line_height: (style.line_height * k).round(),
        tracking: style.tracking * k,
        ..style
    }
}

fn line_style(l: &LyricLine, style: rune::TextStyle) -> rune::TextStyle {
    scaled(style, if l.background { BACKING_SCALE } else { 1.0 })
}

fn lru_get<const N: usize, T: Clone>(
    slot: &'static std::thread::LocalKey<RefCell<[Option<T>; N]>>,
    pred: impl Fn(&T) -> bool,
) -> Option<T> {
    slot.with(|m| {
        let mut m = m.borrow_mut();
        let idx = m.iter().position(|s| s.as_ref().is_some_and(&pred))?;
        let hit = m[idx].take()?;
        m[..=idx].rotate_right(1);
        m[0] = Some(hit.clone());
        Some(hit)
    })
}

fn lru_put<const N: usize, T>(
    slot: &'static std::thread::LocalKey<RefCell<[Option<T>; N]>>,
    val: T,
) {
    slot.with(|m| {
        let mut m = m.borrow_mut();
        for i in (1..N).rev() {
            m[i] = m[i - 1].take();
        }
        m[0] = Some(val);
    });
}

fn mix_u64(acc: u64, v: u64) -> u64 {
    acc.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(v)
}

fn lyrics_fingerprint(ly: &Lyrics) -> u64 {
    let mut h = DefaultHasher::new();
    ly.hash(&mut h);
    h.finish()
}

/// Identifies measurements taken in `style` with the fonts loaded right now.
fn style_hash(style: rune::TextStyle) -> u64 {
    let mut h = DefaultHasher::new();
    rune::text::font_epoch().hash(&mut h);
    style.hash(&mut h);
    h.finish()
}

fn column_key(
    fp: u64,
    ty: theme::LyricsType,
    style: rune::TextStyle,
    w: f32,
    gap: f32,
    blank_h: f32,
    scale: f32,
) -> u64 {
    [
        fp,
        w.to_bits() as u64,
        blank_h.to_bits() as u64,
        style_hash(style),
        gap.to_bits() as u64,
        u64::from(ty.pronunciation) << 1 | u64::from(ty.translation),
        scale.to_bits() as u64,
        crate::i18n::revision(),
    ]
    .into_iter()
    .fold(0u64, mix_u64)
}

fn measured_height(text: &str, style: rune::TextStyle, w: f32) -> f32 {
    let measured = rune::text::measure(text, &[], style, Some(w));
    measured.1.max(style.line_height)
}

fn line_measure(
    l: &LyricLine,
    ty: theme::LyricsType,
    style: rune::TextStyle,
    w: f32,
    blank_h: f32,
) -> (f32, f32) {
    if l.text.trim().is_empty() {
        return (blank_h, w);
    }
    let (line, style) = (shown(l, ty), line_style(l, style));
    let notes = line.notes.into_iter().flatten();
    // `balanced` keeps the number of rows, so the full width measures the same.
    let height = measured_height(line.text, style, w)
        + notes
            .map(|note| NOTE_GAP + measured_height(note, scaled(style, NOTE_SCALE), w))
            .sum::<f32>();
    let wrap = balanced(shown(l, ty).text, style, w);
    (height, wrap)
}

#[derive(Clone, Copy)]
struct ColumnBox {
    w: f32,
    gap: f32,
    blank_h: f32,
    scale: f32,
}

fn column_layout(
    ly: &Lyrics,
    fp: u64,
    ty: theme::LyricsType,
    style: rune::TextStyle,
    b: ColumnBox,
) -> Column {
    let key = column_key(fp, ty, style, b.w, b.gap, b.blank_h, b.scale);
    if let Some(hit) = lru_get(&COLUMN_MEMO, |c| c.key == key) {
        return hit.column;
    }
    let mut heights = Vec::with_capacity(ly.lines.len());
    let mut wraps = Vec::with_capacity(ly.lines.len());
    for l in &ly.lines {
        let (height, wrap) = line_measure(l, ty, style, b.w, b.blank_h);
        heights.push(height);
        wraps.push(wrap);
    }
    let column = Column::new(&ly.lines, heights, wraps, b.gap);
    lru_put(
        &COLUMN_MEMO,
        ColumnMemo {
            key,
            column: column.clone(),
        },
    );
    column
}

/// Progress of measuring the large lyrics layout across idle frames, line by line.
struct ColumnPrep {
    key: u64,
    index: usize,
    heights: Vec<f32>,
    wraps: Vec<f32>,
}

thread_local! {
    static COLUMN_PREP: RefCell<Option<ColumnPrep>> = const { RefCell::new(None) };
}

/// Measures a slice of the full-screen lyrics layout, storing it in the column cache when done.
/// Returns true when nothing is left to prepare.
pub(crate) fn prepare_big(s: &Lyra, budget: std::time::Duration) -> bool {
    let Some(ly) = s.current_lyrics() else {
        COLUMN_PREP.with(|p| *p.borrow_mut() = None);
        return true;
    };
    let (win_w, win_h) = s.window_size.get();
    if win_w < 1.0 || win_h < 1.0 {
        COLUMN_PREP.with(|p| *p.borrow_mut() = None);
        return true;
    }
    let (w, h) = super::player::fs_panel_box(s, win_w, win_h);
    if w < 1.0 || h < 1.0 {
        COLUMN_PREP.with(|p| *p.borrow_mut() = None);
        return true;
    }
    let ty = s.lyrics_type();
    let layout = s.fullscreen_lyrics_layout();
    let (style, gap, _) = fs_metrics(w, h, ty, layout);
    let blank_h = big_blank_h();
    let fp = lyrics_fingerprint(ly);
    let key = column_key(fp, ty, style, w, gap, blank_h, s.ui_scale.get());
    if COLUMN_MEMO.with(|m| {
        m.borrow()
            .iter()
            .any(|c| c.as_ref().is_some_and(|c| c.key == key))
    }) {
        COLUMN_PREP.with(|p| *p.borrow_mut() = None);
        return true;
    }
    let start = std::time::Instant::now();
    let mut prep = COLUMN_PREP.with(|p| p.borrow_mut().take());
    if !prep.as_ref().is_some_and(|p| p.key == key) {
        prep = Some(ColumnPrep {
            key,
            index: 0,
            heights: Vec::with_capacity(ly.lines.len()),
            wraps: Vec::with_capacity(ly.lines.len()),
        });
    }
    let mut prep = prep.unwrap();
    while prep.index < ly.lines.len() {
        if prep.index > 0 && start.elapsed() >= budget {
            break;
        }
        let (height, wrap) = line_measure(&ly.lines[prep.index], ty, style, w, blank_h);
        prep.heights.push(height);
        prep.wraps.push(wrap);
        prep.index += 1;
    }
    if prep.index >= ly.lines.len() {
        let column = Column::new(&ly.lines, prep.heights, prep.wraps, gap);
        lru_put(&COLUMN_MEMO, ColumnMemo { key, column });
        COLUMN_PREP.with(|p| *p.borrow_mut() = None);
        true
    } else {
        COLUMN_PREP.with(|p| *p.borrow_mut() = Some(prep));
        false
    }
}

/// The narrowest `text` can be in as few rows as it takes in `width`, so that they come out about
/// as long as each other.
fn balanced(text: &str, style: rune::TextStyle, width: f32) -> f32 {
    let height = |w: f32| rune::text::measure(text, &[], style, Some(w)).1;
    let least = height(width);
    if least < style.line_height * 1.5 {
        return width;
    }
    // Chinese and Japanese break between any two characters.
    let words = text.split(|c: char| c.is_whitespace() || ('\u{2e80}'..='\u{9fff}').contains(&c));
    let longest = words.map(|word| rune::text::advance(word, style));
    let mut low = longest.fold(width * 0.5, f32::max).ceil();
    let mut high = width;
    while high - low > 4.0 {
        let mid = (low + high) * 0.5;
        if height(mid) > least {
            low = mid;
        } else {
            high = mid;
        }
    }
    high
}

pub fn drawer_blank_h() -> f32 {
    DRAWER_DOT * 2.2
}

pub fn big_blank_h() -> f32 {
    BIG_DOT * 2.2
}

/// Clock of the last hand-moved lyric scroller. Auto-follow waits [`HOLD_SECS`] after it.
#[derive(Clone)]
pub struct HandScroll {
    at: Rc<Cell<f64>>,
}

impl HandScroll {
    pub fn new() -> Self {
        Self {
            at: Rc::new(Cell::new(f64::NEG_INFINITY)),
        }
    }

    pub fn note(&self, by_hand: bool, now: f64) {
        if by_hand {
            self.at.set(now);
        }
    }

    pub fn clear(&self) {
        self.at.set(f64::NEG_INFINITY);
    }

    pub fn held(&self, now: f64) -> bool {
        now - self.at.get() < HOLD_SECS
    }
}

pub fn note_scroll(hand: &HandScroll, pos: rune::ScrollPos) {
    let (_, _, now) = rune::scroll_watch_state();
    let by_hand = matches!(
        pos.source,
        rune::ScrollSource::Direct | rune::ScrollSource::Momentum
    );
    hand.note(by_hand, now);
}

/// The space above line `i`. A backing vocal sits close to the line that it belongs to: the one
/// above, unless it starts the next one.
fn gap_above(lines: &[LyricLine], i: usize, gap: f32) -> f32 {
    if i == 0 {
        return 0.0;
    }
    let (above, line) = (&lines[i - 1], &lines[i]);
    let next = lines[i..].iter().find(|l| !l.background);
    let joined = if line.background {
        next.is_none_or(|n| line.start_ms != n.start_ms)
    } else {
        above.background && above.start_ms == line.start_ms
    };
    if joined { (gap * 0.3).round() } else { gap }
}

pub fn column_tops(lines: &[LyricLine], heights: &[f32], gap: f32) -> Vec<f32> {
    let mut y = 0.0;
    heights
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let top = y + gap_above(lines, i, gap);
            y = top + h;
            top
        })
        .collect()
}

pub fn lead_pad(heights: &[f32], anchor: f32) -> f32 {
    (anchor - heights.first().copied().unwrap_or(0.0) * 0.5)
        .max(0.0)
        .round()
}

fn fs_metrics(
    w: f32,
    h: f32,
    ty: theme::LyricsType,
    layout: FullscreenLayout,
) -> (rune::TextStyle, f32, f32) {
    if h < 360.0 || w < 400.0 {
        return (ty.fullscreen_style(true), 16.0, 0.42);
    }
    // Keep a similar number of words per row and leave room for neighbouring lines. Round
    // before applying the listener's font and size so resizing reuses the same glyphs.
    let (ems, gap, anchor) = match layout {
        FullscreenLayout::Classic => (14.75, 22.0, 0.36),
        FullscreenLayout::Immersive => (16.5, BIG_GAP, BIG_ANCHOR),
    };
    let size = (w / ems).min(h / 16.0).clamp(24.0, 56.0);
    let k = ((size / 2.0).round() * 2.0) / 32.0;
    (
        scaled(ty.fullscreen_style(false), k),
        (gap * k).round(),
        anchor,
    )
}

pub fn fs_scroll_y(
    ly: &Lyrics,
    w: f32,
    h: f32,
    i: usize,
    ty: theme::LyricsType,
    layout: FullscreenLayout,
    scale: f32,
) -> f32 {
    let (style, gap, anchor) = fs_metrics(w, h, ty, layout);
    let fp = lyrics_fingerprint(ly);
    let column = column_layout(
        ly,
        fp,
        ty,
        style,
        ColumnBox {
            w,
            gap,
            blank_h: big_blank_h(),
            scale,
        },
    );
    centered_scroll(&column.tops, &column.heights, i, h * anchor)
}

pub fn drawer_scroll_y(
    ly: &Lyrics,
    w: f32,
    h: f32,
    i: usize,
    ty: theme::LyricsType,
    scale: f32,
) -> f32 {
    let fp = lyrics_fingerprint(ly);
    let tops = column_layout(
        ly,
        fp,
        ty,
        ty.drawer_style(),
        ColumnBox {
            w,
            gap: DRAWER_GAP,
            blank_h: drawer_blank_h(),
            scale,
        },
    )
    .tops;
    let anchor = if h >= 1.0 {
        DRAWER_ANCHOR.min(0.35 * h)
    } else {
        DRAWER_ANCHOR
    };
    (DRAWER_PAD_Y + tops.get(i).copied().unwrap_or(0.0) - anchor).max(0.0)
}

/// The scroll offset that puts the middle of line `i` at `anchor`.
fn centered_scroll(tops: &[f32], heights: &[f32], i: usize, anchor: f32) -> f32 {
    let (Some(top), Some(h)) = (tops.get(i), heights.get(i)) else {
        return 0.0;
    };
    // On a whole point, or the words would rise from between two pixels.
    (lead_pad(heights, anchor) + top + h * 0.5 - anchor)
        .max(0.0)
        .round()
}

/// Which lines belong to a duet's second singer. Empty when there is one singer.
fn ends_right(lines: &[LyricLine]) -> Vec<bool> {
    let mut order: Vec<&str> = Vec::new();
    for line in lines {
        if let Some(agent) = line.agent.as_deref()
            && !order.contains(&agent)
        {
            order.push(agent);
        }
    }
    if order.len() < 2 {
        return Vec::new();
    }
    lines
        .iter()
        .map(|l| {
            l.agent
                .as_deref()
                .and_then(|a| order.iter().position(|k| *k == a))
                .is_some_and(|at| at % 2 == 1)
        })
        .collect()
}

/// The opacity and blur of line `i` while it isn't lit.
fn unlit(cur: Option<usize>, i: usize, reduced: bool) -> (f32, f32) {
    let Some(current) = cur else {
        return (0.50, 0.0);
    };
    let opacity = if i < current { 0.38 } else { 0.49 };
    let blur = if reduced {
        0.0
    } else {
        match current.abs_diff(i) {
            2 => 0.55,
            3..=6 => 1.10,
            _ => 0.0,
        }
    };
    (opacity, blur)
}

// Keep the settled values and round intermediate blur to avoid changing the raster every tick.
const BLUR_STEP: f32 = 0.275;

/// The opacity and blur of line `i`, and the opacity of its notes.
fn moving_focus(s: &Lyra, i: usize, light: Light, reduced: bool) -> (f32, f32, f32) {
    let (a, b) = match s.lyric_transition() {
        Some((from, to, f)) => {
            let (old_a, old_b) = unlit(Some(from), i, reduced);
            let (new_a, new_b) = unlit(Some(to), i, reduced);
            (old_a + (new_a - old_a) * f, old_b + (new_b - old_b) * f)
        }
        None => unlit(s.lyric_line, i, reduced),
    };
    let opacity = |light: f32| a + (1.0 - a) * light;
    (
        opacity(light.text),
        ((b * (1.0 - light.rest)) / BLUR_STEP).round() * BLUR_STEP,
        opacity(light.rest),
    )
}

/// Colors for each word at `pos`. A word lights up letter by letter, or at once if `whole`.
fn word_spans(words: &[LyricWord], pos: f64, lit: Color, dim: Color, whole: bool) -> Vec<Span> {
    let mut spans = Vec::with_capacity(words.len() + 8);
    let mut at = 0usize;
    for w in words {
        let len = w.text.len();
        let s = w.start_ms as f64;
        let e = w.end_ms.max(w.start_ms.saturating_add(1)) as f64;
        if pos >= e || (whole && pos >= s) {
            spans.push(Span::new(at, at + len).color(lit));
        } else if pos <= s {
            spans.push(Span::new(at, at + len).color(dim));
        } else {
            let f = ((pos - s) / (e - s)) as f32;
            let visible = w.text.trim();
            let lead = w.text.len() - w.text.trim_start().len();
            let n = visible.graphemes(true).count().max(1) as f32;
            let feather = FEATHER.min(n);
            if lead > 0 {
                spans.push(Span::new(at, at + lead).color(lit));
            }
            for (k, (b, cluster)) in visible.grapheme_indices(true).enumerate() {
                let a = ((f * (n - 1.0 + feather) - k as f32) / feather).clamp(0.0, 1.0);
                let a = a * a * (3.0 - 2.0 * a);
                let start = at + lead + b;
                spans.push(Span::new(start, start + cluster.len()).color(dim.mix(lit, a)));
            }
            let tail = lead + visible.len();
            if tail < len {
                spans.push(Span::new(at + tail, at + len).color(dim));
            }
        }
        at += len;
    }
    spans
}

/// A whole number of points, so that a raised word rests on the pixel grid.
fn word_rise(size: f32) -> f32 {
    (size * WORD_RISE).round().max(1.0)
}

struct Ink {
    lit: Color,
    dim: Color,
    note: Color,
    /// Of the text that lights up.
    opacity: f32,
    /// How lit the line is, multiplied into the rise so it settles as it fades.
    line_light: f32,
    style: rune::TextStyle,
    width: f32,
    /// The part of `width` that the text which lights up may take.
    wrap: f32,
    end: bool,
}

impl Ink {
    /// `content` in the first `wrap` points of the column, or the last ones for a second singer.
    fn text(&self, content: &str, style: rune::TextStyle, wrap: f32) -> El {
        let spare = self.width - wrap;
        let text = text(content).font(style).w(self.width).wrap();
        if self.end {
            text.pl(spare).align(rune::Align::End)
        } else {
            text.pr(spare).align(rune::Align::Start)
        }
    }

    fn line_geometry(&self, line: &str, parts: &[Piece]) -> Arc<[Option<PieceGeometry>]> {
        let mut h = DefaultHasher::new();
        line.hash(&mut h);
        self.end.hash(&mut h);
        (self.width.to_bits(), self.wrap.to_bits()).hash(&mut h);
        for piece in parts {
            (piece.range.start, piece.range.end).hash(&mut h);
            (piece.word.range.start, piece.word.range.end).hash(&mut h);
            for slice in &piece.word.slices {
                (slice.range.start, slice.range.end).hash(&mut h);
            }
        }
        let key = mix_u64(h.finish(), style_hash(self.style));
        if let Some(hit) = lru_get(&SWEEP_MEMO, |g| g.key == key) {
            return hit.pieces;
        }
        let geometry: Arc<[_]> = self.measure_line_geometry(line, parts).into();
        lru_put(
            &SWEEP_MEMO,
            LineGeometry {
                key,
                pieces: geometry.clone(),
            },
        );
        geometry
    }

    fn measure_line_geometry(&self, line: &str, parts: &[Piece]) -> Vec<Option<PieceGeometry>> {
        let rows = rune::text::measure_line_metrics(line, self.style, Some(self.wrap));
        let caret =
            |s: &str, i| rune::text::measure_byte_x_with(s, i, self.style, Default::default());
        // The one piece of a word, or its letters if it is held.
        let place = |letters: &[Piece]| -> Option<Vec<PieceGeometry>> {
            let word = &letters[0].word;
            let (a, b) = (word.range.start, word.range.end);
            let content = line.get(a..b)?;
            let row = rows
                .iter()
                .find(|r| r.range.start <= a && b <= r.range.end)?;
            let row_text = line[row.range.clone()].trim_end();
            let inset = if self.end {
                (self.width - rune::text::advance(row_text, self.style)).max(0.0)
            } else {
                0.0
            };
            let x_at = |byte: usize| inset + caret(row_text, byte - row.range.start);
            let (x, width) = (x_at(a), rune::text::advance(content, self.style));
            if width < 1.0 || x + width > self.width + 2.0 {
                return None;
            }
            let at = |byte| {
                if byte == b {
                    width
                } else {
                    caret(content, byte - a)
                }
            };
            let slices = word.slices.iter();
            let word = Arc::new(WordGeometry {
                x,
                width,
                slices: slices
                    .map(|s| (at(s.range.start), at(s.range.end)))
                    .collect(),
            });
            let mut placed: Vec<PieceGeometry> = Vec::with_capacity(letters.len());
            for letter in letters {
                let content = &line[letter.range.clone()];
                let own = rune::text::measure_line_metrics(content, self.style, None)[0].baseline;
                placed.push(PieceGeometry {
                    x: x_at(letter.range.start),
                    width: rune::text::advance(content, self.style).max(1.0),
                    top: row.baseline - own,
                    word: Arc::clone(&word),
                });
            }
            Some(placed)
        };
        let mut out = Vec::with_capacity(parts.len());
        for letters in parts.chunk_by(|a, b| a.word.range == b.word.range) {
            match place(letters) {
                Some(placed) => out.extend(placed.into_iter().map(Some)),
                None => out.extend(letters.iter().map(|_| None)),
            }
        }
        out
    }

    fn sweep_gradient(&self, piece: &Piece, g: &PieceGeometry, pos: f64) -> Option<rune::Gradient> {
        let word = &g.word;
        let feather = (self.style.size * 0.44).min(word.width * 0.45);
        let last = piece
            .word
            .slices
            .iter()
            .map(|s| s.sweep.1)
            .fold(f64::NEG_INFINITY, f64::max);
        if pos >= last {
            return None;
        }
        let mut active = None;
        let mut done = None;
        for (k, slice) in piece.word.slices.iter().enumerate() {
            let (s, e) = slice.sweep;
            if s <= pos && pos < e {
                let f = ((pos - s) / (e - s).max(1.0)).clamp(0.0, 1.0) as f32;
                active = Some((k, f));
                break;
            }
            if e <= pos {
                done = Some(k);
            }
        }
        let (k, progress) = active.or_else(|| done.map(|k| (k, 1.0)))?;
        let slice = &piece.word.slices[k];
        let (left, right) = word.slices.get(k).copied().unwrap_or((0.0, word.width));
        let from = if slice.range.start == piece.word.range.start {
            -feather
        } else {
            left
        };
        let to = if slice.range.end == piece.word.range.end {
            word.width + feather
        } else {
            right
        };
        let edge = from + (to - from) * progress;
        let ink_at = |x: f32| {
            self.dim.mix(
                self.lit,
                ((edge + feather - x) / (2.0 * feather)).clamp(0.0, 1.0),
            )
        };
        let offset = g.x - word.x;
        let (w0, w1) = (offset, offset + g.width);
        let a_w = (edge - feather).max(w0);
        let b_w = (edge + feather).min(w1);
        let stops: [(f32, Color); 2] = if b_w <= a_w {
            let color = if w1 <= edge - feather {
                self.lit
            } else {
                self.dim
            };
            [(0.0, color), (1.0, color)]
        } else {
            let lo = ((a_w - offset) / g.width).clamp(0.0, 1.0);
            let hi = ((b_w - offset) / g.width).clamp(0.0, 1.0);
            [(lo, ink_at(a_w)), (hi, ink_at(b_w))]
        };
        Some(rune::Gradient::linear(std::f32::consts::FRAC_PI_2, stops))
    }

    fn piece_overlay(&self, line: &str, piece: &Piece, g: &PieceGeometry, pos: f64) -> El {
        let risen = piece.rise(pos) * self.line_light;
        let rise = word_rise(self.style.size);
        let envelope = piece.envelope(pos);
        let scale = 1.0 + piece.swell() * envelope * self.line_light;
        let mut overlay = text(&line[piece.range.start..piece.range.end])
            .key(format!("sung-{}", piece.range.start))
            .font(self.style)
            .color(self.lit)
            .w(g.width)
            .pin(Some(g.x), Some(g.top), None, None)
            .origin(0.5, 0.75)
            .scale(scale.max(GLIDE_SCALE))
            .scale_motion(rune::Anim::INSTANT)
            .offset(0.0, -(rise * risen))
            .offset_motion(rune::Anim::INSTANT)
            .a11y_hidden();
        if let Some(gradient) = self.sweep_gradient(piece, g, pos) {
            overlay = overlay.text_gradient(gradient);
        }
        let glow = self.lit.a * (GLOW * piece.d_per_n()).min(1.0) * envelope * self.line_light;
        // Around dark text it would look like a smudge.
        if glow > 0.0 && self.lit.luminance() > 0.5 {
            overlay =
                overlay.text_shadow(0.0, 0.0, self.style.size * GLOW_BLUR, self.lit.alpha(glow));
        }
        overlay
    }

    /// Whether the letters of `word` look the same when each is drawn alone. A joined pair such
    /// as "fl" is wider or narrower than its letters.
    fn apart(&self, word: &str) -> bool {
        let loose = self.style.features("'liga' 0, 'clig' 0, 'calt' 0");
        let width = |style| rune::text::advance(word, style);
        !theme::letters_join(self.style)
            && (width(self.style) - width(loose)).abs() < self.style.size * 0.001
    }

    fn sweep(&self, line: &str, words: &[LyricWord], pos: f64) -> Option<El> {
        let parts = pieces(words, |word| self.apart(word));
        if parts.is_empty() {
            return None;
        }
        let geometry = self.line_geometry(line, &parts);
        let mut spans = Vec::new();
        let mut overlays = Vec::new();
        for (piece, g) in parts.iter().zip(geometry.iter()) {
            if !piece.begun(pos) {
                continue;
            }
            let Some(g) = g else {
                let word = &piece.word.range;
                if piece.range.start == word.start {
                    let all = word_spans(words, pos, self.lit, self.dim, false);
                    let (start, end) = (word.start as u32, word.end as u32);
                    let of_word = |s: &Span| s.start < end && start < s.end;
                    spans.extend(all.into_iter().filter(of_word));
                }
                continue;
            };
            spans.push(Span::new(piece.range.start, piece.range.end).color(self.lit.alpha(0.0)));
            overlays.push(self.piece_overlay(line, piece, g, pos));
        }
        let base = self.text(line, self.style, self.wrap).color(self.dim);
        let base = if spans.is_empty() {
            base
        } else {
            base.spans(spans)
        };
        let mut out = el().w(self.width).child(base);
        for overlay in overlays {
            out = out.child(overlay);
        }
        Some(out)
    }

    /// The line, with the words lit that are sung by `pos`. All of it is lit without a `pos`.
    fn render(&self, line: &Shown, pos: Option<f64>, whole: bool) -> El {
        let base = || self.text(line.text, self.style, self.wrap);
        let sung = match pos {
            Some(pos) if !line.words.is_empty() => (!whole)
                .then(|| self.sweep(line.text, line.words, pos))
                .flatten()
                .unwrap_or_else(|| {
                    let spans = word_spans(line.words, pos, self.lit, self.dim, whole);
                    base().color(self.dim).spans(spans)
                }),
            _ => base().color(self.lit),
        };
        let sung = sung
            .opacity(self.opacity)
            .opacity_motion(rune::Anim::INSTANT);
        if line.notes.iter().all(Option::is_none) {
            return sung;
        }
        let note = self.note.alpha(self.note.a * 0.72);
        let mut lines = col().w(self.width).gap(NOTE_GAP).child(sung);
        for text in line.notes.into_iter().flatten() {
            let style = scaled(self.style, NOTE_SCALE);
            lines = lines.child(self.text(text, style, self.width).color(note));
        }
        lines
    }
}

fn seek_on_press(el: El, start: u64) -> El {
    el.role("button")
        .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| s.seek_to_lyric(start, tx))
}

fn maybe_memo<H: std::hash::Hash>(key: String, on: bool, ver: H, build: impl FnOnce() -> El) -> El {
    if on {
        build().key(key)
    } else {
        memo(key, ver, build)
    }
}

// ── Drawer ───────────────────────────────────────────────────────────────────

pub fn drawer(s: &Lyra, w: f32, t: Theme) -> El {
    let Some(ly) = s.current_lyrics() else {
        if s.lyrics_loading() {
            return el();
        }
        if s.lyrics_failed() {
            return kit::empty_state(
                "lyrics-failed",
                &icons::LYRICS,
                tr!("lyrics.failed"),
                tr!("lyrics.failed_note"),
                t,
            )
            .child(
                kit::secondary_btn("lyrics-retry", None, tr!("action.try_again_button"), t)
                    .on_press(Lyra::retry_lyrics),
            );
        }
        return kit::empty_state(
            "no-lyrics",
            &icons::LYRICS,
            tr!("lyrics.none"),
            tr!("lyrics.none_drawer"),
            t,
        );
    };
    let base = col()
        .key("lyrics-compact")
        .w_full()
        .px(DRAWER_PAD_X)
        .pt(DRAWER_PAD_Y)
        .pb(DRAWER_PAD_Y + 16.0);
    if !ly.synced {
        return base.child(drawer_lines(s, w, t));
    }
    base.retained(&s.lyric_drawer_region, move |s: &Lyra, _| {
        drawer_lines(s, w, t)
    })
}

fn drawer_lines(s: &Lyra, w: f32, t: Theme) -> El {
    let Some(ly) = s.current_lyrics() else {
        return col().key("lyric-rows").w_full();
    };
    let ty = s.lyrics_type();
    let style = ty.drawer_style();
    let fp = lyrics_fingerprint(ly);
    let Column {
        wraps, ends_right, ..
    } = column_layout(
        ly,
        fp,
        ty,
        style,
        ColumnBox {
            w,
            gap: DRAWER_GAP,
            blank_h: drawer_blank_h(),
            scale: s.ui_scale.get(),
        },
    );
    let mut c = col().key("lyric-rows").w_full();
    for (i, l) in ly.lines.iter().enumerate() {
        c = c.child(el().h(gap_above(&ly.lines, i, DRAWER_GAP)));
        let light = s.lyric_light(ly, i, ty);
        if l.text.trim().is_empty() {
            c = c.child(break_dots(s, i, l, light.text, DRAWER_DOT, t.text));
            continue;
        }
        let ink = |lit, note| Ink {
            lit,
            dim: t.text3,
            note,
            opacity: 1.0,
            line_light: light.text,
            style: line_style(l, style),
            width: w,
            wrap: wraps[i],
            end: ends_right.get(i) == Some(&true),
        };
        let line = shown(l, ty);
        if !ly.synced {
            c = c.child(memo(
                format!("l{i}"),
                (fp, i, w.to_bits(), ty, kit::color_bits(t.text2)),
                || {
                    ink(t.text2, t.text2)
                        .render(&line, None, false)
                        .selectable(true)
                },
            ));
            continue;
        }
        let lit = t.text3.mix(t.text, light.text);
        let note = t.text3.mix(t.text, light.rest);
        c = c.child(maybe_memo(
            format!("l{i}"),
            light.text > 0.0,
            (
                fp,
                i,
                w.to_bits(),
                ty,
                kit::color_bits(lit),
                kit::color_bits(note),
            ),
            || {
                let pos = s.lyric_fill_ms.filter(|_| light.text > 0.0);
                seek_on_press(
                    ink(lit, note)
                        .render(&line, pos, s.reduce_motion)
                        .label(line.text)
                        .motion(theme::GLIDE)
                        .hover_brightness(1.25),
                    l.start_ms,
                )
            },
        ));
    }
    c
}

// ── Full screen ──────────────────────────────────────────────────────────────

pub fn big(s: &Lyra, w: f32, h: f32, reduced: bool) -> El {
    let Some(ly) = s.current_lyrics() else {
        if s.lyrics_failed() {
            let failed = kit::dark_empty_state(
                Some(&icons::LYRICS),
                tr!("lyrics.failed"),
                tr!("lyrics.click_retry"),
            );
            return el().key("fs-lyrics").w(w).h(h).center().child(
                failed
                    .key("fs-lyrics-retry")
                    .role("button")
                    .label(tr!("lyrics.retry"))
                    .focusable(true)
                    .on_press(Lyra::retry_lyrics),
            );
        }
        let none = (!s.lyrics_loading()).then(|| {
            kit::dark_empty_state(
                Some(&icons::LYRICS),
                tr!("lyrics.none"),
                tr!("lyrics.none_full"),
            )
        });
        return el().key("fs-lyrics").w(w).h(h).center().child_opt(none);
    };
    let ty = s.lyrics_type();
    let layout = s.fullscreen_lyrics_layout();
    let (style, big_gap, anchor_frac) = fs_metrics(w, h, ty, layout);
    let fp = lyrics_fingerprint(ly);
    let Column {
        heights,
        wraps,
        ends_right,
        ..
    } = column_layout(
        ly,
        fp,
        ty,
        style,
        ColumnBox {
            w,
            gap: big_gap,
            blank_h: big_blank_h(),
            scale: s.ui_scale.get(),
        },
    );
    if !ly.synced {
        let style_key = style_hash(style);
        let ink = |i: usize, l: &LyricLine, lit, note, opacity, line_light| Ink {
            lit,
            dim: Color::WHITE.alpha(0.58),
            note,
            opacity,
            line_light,
            style: line_style(l, style),
            width: w,
            wrap: wraps[i],
            end: ends_right.get(i) == Some(&true),
        };
        let mut c = col().key("lyric-col").w(w).gap(big_gap).py(h * 0.12);
        for (i, l) in ly.lines.iter().enumerate() {
            c = c.child(memo(
                format!("L{i}"),
                (fp, i, w.to_bits(), ty, style_key, layout),
                || {
                    let white = Color::WHITE.alpha(0.82);
                    ink(i, l, white, white, 1.0, 1.0)
                        .render(&shown(l, ty), None, false)
                        .selectable(true)
                },
            ));
        }
        return el()
            .key("fs-lyrics")
            .w(w)
            .h(h)
            .clip_rounded(0.0)
            .child(kit::scroll_col("fs-lyrics-plain", 48.0).h_full().child(c));
    }

    let anchor = h * anchor_frac;
    let host = col()
        .key("lyric-col")
        .w(w)
        .pt(lead_pad(&heights, anchor))
        .pb((h - anchor).max(0.0))
        .retained(&s.lyric_big_region, move |s: &Lyra, _| {
            big_lines(s, w, h, reduced)
        });
    let hand = s.lyric_hand.clone();
    let scroll = col()
        .key(FS_SCROLL)
        .absolute(-GLOW_ROOM, 0.0)
        .w(w + 2.0 * GLOW_ROOM)
        .px(GLOW_ROOM)
        .h(h)
        .min_h(0.0)
        .clip_rounded(0.0)
        .clip_fade(0.0, h * 0.16, 0.0, h * 0.22)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .on_scroll_offset(move |pos| note_scroll(&hand, pos))
        .on_layout_tx(|app: &mut Lyra, rect, tx| {
            app.note_fs_lyric_box(rect[2] - 2.0 * GLOW_ROOM, rect[3], tx)
        })
        .child(host);
    el().w(w).h(h).child(scroll)
}

fn big_lines(s: &Lyra, w: f32, h: f32, reduced: bool) -> El {
    let Some(ly) = s.current_lyrics() else {
        return col().key("lyric-rows").w_full();
    };
    let ty = s.lyrics_type();
    let layout = s.fullscreen_lyrics_layout();
    let (style, big_gap, _) = fs_metrics(w, h, ty, layout);
    let fp = lyrics_fingerprint(ly);
    let Column {
        wraps, ends_right, ..
    } = column_layout(
        ly,
        fp,
        ty,
        style,
        ColumnBox {
            w,
            gap: big_gap,
            blank_h: big_blank_h(),
            scale: s.ui_scale.get(),
        },
    );
    let style_key = style_hash(style);
    let ink = |i: usize, l: &LyricLine, lit, note, opacity, line_light| Ink {
        lit,
        dim: Color::WHITE.alpha(0.58),
        note,
        opacity,
        line_light,
        style: line_style(l, style),
        width: w,
        wrap: wraps[i],
        end: ends_right.get(i) == Some(&true),
    };
    let sharp = reduced || s.lyric_hand.held(s.clock);
    let mut c = col().key("lyric-rows").w_full();
    for (i, l) in ly.lines.iter().enumerate() {
        c = c.child(el().h(gap_above(&ly.lines, i, big_gap)));
        let light = s.lyric_light(ly, i, ty);
        if l.text.trim().is_empty() {
            c = c.child(break_dots(s, i, l, light.text, BIG_DOT, Color::WHITE));
            continue;
        }
        let line = shown(l, ty);
        let (opacity, blur, note) = moving_focus(s, i, light, sharp);
        let near_focus = s.lyric_line.is_none_or(|c| c.abs_diff(i) <= 7);
        c = c.child(maybe_memo(
            format!("L{i}"),
            light.text > 0.0,
            (
                fp,
                i,
                w.to_bits(),
                ty,
                style_key,
                layout,
                opacity.to_bits(),
                blur.to_bits(),
                note.to_bits(),
                near_focus,
            ),
            || {
                let pos = s.lyric_fill_ms.filter(|_| light.text > 0.0);
                let mut el = ink(
                    i,
                    l,
                    Color::WHITE,
                    Color::WHITE.alpha(note),
                    opacity,
                    light.text,
                )
                .render(&line, pos, reduced)
                .label(line.text)
                .hover_brightness(1.12);
                if blur > 0.0 || near_focus {
                    el = el.blur(blur).blur_motion(rune::Anim::INSTANT);
                }
                seek_on_press(el, l.start_ms)
            },
        ));
    }
    c
}

static BREATH: [Beat; 3] = [
    Beat::new(0.0).scale(1.0),
    Beat::new(1.6).scale(1.14),
    Beat::new(3.2).scale(1.0),
];

/// The dots of an instrumental break. They show during the break, and light up one after
/// another until the singing starts.
fn break_dots(s: &Lyra, i: usize, l: &LyricLine, light: f32, size: f32, color: Color) -> El {
    let pos = s.lyric_fill_ms.unwrap_or(f64::NEG_INFINITY);
    let mut dots = row()
        .key(format!("dots{i}"))
        .gap(size * 0.6)
        .h(size * 2.2)
        .center_y()
        .origin(0.0, 0.5)
        .opacity(light)
        .opacity_motion(rune::Anim::INSTANT)
        .label(tr!("lyrics.instrumental"));
    for at in dot_times(l) {
        let alpha = if pos >= at { 0.95 } else { 0.3 };
        dots = dots.child(
            el().size(size, size)
                .radius(size / 2.0)
                .fill(color.alpha(color.a * alpha))
                .motion(theme::GLIDE),
        );
    }
    if light > 0.0 && s.is_playing() && !s.reduce_motion {
        dots = dots.looping(LoopSpec::sequence(Sequence::new(&BREATH).repeating()));
    }
    dots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Start;
    use lyra_core::LyricWord;

    fn line() -> LyricLine {
        let words = ["Hold ", "the ", "signal"];
        let mut t = 0;
        LyricLine {
            start_ms: 0,
            end_ms: 3000,
            text: words.concat(),
            words: words
                .iter()
                .map(|w| {
                    t += 1000;
                    LyricWord {
                        start_ms: t - 1000,
                        end_ms: t,
                        text: w.to_string(),
                    }
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn spans_cover_line_and_sweep() {
        let l = line();
        let (lit, dim) = (Color::WHITE, Color::WHITE.alpha(0.3));
        let sp = word_spans(&l.words, 1500.0, lit, dim, false);
        assert_eq!(sp.first().unwrap().start, 0);
        assert_eq!(sp.last().unwrap().end as usize, l.text.len());
        assert_eq!(sp[0].color, Some(lit));
        assert_eq!(sp.last().unwrap().color, Some(dim));
        let mid: Vec<_> = sp.iter().filter(|s| s.start >= 5 && s.end <= 9).collect();
        assert!(mid.len() > 1);
        assert_ne!(mid.first().unwrap().color, mid.last().unwrap().color);
    }

    #[test]
    fn a_single_grapheme_uses_the_entire_word_duration() {
        let mut l = line();
        l.words.truncate(1);
        l.text = "e\u{301}  ".into();
        l.words[0].text = l.text.clone();
        let (lit, dim) = (Color::WHITE, Color::WHITE.alpha(0.4));
        let mid = word_spans(&l.words, 500.0, lit, dim, false);
        assert_eq!(mid[0].end, 3);
        assert_eq!(mid[0].color, Some(dim.mix(lit, 0.5)));
        assert_eq!(mid.last().unwrap().end as usize, l.text.len());
        assert_ne!(
            word_spans(&l.words, 850.0, lit, dim, false)[0].color,
            Some(lit)
        );
    }

    fn timed(text: &str, start_ms: u64, end_ms: u64) -> LyricWord {
        LyricWord {
            text: text.into(),
            start_ms,
            end_ms,
        }
    }

    fn pieces(words: &[LyricWord]) -> Vec<Piece> {
        crate::app::pieces(words, |_| true)
    }

    fn placed(ink: &Ink, text: &str, parts: &[Piece]) -> Vec<PieceGeometry> {
        let geometry = ink.line_geometry(text, parts);
        geometry.iter().cloned().collect::<Option<_>>().unwrap()
    }

    #[test]
    fn a_word_rises_for_a_fixed_time_and_stays_raised() {
        let words = [timed("One ", 1_000, 1_400), timed("two", 2_000, 2_600)];
        let parts = pieces(&words);
        assert_eq!(parts.len(), 2);
        let first = &parts[0];
        assert_eq!(first.rise(1_000.0), 0.0);
        let mut last = 0.0;
        for ms in (1_000..=1_730).step_by(10) {
            let at = first.rise(f64::from(ms));
            assert!(at >= last, "went down at {ms}");
            last = at;
        }
        assert!(first.rise(1_500.0) < 1.0);
        assert_eq!(first.rise(1_730.0), 1.0);
        assert_eq!(first.rise(1_800.0), 1.0, "raised in the gap");
        assert_eq!(parts[1].rise(2_730.0), 1.0);
        assert_eq!(parts[1].rise(5_000.0), 1.0);
    }

    #[test]
    fn beau_ti_ful_is_one_piece() {
        let words = [
            timed("beau", 1_000, 1_300),
            timed("ti", 1_300, 1_600),
            timed("ful", 1_600, 1_900),
        ];
        let parts = pieces(&words);
        assert_eq!(parts.len(), 1);
        let p = &parts[0];
        assert_eq!(p.range, 0.."beautiful".len());
        assert_eq!(p.swell(), 0.0);
        assert_eq!(p.word.slices.len(), 3);
        assert_eq!(p.word.slices[0].sweep, (1_000.0, 1_300.0));
        assert_eq!(p.word.slices[2].sweep, (1_600.0, 1_900.0));
        assert_eq!(p.rise(1_000.0), 0.0);
        assert_eq!(p.rise(1_730.0), 1.0);
        assert_eq!(p.rise(5_000.0), 1.0);
    }

    #[test]
    fn a_held_word_moves_letter_by_letter_over_the_whole_word_sweep() {
        let words = [timed("some", 0, 444), timed("day", 444, 1_384)];
        let parts = pieces(&words);
        assert_eq!(parts.len(), 7);
        let duration = 1_384.0;
        let n = 7.0;
        let expected_swell = 0.038 * (1.384 - 0.65);
        for (i, p) in parts.iter().enumerate() {
            assert_eq!(p.range, i..i + 1);
            assert!((p.start - 0.4 * duration / n * i as f64).abs() < 1e-6);
            assert!((p.d_per_n() as f64 - duration / 1000.0 / n).abs() < 1e-6);
            assert!((p.swell() - expected_swell).abs() < 1e-6);
            assert_eq!(p.word.slices.len(), 2);
            assert_eq!(p.word.slices[0].sweep, (0.0, 444.0));
            assert_eq!(p.word.slices[1].sweep, (444.0, 1_384.0));
            assert!(p.begun(0.0));
            assert!(!p.begun(-1.0));
        }
    }

    #[test]
    fn only_long_short_words_are_held() {
        let home = pieces(&[timed("Home", 1_000, 2_000)]);
        assert_eq!(home.len(), 4);
        for (i, p) in home.iter().enumerate() {
            assert!(p.swell() > 0.0);
            assert!((p.start - (1_000.0 + 100.0 * i as f64)).abs() < 1e-6);
        }
        let boy = pieces(&[timed("boy", 0, 924)]);
        assert_eq!(boy.len(), 1);
        assert_eq!(boy[0].swell(), 0.0);
        let american = pieces(&[timed("American", 0, 1_001)]);
        assert_eq!(american.len(), 1);
        assert_eq!(american[0].swell(), 0.0);
        let long = pieces(&[timed("abcdefgh", 1_000, 2_500)]);
        assert_eq!(long.len(), 1);
        assert_eq!(long[0].swell(), 0.0);
    }

    #[test]
    fn overlapping_syllables_share_one_sweep_and_the_whole_time() {
        let parts = pieces(&[timed("ho", 1_000, 2_200), timed("me", 1_700, 1_900)]);
        assert_eq!(parts.len(), 4, "held for 1.2 s");
        let sweeps: Vec<_> = parts[0].word.slices.iter().map(|s| s.sweep).collect();
        assert_eq!(sweeps, [(1_000.0, 1_700.0), (1_700.0, 1_900.0)]);
    }

    #[test]
    fn a_held_word_in_a_handwritten_font_rises_whole() {
        let ink = |font| Ink {
            lit: Color::WHITE,
            dim: Color::BLACK,
            note: Color::WHITE,
            opacity: 1.0,
            line_light: 1.0,
            style: theme::LyricsType {
                font,
                ..Default::default()
            }
            .fullscreen_style(false),
            width: 420.0,
            wrap: 420.0,
            end: false,
        };
        assert!(ink(theme::LyricsFont::Sans).apart("someday"));
        assert!(!ink(theme::LyricsFont::Script).apart("flow"));
        let whole = crate::app::pieces(&[timed("flow", 0, 1_200)], |_| false);
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].swell(), 0.0);
    }

    #[test]
    fn a_word_at_the_end_of_time_does_not_overflow() {
        let words = [timed("One", u64::MAX, u64::MAX)];
        let spans = word_spans(&words, 1_000.0, Color::WHITE, Color::BLACK, true);
        assert_eq!(spans[0].color, Some(Color::BLACK));
    }

    #[test]
    fn a_word_that_wraps_leaves_the_others_raised() {
        let phrase = "窓ごとに灯りがともる夜の海辺";
        let words = [timed("Go ", 0, 300), timed(phrase, 300, 2_000)];
        let text = format!("Go {phrase}");
        let ink = Ink {
            lit: Color::WHITE,
            dim: Color::BLACK,
            note: Color::WHITE,
            opacity: 1.0,
            line_light: 1.0,
            style: theme::LyricsType::default().fullscreen_style(false),
            width: 180.0,
            wrap: 180.0,
            end: false,
        };
        let geometry = ink.line_geometry(&text, &pieces(&words));
        assert_eq!(geometry.len(), 2);
        assert!(geometry[0].is_some() && geometry[1].is_none());
        assert!(ink.sweep(&text, &words, 1_000.0).is_some());
    }

    #[test]
    fn held_envelope_peaks_and_returns_to_zero() {
        let parts = pieces(&[timed("Home", 1_000, 2_000)]);
        let p = &parts[0];
        let up = 0.3 + 1.2 * f64::from(p.d_per_n());
        let peak = p.start + up * 1_000.0;
        let end = peak + 730.0;
        assert_eq!(p.envelope(p.start), 0.0);
        assert!((p.envelope(peak) - 1.0).abs() < 1e-5);
        assert_eq!(p.envelope(end), 0.0);
        assert_eq!(p.envelope(end + 100.0), 0.0);
        assert!(p.envelope((p.start + peak) * 0.5) > 0.0);
    }

    #[test]
    fn scripts_decide_which_touching_slices_group() {
        let devanagari = [timed("नम", 1_000, 1_500), timed("स्ते", 1_500, 2_000)];
        let parts = pieces(&devanagari);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].range, 0.."नमस्ते".len());
        assert_eq!(parts[0].swell(), 0.0);
        assert_eq!(parts[0].start, 1_000.0);
        assert_eq!(parts[0].word.slices.len(), 2);
        assert_eq!(parts[0].word.slices[0].sweep, (1_000.0, 1_500.0));
        assert_eq!(parts[0].word.slices[1].sweep, (1_500.0, 2_000.0));
        let cjk = [timed("窓", 0, 500), timed("ご", 500, 1_000)];
        assert_eq!(pieces(&cjk).len(), 2);
        let cjk_held = pieces(&[timed("窓ごと", 0, 1_500)]);
        assert_eq!(cjk_held.len(), 3);
        assert!(cjk_held.iter().all(|p| p.swell() > 0.0));
        let half_width = [timed("ｷ", 0, 350), timed("ﾐ", 350, 700)];
        assert_eq!(pieces(&half_width).len(), 2);
        let hangul = [timed("한", 0, 400), timed("글", 400, 800)];
        let parts = pieces(&hangul);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].range, 0.."한글".len());
        assert_eq!(parts[0].word.slices.len(), 2);
    }

    #[test]
    fn neighbouring_held_letters_agree_at_their_shared_edge() {
        let text = "someday";
        let style = theme::LyricsType::default().fullscreen_style(false);
        let ink = Ink {
            lit: Color::WHITE,
            dim: Color::BLACK,
            note: Color::WHITE,
            opacity: 1.0,
            line_light: 1.0,
            style,
            width: 420.0,
            wrap: 420.0,
            end: false,
        };
        let words = [timed("some", 0, 444), timed("day", 444, 1_384)];
        let parts = pieces(&words);
        assert_eq!(parts.len(), 7);
        let geometry = placed(&ink, text, &parts);
        for i in 0..parts.len() - 1 {
            let left = ink.sweep_gradient(&parts[i], &geometry[i], 300.0).unwrap();
            let right = ink
                .sweep_gradient(&parts[i + 1], &geometry[i + 1], 300.0)
                .unwrap();
            // Kerning can overlap two boxes, so compare the colors at the same x.
            let edge = (geometry[i + 1].x - geometry[i].x) / geometry[i].width;
            let a = left.sample(edge, false);
            let b = right.sample(0.0, false);
            for k in 0..4 {
                assert!((a[k] - b[k]).abs() < 0.02, "letter {i}: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn a_cjk_line_of_single_character_slices_gets_overlays() {
        let text = "窓ごとに灯りがともる";
        let style = theme::LyricsType::default().fullscreen_style(false);
        let width = 180.0;
        let ink = Ink {
            lit: Color::WHITE,
            dim: Color::BLACK,
            note: Color::WHITE,
            opacity: 1.0,
            line_light: 1.0,
            style,
            width,
            wrap: balanced(text, style, width),
            end: false,
        };
        let words: Vec<LyricWord> = text
            .char_indices()
            .enumerate()
            .map(|(i, (b, c))| LyricWord {
                start_ms: 1_000 + i as u64 * 100,
                end_ms: 1_100 + i as u64 * 100,
                text: text[b..b + c.len_utf8()].into(),
            })
            .collect();
        let parts = pieces(&words);
        assert_eq!(parts.len(), text.chars().count());
        let geometry = placed(&ink, text, &parts);
        assert_eq!(geometry.len(), parts.len());
        let rows = rune::text::measure_line_metrics(text, style, Some(ink.wrap));
        assert!(rows.len() > 1);
        let mut last_x: Vec<Option<f32>> = vec![None; rows.len()];
        for (p, g) in parts.iter().zip(geometry.iter()) {
            let row = rows
                .iter()
                .position(|r| r.range.start <= p.range.start && p.range.end <= r.range.end)
                .unwrap();
            if let Some(prev) = last_x[row] {
                assert!(g.x > prev);
            }
            last_x[row] = Some(g.x);
        }
        assert!(ink.sweep(text, &words, 1_500.0).is_some());
    }

    #[test]
    fn words_light_up_at_once_with_reduced_motion() {
        let l = line();
        let (lit, dim) = (Color::WHITE, Color::WHITE.alpha(0.3));
        let colors: Vec<_> = word_spans(&l.words, 1_000.0, lit, dim, true)
            .iter()
            .map(|s| s.color)
            .collect();
        assert_eq!(colors, [Some(lit), Some(lit), Some(dim)]);
        assert_eq!(unlit(Some(3), 5, true).1, 0.0);
    }

    #[test]
    fn a_pronunciation_leads_and_the_line_goes_under_it() {
        let ty = |pronunciation, translation| theme::LyricsType {
            pronunciation,
            translation,
            ..Default::default()
        };
        let mut l = line();
        l.pronunciation = Some(lyra_core::LyricText {
            text: "Said".into(),
            words: vec![LyricWord {
                start_ms: 0,
                end_ms: 900,
                text: "Said".into(),
            }],
        });
        l.translation = Some("Meant".into());
        let off = shown(&l, ty(false, false));
        assert_eq!((off.text, off.notes), ("Hold the signal", [None, None]));
        let on = shown(&l, ty(true, true));
        assert_eq!((on.text, on.words.len()), ("Said", 1));
        assert_eq!(on.notes, [Some("Hold the signal"), Some("Meant")]);
    }

    #[test]
    fn a_second_singer_aligns_to_the_end() {
        let mut a = line();
        let mut b = line();
        a.agent = Some("v1".into());
        b.agent = Some("v2".into());
        let lines = vec![a.clone(), b, a];
        assert_eq!(ends_right(&lines), vec![false, true, false]);
        assert!(ends_right(&lines[..1]).is_empty());
    }

    #[test]
    fn immediate_and_sliced_columns_cache_the_same_duet_alignment() {
        use std::time::Duration;

        use crate::app::{Load, Saved};
        use crate::backend::Backend;

        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.play_tracks(
            vec![lyra_core::Track {
                id: "duet".into(),
                duration_ms: 180_000,
                ..Default::default()
            }],
            Start::Track(0),
        );
        s.lyrics.insert(
            "duet".into(),
            Load::Ready(Lyrics {
                synced: true,
                lines: ["v1", "v2", "v1", "v2"]
                    .map(|agent| LyricLine {
                        agent: Some(agent.into()),
                        ..line()
                    })
                    .into(),
                ..Default::default()
            }),
        );
        s.window_size.set((1200.0, 800.0));
        let (w, h) = super::super::player::fs_panel_box(&s, 1200.0, 800.0);
        let ly = s.current_lyrics().unwrap();
        let ty = s.lyrics_type();
        let (style, gap, _) = fs_metrics(w, h, ty, s.fullscreen_lyrics_layout());
        let blank_h = big_blank_h();
        let scale = s.ui_scale.get();
        let fp = lyrics_fingerprint(ly);
        COLUMN_MEMO.with(|m| m.take());
        let immediate = column_layout(
            ly,
            fp,
            ty,
            style,
            ColumnBox {
                w,
                gap,
                blank_h,
                scale,
            },
        );
        assert_eq!(&*immediate.ends_right, &[false, true, false, true]);

        COLUMN_MEMO.with(|m| m.take());
        COLUMN_PREP.with(|p| *p.borrow_mut() = None);
        assert!(!prepare_big(&s, Duration::ZERO));
        assert!(prepare_big(&s, Duration::MAX));
        let key = column_key(fp, ty, style, w, gap, blank_h, scale);
        let prepared = lru_get(&COLUMN_MEMO, |c| c.key == key).unwrap().column;
        assert_eq!(prepared.ends_right, immediate.ends_right);
        assert_eq!(prepared.heights, immediate.heights);
        assert_eq!(prepared.tops, immediate.tops);
        assert_eq!(prepared.wraps, immediate.wraps);
    }

    #[test]
    fn classic_size_steps_keep_a_duets_words_inside_their_column() {
        use theme::LyricsSize;

        let width = 619.0;
        let mut previous = 0.0;
        for size in LyricsSize::OPTIONS {
            let ty = theme::LyricsType {
                size,
                ..Default::default()
            };
            let (style, _, _) = fs_metrics(width, 806.0, ty, FullscreenLayout::Classic);
            assert!(style.size > previous);
            previous = style.size;
            if size == LyricsSize::Default {
                assert_eq!(style.size, 42.0);
            } else if size == LyricsSize::Large {
                assert!((style.size - 48.0).abs() < 0.5);
            }
            assert_eq!(word_rise(style.size).fract(), 0.0);
            let text = "Every window holds a light, every light a name";
            let wrap = balanced(text, style, width);
            let words: Vec<LyricWord> = text
                .split_inclusive(' ')
                .map(|word| LyricWord {
                    text: word.into(),
                    start_ms: 0,
                    end_ms: 400,
                })
                .collect();
            let parts = pieces(&words);
            for end in [false, true] {
                let ink = Ink {
                    style,
                    width,
                    wrap,
                    end,
                    opacity: 1.0,
                    line_light: 1.0,
                    lit: Color::WHITE,
                    dim: Color::BLACK,
                    note: Color::WHITE,
                };
                let geometry = placed(&ink, text, &parts);
                let mut start = 0;
                for (i, word) in text.split_inclusive(' ').enumerate() {
                    let g = &geometry[i];
                    assert!(g.x >= -1.0 && g.x + g.width <= width + 1.0);
                    start += word.len();
                    if !end && word == "Every " {
                        assert!(g.x.abs() < 1.0);
                    }
                    if end && start == text.len() {
                        assert!((g.x + g.width - width).abs() < 1.0);
                    }
                }
            }
        }
    }

    #[test]
    fn the_sweep_follows_the_text_that_is_shown() {
        let ink = Ink {
            lit: Color::WHITE,
            dim: Color::BLACK,
            note: Color::WHITE,
            opacity: 1.0,
            line_light: 1.0,
            style: theme::LyricsType::default().fullscreen_style(false),
            width: 600.0,
            wrap: 600.0,
            end: false,
        };
        let word = |text: &str, start_ms| LyricWord {
            start_ms,
            end_ms: start_ms + 1_000,
            text: text.into(),
        };
        // The same moment before and after Pronunciation is turned on.
        for [one, two] in [["दो", " दिल"], ["Do", " dil"]] {
            let words = [word(one, 1_000), word(two, 2_000)];
            assert!(ink.sweep(&format!("{one}{two}"), &words, 2_200.0).is_some());
        }
    }

    #[test]
    fn a_backing_vocal_sits_close_to_its_own_line() {
        let at = |start_ms, background| LyricLine {
            start_ms,
            background,
            ..line()
        };
        let lines = [
            at(1_000, false),
            at(2_000, true),
            at(5_000, true),
            at(5_000, false),
        ];
        // The second backing vocal starts the next line, so it is above that one.
        let tops = column_tops(&lines, &[20.0, 10.0, 10.0, 20.0], 10.0);
        assert_eq!(tops, [0.0, 23.0, 43.0, 56.0]);
        // The first line rests at the anchor, unless it is too tall for that.
        assert_eq!(
            centered_scroll(&tops, &[20.0, 10.0, 10.0, 20.0], 3, 30.0),
            56.0
        );
        assert_eq!(centered_scroll(&[0.0, 100.0], &[90.0, 20.0], 1, 30.0), 80.0);
    }

    #[test]
    fn a_hand_scroll_holds_follow_and_programmatic_scrolls_do_not() {
        let hand = HandScroll::new();
        hand.note(false, 5.0);
        assert!(!hand.held(5.0), "programmatic scroll counted as the user");
        hand.note(true, 10.0);
        assert!(hand.held(14.0));
        assert!(!hand.held(16.0));
        hand.note(false, 20.0);
        assert!(!hand.held(20.0));
        hand.note(true, 22.0);
        assert!(hand.held(22.0));
        hand.clear();
        assert!(!hand.held(22.0));
    }

    #[test]
    fn measuring_the_same_column_again_reuses_the_heights() {
        let lines: Vec<_> = (0..80)
            .map(|i| {
                let mut l = line();
                l.text = format!("line {i} holds a few words of a verse");
                l.start_ms = i * 1000;
                l
            })
            .collect();
        let ly = Lyrics {
            synced: true,
            lines,
            ..Default::default()
        };
        let ty = theme::LyricsType::default();
        let (fp, style) = (lyrics_fingerprint(&ly), ty.fullscreen_style(false));
        let heights = |w| {
            column_layout(
                &ly,
                fp,
                ty,
                style,
                ColumnBox {
                    w,
                    gap: BIG_GAP,
                    blank_h: 24.0,
                    scale: 1.0,
                },
            )
            .heights
        };
        let first = heights(420.0);
        for _ in 0..30 {
            let cached = heights(420.0);
            assert!(
                Arc::ptr_eq(&cached, &first),
                "identical column measurement must reuse the cached Arc<[f32]>"
            );
        }
        let resized = heights(480.0);
        assert!(
            !Arc::ptr_eq(&resized, &first),
            "different width must compute a separate column layout"
        );
    }

    #[test]
    fn rows_come_out_even_without_adding_one() {
        let style = theme::LyricsType::default().fullscreen_style(false);
        let rows = |text: &str, w| rune::text::measure_line_metrics(text, style, Some(w));
        for text in [
            "Every window holds a light and every light holds a name",
            "हर खिड़की में एक रोशनी है और हर रोशनी का एक नाम है",
            "كل نافذة فيها ضوء وكل ضوء له اسم يعرفه البحر",
            "窓ごとに灯りがともる夜の海辺を歩",
        ] {
            // Font fallback changes the advance, especially for Japanese on CI.
            // Leave a short second row for the balancer to redistribute.
            let width = rune::text::advance(text, style) * 0.8;
            let wrap = balanced(text, style, width);
            let (before, after) = (rows(text, width), rows(text, wrap));
            assert!(before.len() > 1, "{text} takes more than one row");
            assert_eq!(after.len(), before.len(), "{text}");
            let shortest = |rows: &[rune::text::MeasuredLineMetrics]| {
                let widths = rows
                    .iter()
                    .map(|r| rune::text::advance(text[r.range.clone()].trim_end(), style));
                widths.fold(f32::MAX, f32::min)
            };
            assert!(shortest(&after) > width * 0.4, "{text}");
        }
        let width = 420.0;
        assert_eq!(balanced("Pray for me", style, width), width);
        assert_eq!(balanced(&"o".repeat(80), style, width), width);
    }

    #[test]
    fn a_second_singers_word_lights_up_in_its_balanced_row() {
        let text = "Every window holds a light and every light holds a name";
        let style = theme::LyricsType::default().fullscreen_style(false);
        let ink = |end| Ink {
            lit: Color::WHITE,
            dim: Color::BLACK,
            note: Color::WHITE,
            opacity: 1.0,
            line_light: 1.0,
            style,
            width: 420.0,
            wrap: balanced(text, style, 420.0),
            end,
        };
        let words: Vec<LyricWord> = text
            .split_inclusive(' ')
            .map(|word| LyricWord {
                text: word.into(),
                start_ms: 0,
                end_ms: 900,
            })
            .collect();
        let parts = pieces(&words);
        let at = |end| placed(&ink(end), text, &parts);
        // The line's last word ends at the edge of the column it is aligned to.
        let right = at(true);
        let last = right.len() - 1;
        assert!((right[last].x + right[last].width - 420.0).abs() < 1.0);
        let left = at(false);
        assert!(left[last].x + left[last].width < ink(false).wrap + 1.0);
    }

    #[test]
    fn the_large_lyrics_follow_the_song_in_every_view_that_has_them() {
        use crate::app::{Panel, Saved};
        use crate::backend::Backend;
        use crate::ui::mini::{MiniStyle, SQUARE_DRAWER_SIZE};
        use rune::{Env, Runtime};

        use FullscreenLayout::{Classic, Immersive};
        for (mini, size, layout) in [
            (false, (1440.0, 900.0), Immersive),
            (false, (900.0, 900.0), Immersive),
            (false, (560.0, 700.0), Immersive),
            (true, SQUARE_DRAWER_SIZE, Immersive),
            (false, (1440.0, 900.0), Classic),
            (false, (900.0, 900.0), Classic),
            (false, (560.0, 700.0), Classic),
            (true, SQUARE_DRAWER_SIZE, Classic),
        ] {
            let mut s = Lyra::new(
                Backend::mock(),
                Saved {
                    fullscreen_layout: layout,
                    ..Saved::default()
                },
            );
            s.sync = true;
            let track = lyra_core::Track {
                id: "t1".into(),
                title: "Song".into(),
                duration_ms: 180_000,
                ..Default::default()
            };
            s.play_tracks(vec![track], Start::Track(0));
            let lines = (0..40).map(|i| LyricLine {
                start_ms: 2_000 + i * 4_000,
                end_ms: 5_500 + i * 4_000,
                text: format!("Line {i} of the song, long enough for a second row"),
                translation: Some("What it means".into()),
                ..Default::default()
            });
            let lyrics = Lyrics {
                synced: true,
                lines: lines.collect(),
                ..Default::default()
            };
            s.lyrics
                .insert("t1".into(), crate::app::Load::Ready(lyrics));
            s.fullscreen = !mini;
            s.fs_panel = Panel::Lyrics;
            s.mini.active = mini;
            s.mini.style = MiniStyle::Square;
            s.mini.panel = Panel::Lyrics;
            assert_eq!(
                s.fullscreen_lyrics_layout(),
                if mini { Immersive } else { layout }
            );
            let mut rt = Runtime::new(s, crate::ui::view, size, Env::default());
            rt.frame(0.0);
            let view = rt.presented(FS_SCROLL).unwrap().0;
            for i in [0, 20, 39] {
                rt.update(|s, tx| {
                    s.seek_ms(4_000.0 + i as f64 * 4_000.0);
                    s.follow_lyrics(tx);
                });
                for _ in 0..120 {
                    rt.frame(1.0 / 60.0);
                }
                let line = rt.presented(&format!("L{i}")).unwrap().0;
                let middle = (line[1] + line[3] * 0.5 - view[1]) / view[3];
                assert!(
                    (0.30..0.50).contains(&middle),
                    "{middle} for {i} in {size:?}"
                );
                assert!(line[0] >= view[0] - 0.5 && line[0] + line[2] <= view[0] + view[2] + 0.5);
            }
            // Before the first line they go back to the top.
            rt.update(|s, tx| {
                s.seek_ms(0.0);
                s.follow_lyrics(tx);
            });
            for _ in 0..120 {
                rt.frame(1.0 / 60.0);
            }
            assert!(rt.scroll_offset_f64(FS_SCROLL).unwrap().1 < 1.0);
        }
    }

    #[test]
    fn opening_mid_song_shows_the_current_verse_as_the_panel_appears() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.play_tracks(
            vec![lyra_core::Track {
                id: "t1".into(),
                title: "Song".into(),
                duration_ms: 180_000,
                ..Default::default()
            }],
            Start::Track(0),
        );
        s.seek_ms(33_000.0);
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.poll = Some(|s, t, tx| s.tick(t, tx));
        rt.frame(0.0);
        rt.frame(0.016);
        for trigger in ["bar-meta", "fs-tab-lyrics"] {
            rt.click(trigger);
            for _ in 0..6 {
                rt.frame(1.0 / 60.0);
            }
            let view = rt.presented(FS_SCROLL).unwrap().0;
            let line = rt.presented("L8").unwrap().0;
            let anchor = (line[1] + 0.5 * line[3] - view[1]) / view[3];
            assert!((anchor - BIG_ANCHOR).abs() < 0.02, "{trigger}: {anchor}");
            rt.click("fs-tab-queue");
            for _ in 0..30 {
                rt.frame(1.0 / 60.0);
            }
        }
    }

    #[test]
    fn fullscreen_lyrics_can_scroll_by_wheel() {
        use crate::app::{Load, Panel, Saved};
        use crate::backend::Backend;
        use rune::{Env, Runtime, WheelEvent};

        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        s.fullscreen = true;
        s.fs_panel = Panel::Lyrics;
        let track = lyra_core::Track {
            id: "t1".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms: 180_000,
            ..Default::default()
        };
        s.play_tracks(vec![track], Start::Track(0));
        let lines: Vec<LyricLine> = (0..40)
            .map(|i| LyricLine {
                start_ms: i * 4000,
                end_ms: i * 4000 + 3500,
                text: format!("Line {i} of synced fullscreen lyrics that wraps nicely"),
                ..Default::default()
            })
            .collect();
        s.lyrics.insert(
            "t1".into(),
            Load::Ready(Lyrics {
                synced: true,
                lines,
                ..Default::default()
            }),
        );
        s.lyric_line = Some(0);

        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.016);
        let max = rt.scroll_max_f64(FS_SCROLL);
        let off0 = rt.scroll_offset_f64(FS_SCROLL);
        assert!(
            max.map(|m| m.1).unwrap_or(0.0) > 500.0,
            "no vertical scroll range: {max:?}"
        );
        assert!(!rt.state.lyric_hand.held(0.016));
        rt.wheel_event(WheelEvent::new(0.0, -180.0).at(900.0, 400.0));
        for _ in 0..20 {
            rt.frame(0.016);
        }
        let off1 = rt.scroll_offset_f64(FS_SCROLL);
        assert!(
            off1.map(|o| o.1).unwrap_or(0.0) > 20.0,
            "off0={off0:?} off1={off1:?}"
        );
        assert!(rt.state.lyric_hand.held(0.35));
    }

    #[test]
    fn lyrics_fingerprint_distinguishes_text_agent_and_word_changes() {
        let base = line();
        let fp = |l: LyricLine| {
            lyrics_fingerprint(&Lyrics {
                synced: true,
                lines: vec![l],
                ..Default::default()
            })
        };
        let base_fp = fp(base.clone());

        let mut text_diff = base.clone();
        text_diff.text = "Fold the signal".into();
        assert_ne!(base_fp, fp(text_diff));

        let mut agent_diff = base.clone();
        agent_diff.agent = Some("v2".into());
        assert_ne!(base_fp, fp(agent_diff));

        let mut bg_diff = base.clone();
        bg_diff.background = true;
        assert_ne!(base_fp, fp(bg_diff));

        let mut timing_diff = base.clone();
        timing_diff.words[0].end_ms += 50;
        assert_ne!(base_fp, fp(timing_diff));

        let mut word_diff = base;
        word_diff.words[0].text = "Cold ".into();
        assert_ne!(base_fp, fp(word_diff));
    }

    #[test]
    fn drawer_lyrics_anchor_caps_for_short_miniplayer_drawer() {
        let lines: Vec<LyricLine> = (0..12)
            .map(|i| LyricLine {
                start_ms: i * 3000,
                end_ms: i * 3000 + 2500,
                text: format!("Short lyric line {i}"),
                ..Default::default()
            })
            .collect();
        let ly = Lyrics {
            synced: true,
            lines,
            ..Default::default()
        };
        let tall = drawer_scroll_y(&ly, 260.0, 500.0, 4, Default::default(), 1.0);
        let short = drawer_scroll_y(&ly, 260.0, 180.0, 4, Default::default(), 1.0);
        // With height=180 (0.35*180=63 < 96), active line anchors higher so scroll_y is larger.
        assert!(
            short > tall + 25.0,
            "expected short drawer scroll_y ({short}) > tall ({tall}) due to capped anchor"
        );
    }

    #[test]
    fn lyric_glide_blur_preserves_settled_tiers_and_keeps_lit_lines_sharp() {
        use crate::app::Saved;
        use crate::backend::Backend;

        assert_eq!(unlit(Some(4), 4, false).1, 0.0);
        assert_eq!(unlit(Some(4), 3, false).1, 0.0);
        assert_eq!(unlit(Some(4), 2, false).1, 2.0 * BLUR_STEP);
        assert_eq!(unlit(Some(4), 7, false).1, 4.0 * BLUR_STEP);
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.lyric_line = Some(4);
        assert_eq!(
            moving_focus(&s, 2, Light::default(), false).1,
            2.0 * BLUR_STEP
        );
        assert_eq!(
            moving_focus(
                &s,
                2,
                Light {
                    text: 1.0,
                    rest: 1.0
                },
                false
            )
            .1,
            0.0
        );
        assert_eq!(moving_focus(&s, 2, Light::default(), true).1, 0.0);
    }

    #[test]
    fn fullscreen_lyrics_scroll_has_no_linear_mask_layer() {
        use crate::app::{Load, Panel, Saved};
        use crate::backend::Backend;
        use rune::{Cx, Env, Runtime};

        fn big_only(s: &Lyra, _: &mut Cx<Lyra>) -> El {
            big(s, 900.0, 600.0, false)
        }
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.fullscreen = true;
        s.fs_panel = Panel::Lyrics;
        let track = lyra_core::Track {
            id: "t1".into(),
            title: "Song".into(),
            duration_ms: 180_000,
            ..Default::default()
        };
        s.play_tracks(vec![track], Start::Track(0));
        s.lyrics.insert(
            "t1".into(),
            Load::Ready(Lyrics {
                synced: true,
                lines: vec![line()],
                ..Default::default()
            }),
        );
        s.lyric_line = Some(0);
        let mut rt = Runtime::new(s, big_only, (900.0, 600.0), Env::default());
        rt.frame(0.0);
        assert!(
            rt.presented(FS_SCROLL).is_some(),
            "fullscreen lyric scroll must render"
        );
        assert!(
            rt.layer_masks().is_empty(),
            "fs-lyric-scroll must fade inline without a linear mask layer"
        );
    }

    #[test]
    fn long_lyrics_keep_every_line_mounted_and_clickable() {
        use std::collections::HashSet;

        use crate::app::{Load, Panel, Saved};
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.fullscreen = true;
        s.fs_panel = Panel::Lyrics;
        s.play_tracks(
            vec![lyra_core::Track {
                id: "t1".into(),
                title: "Long Song".into(),
                duration_ms: 400_000,
                ..Default::default()
            }],
            Start::Track(0),
        );
        let lines: Vec<LyricLine> = (0..80)
            .map(|i| LyricLine {
                start_ms: i * 4_000,
                end_ms: i * 4_000 + 3_500,
                text: format!("Lyric line {i} stays mounted"),
                ..Default::default()
            })
            .collect();
        s.lyrics.insert(
            "t1".into(),
            Load::Ready(Lyrics {
                synced: true,
                lines,
                ..Default::default()
            }),
        );
        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        for _ in 0..120 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }

        // Every line (including offscreen ones) stays mounted so keyboard focus, text
        // selection and scroll anchoring keep seeing the full lyric column.
        let keys: HashSet<String> = rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting)
            .filter_map(|e| e.key)
            .collect();
        for i in 0..80 {
            let key = format!("L{i}");
            assert!(keys.contains(&key), "line {i} must stay mounted");
        }

        // Hit-testing a visible line still seeks to its start time.
        rt.click("L1");
        assert_eq!(
            rt.state.status.position,
            std::time::Duration::from_millis(4_000),
            "clicking L1 seeks to its lyric start"
        );
    }
}
