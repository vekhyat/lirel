//! Apple Music music-video preview cards. Lirel never embeds or streams videos: a card
//! shows Apple's artwork and metadata and offers an explicit browser action on Apple Music.

use std::collections::HashSet;

use lyra_core::Track;
use rune::{Color, Cursor, El, col, el, row};

use crate::app::Lyra;
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, artwork, ic, section_title};

pub(crate) fn card(s: &Lyra, track: &Track, key: String, width: f32, t: Theme) -> El {
    let height = (width * 9.0 / 16.0).round();
    let video = track.clone();
    col()
        .key(key)
        .w(width)
        .gap(7.0)
        .hover_group()
        .role("button")
        .label(tr!("action.watch_video", title = track.title))
        .focusable(true)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut Lyra| s.open_video(&video))
        .child(
            el().key("video-art")
                .size(width, height)
                .radius(8.0)
                .clip_rounded(8.0)
                .shadow(3.0, 12.0, t.shadow_soft)
                .child(artwork(s, track.artwork.as_ref(), width, height, 8.0, t))
                .child(
                    el().key("video-mark")
                        .pin(Some(8.0), None, None, Some(8.0))
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(Color::BLACK.alpha(0.62))
                        .child(kit::label(tr!("label.video"), theme::TINY, Color::WHITE)),
                ),
        )
        .child(kit::card_meta(
            &track.title,
            &track.artist,
            width,
            t.text2,
            t,
        ))
        .child(
            row()
                .key("video-action")
                .gap(5.0)
                .center_y()
                .child(ic(&icons::EXTERNAL, 11.0, t.accent_text))
                .child(kit::label(
                    tr!("action.watch_on_apple_music"),
                    theme::SMALL_STRONG,
                    t.accent_text,
                )),
        )
}

pub(crate) fn shelf(s: &Lyra, key: &str, title: &str, videos: &[Track], w: f32, t: Theme) -> El {
    let tile: f32 = if w < 560.0 { 210.0 } else { 248.0 };
    let mut strip = row().key("strip").gap(16.0).pt(4.0).pb(8.0).pr(8.0);
    let mut seen = HashSet::with_capacity(videos.len());
    for (index, track) in videos.iter().enumerate() {
        let card_key = if !track.id.is_empty() && seen.insert(track.id.as_str()) {
            format!("video-{}", track.id)
        } else {
            format!("video-{}-{index}", track.id)
        };
        strip = strip.child(card(s, track, card_key, tile, t));
    }
    col()
        .key(key)
        .w_full()
        .gap(10.0)
        .child(section_title(title, t))
        .child(kit::horizontal_strip(&format!("{key}-scroll"), strip, 20.0))
}

pub(crate) fn grid(s: &Lyra, key: &str, videos: &[Track], w: f32, t: Theme) -> El {
    let (_, tile, gap) = kit::grid_metrics(w, 18.0, 250.0);
    let mut grid = row().key(key).w_full().flex_wrap().gaps(24.0, gap);
    let mut seen = HashSet::with_capacity(videos.len());
    for (index, track) in videos.iter().enumerate() {
        let card_key = if !track.id.is_empty() && seen.insert(track.id.as_str()) {
            format!("video-{}", track.id)
        } else {
            format!("video-{}-{index}", track.id)
        };
        grid = grid.child(card(s, track, card_key, tile, t));
    }
    grid
}
