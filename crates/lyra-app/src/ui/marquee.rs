//! Smooth overflow-only marquee titles for player bar, full-screen Now Playing and MiniPlayer.
//!
//! Rune's translating marquee fast path handles the motion without rebuilding the view:
//! only overflowing titles receive a linear sideways [`LoopSpec::slide`], and the title
//! viewport reports its width once per layout change so motion starts and resets only when
//! the text actually overflows. Fits, paused playback, hidden/unfocused windows and reduce
//! motion (app preference or the effective OS setting from Rune) schedule no loop wakeups and
//! keep a start-aligned trailing ellipsis instead.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use lyra_core::PlayerState;
use rune::{Color, Easing, El, LoopSpec, TextStyle, Tx, el, row, text};

use crate::app::Lyra;

const GAP_POINTS: f32 = 44.0;
const SPEED_POINTS_PER_SEC: f32 = 42.0;
const MARQUEE_FPS: f32 = 60.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    Bar,
    Fullscreen,
    MiniSquare,
    MiniStrip,
}

impl Slot {
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Bar => 0,
            Self::Fullscreen => 1,
            Self::MiniSquare => 2,
            Self::MiniStrip => 3,
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Bar => "bar",
            Self::Fullscreen => "fullscreen",
            Self::MiniSquare => "mini-square",
            Self::MiniStrip => "mini-strip",
        }
    }
}

/// Whether an overflowing title should scroll now. Fits stay still; playback must be
/// running, and the window visible/focused/not reducing motion through [`Lyra::motion_allowed`].
pub(crate) fn should_scroll(
    text_width: f32,
    viewport_width: f32,
    playing: bool,
    motion_allowed: bool,
) -> bool {
    motion_allowed
        && playing
        && viewport_width > 0.5
        && text_width.is_finite()
        && text_width > viewport_width + 0.5
}

pub(crate) fn playing(s: &Lyra) -> bool {
    s.status.state == PlayerState::Playing
}

fn title_hash(title: &str, font: TextStyle) -> u64 {
    let mut hasher = DefaultHasher::new();
    title.hash(&mut hasher);
    font.hash(&mut hasher);
    hasher.finish()
}

/// One title viewport. It always measures its laid-out width; a title that overflows while
/// allowed scrolls as two copies of the text in a seamless loop, then resets on title or
/// width change because the sliding row's key carries both. When motion is reduced (by the app
/// or the OS setting Rune reports) or otherwise disallowed, the title stays static with a
/// start-aligned trailing ellipsis and mounts no loop.
pub(crate) fn title(
    s: &Lyra,
    title: &str,
    font: TextStyle,
    color: Color,
    slot: Slot,
    reduced_motion: bool,
) -> El {
    let index = slot.index();
    let viewport_width = s.marquee_widths[index];
    let text_width = rune::text::advance(title, font);
    let scroll = should_scroll(
        text_width,
        viewport_width,
        playing(s),
        s.motion_allowed() && !reduced_motion,
    );

    let mut viewport = el()
        .key(format!("marquee-view-{}", slot.key()))
        .shrink()
        .min_w(0.0)
        .on_layout_tx(move |s: &mut Lyra, rect: [f32; 4], tx: &mut Tx| {
            let width = rect[2].max(0.0);
            let previous = s.marquee_widths[index];
            if (previous - width).abs() <= 0.5 {
                tx.live_only();
                return;
            }
            let allowed = s.motion_allowed() && !reduced_motion;
            let was_scrolling = should_scroll(text_width, previous, playing(s), allowed);
            let will_scroll = should_scroll(text_width, width, playing(s), allowed);
            s.marquee_widths[index] = width;
            // A fitting title stays on the same static text node, so recording its viewport
            // width needs no follow-up view commit. Overflow transitions and width changes
            // while a loop is mounted still rebuild to start, stop, or reset the strip.
            if !was_scrolling && !will_scroll {
                tx.live_only();
            }
        });
    if scroll {
        let gap = GAP_POINTS;
        let period = f64::from(((text_width + gap) / SPEED_POINTS_PER_SEC).max(2.0));
        let spec = LoopSpec::slide(period, [0.0, 0.0], [-0.5, 0.0])
            .easing(Easing::LINEAR)
            .fps(MARQUEE_FPS);
        let width_key = viewport_width.to_bits();
        let title_key = title_hash(title, font);
        let strip = row()
            .key(format!(
                "marquee-{}-{title_key:016x}-{width_key:08x}",
                slot.key()
            ))
            .w(2.0 * (text_width + gap))
            .h(font.line_px())
            .gap(gap)
            .center_y()
            .looping(spec)
            .child(
                text(title)
                    .font(font)
                    .color(color)
                    .w(text_width)
                    .shrink_by(0.0),
            )
            .child(
                text(title)
                    .font(font)
                    .color(color)
                    .w(text_width)
                    .shrink_by(0.0)
                    .a11y_hidden(),
            );
        viewport = viewport.clip_x().child(strip);
    } else {
        // Standard end truncation keeps the beginning of the title anchored at the start and
        // places the ellipsis at the trailing edge, matching the paused/static treatment.
        viewport = viewport.child(
            text(title)
                .key(format!("marquee-static-{}", slot.key()))
                .font(font)
                .color(color)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    viewport
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_overflowing_playing_allowed_titles_scroll() {
        assert!(!should_scroll(80.0, 200.0, true, true));
        assert!(!should_scroll(200.0, 200.0, true, true));
        assert!(should_scroll(201.0, 200.0, true, true));
        assert!(
            !should_scroll(300.0, 0.0, true, true),
            "unmeasured viewport"
        );
        assert!(!should_scroll(300.0, 200.0, false, true), "paused playback");
        assert!(
            !should_scroll(300.0, 200.0, true, false),
            "hidden/reduced/unfocused"
        );
        assert!(!should_scroll(f32::NAN, 200.0, true, true));
        assert_eq!(Slot::Bar.index(), 0);
        assert_eq!(Slot::MiniStrip.index(), 3);
    }
}
