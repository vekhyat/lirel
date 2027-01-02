//! Apple Music MiniPlayer: a small window (360×375) whose cover fades into the light behind its
//! controls, or (360×690) lyrics or the queue on that light; plus a compact strip mode (340×84).

use lyra_core::Track;
use rune::{Color, El, Transition, col, el, row, text};
use serde::{Deserialize, Serialize};

use crate::app::gestures::Surface;
use crate::app::{Lyra, Panel};
use crate::icons;
use crate::queue::Repeat;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ChildOpt, Tint, button_box, flex_col, glass, ic, icon_btn, pin_fill};
use crate::ui::marquee::Slot as MarqueeSlot;
use crate::ui::menu::{self, MenuTarget};
use crate::ui::player::{
    PANEL_SWITCH_SLIDE, PANEL_TITLE_SLIDE, backdrop_over, bar_favorite_btn_sized, clock_label,
    clock_sample, drawer_body, drawer_container_transition, panel_action_transition,
    panel_switch_transition, play_pause_btn, playing_next_list, repeat_meta, scrub_drag,
    scrubber_track, seek_slider, transport_toggle, volume_slider,
};
use crate::ui::{automix, lyrics, lyrics_options};

/// Scoped per-style matched IDs so selection glides between Lyrics and Queue within a MiniPlayer
/// layout without launching a flight across native window resizes between Square and Strip modes.
const SQUARE_PANEL_PILL: &str = "mini-square-panel-selection";
const STRIP_PANEL_PILL: &str = "mini-strip-panel-selection";

pub const SQUARE_SIZE: (f32, f32) = (360.0, 375.0);
pub const SQUARE_DRAWER_SIZE: (f32, f32) = (360.0, 690.0);
pub const STRIP_SIZE: (f32, f32) = (340.0, 84.0);
pub const STRIP_DRAWER_SIZE: (f32, f32) = (340.0, 324.0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MiniStyle {
    #[default]
    Square,
    Strip,
}

impl MiniStyle {
    /// The smallest window that its controls fit in.
    pub fn min_size(self) -> (f32, f32) {
        match self {
            Self::Square => (280.0, 280.0),
            Self::Strip => (280.0, 84.0),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MiniState {
    pub active: bool,
    pub style: MiniStyle,
    pub on_top: bool,
    pub panel: Panel,
    pub controls_pinned: bool,
}

impl MiniState {
    pub fn target_size(&self) -> (f32, f32) {
        match (self.style, self.panel != Panel::None) {
            (MiniStyle::Square, false) => SQUARE_SIZE,
            (MiniStyle::Square, true) => SQUARE_DRAWER_SIZE,
            (MiniStyle::Strip, false) => STRIP_SIZE,
            (MiniStyle::Strip, true) => STRIP_DRAWER_SIZE,
        }
    }
}

pub fn view(s: &Lyra, w: f32, h: f32, t: Theme) -> El {
    let open = s.mini.panel != Panel::None;
    match s.mini.style {
        MiniStyle::Square => square_view(s, w, h, open, t),
        MiniStyle::Strip => strip_view(s, w, h, open, t),
    }
    .on_wheel(Surface::Player.wheel())
}

/// The strip, with the lyrics or the queue in a drawer under it.
fn with_docked_drawer(key: &str, stage: El, s: &Lyra, w: f32, docked: bool, t: Theme) -> El {
    col()
        .key(key)
        .w_full()
        .h_full()
        .clip_soft(0.0)
        .child(stage)
        .child_opt(docked.then(|| {
            el().key("mini-drawer")
                .on_wheel(Surface::Inspector.wheel())
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .clip_soft(0.0)
                .fill(t.bg)
                .border_sides([t.hair, 0.0, 0.0, 0.0], t.sep)
                .transition(drawer_container_transition(0.0, 10.0, t.reduced_motion))
                .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
                .child(mini_drawer_inner(s, w, t))
        }))
}

#[allow(clippy::too_many_arguments)]
fn mini_glyph_btn(
    key: &str,
    w: f32,
    h: f32,
    r: f32,
    i: &'static rune::Icon,
    sz: f32,
    on: bool,
    idle_ink: Color,
    title: &str,
    t: Theme,
) -> El {
    let b = button_box(key, w, h, r, title)
        .checked(on)
        .hover(t.glass.hover)
        .press_scale(0.92)
        .motion(theme::SNAP)
        .child(ic(i, sz, if on { t.accent_text } else { idle_ink }));
    if on { b.fill(t.glass.sel) } else { b }
}

#[allow(clippy::too_many_arguments)]
fn mini_panel_btn(
    key: &str,
    pill_id: &str,
    w: f32,
    h: f32,
    r: f32,
    i: &'static rune::Icon,
    sz: f32,
    on: bool,
    idle_ink: Color,
    title: &str,
    t: Theme,
) -> El {
    button_box(key, w, h, r, title)
        .checked(on)
        .hover(t.glass.hover)
        .press_scale(0.92)
        .motion(theme::SNAP)
        .child_opt(on.then(|| kit::sliding_pill(pill_id, r).fill(t.glass.sel)))
        .child(ic(i, sz, if on { t.accent_text } else { idle_ink }))
}

// ── Square artwork mode (360×375, or 360×690 with lyrics or the queue) ───────

/// The margin around the controls, and their height with it.
const PAD: f32 = 14.0;
const CONTROLS_H: f32 = 140.0;
/// The controls stay this narrow in a window that a tiling desktop made wide.
const CONTROLS_MAX_W: f32 = 480.0;
/// How far above the controls the cover starts to fade.
const COVER_FADE: f32 = 90.0;
const TOP_BAR_H: f32 = 46.0;

fn square_view(s: &Lyra, w: f32, h: f32, open: bool, t: Theme) -> El {
    let d = kit::over_art(s, t);
    let from = if open {
        0.0
    } else {
        (h - CONTROLS_H - COVER_FADE).max(0.0)
    };
    let fade = if open { 0.0 } else { COVER_FADE + 30.0 };
    // Keep a stable keyed host for the backdrop so toggling the full-bleed cover above it does
    // not shift its child index and remount the blurred wash / drift animation.
    let backdrop = pin_fill(el().key("mini-square-backdrop")).child(backdrop_over(
        s,
        (w, h),
        [0.0, from],
        [0.0, fade],
        t.reduced_motion,
    ));
    let bar_rest = if open || s.mini.controls_pinned {
        1.0
    } else {
        0.0
    };
    el().key("mini-square")
        .w_full()
        .h_full()
        .clip_rounded(0.0)
        .hover_group()
        .child_opt((!open).then(|| {
            full_bleed_artwork(s, w, h, t)
                .transition(Transition::opacity())
                .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
        }))
        .child(backdrop)
        .child(pin_fill(el().key("mini-drag")).window_drag_only())
        .child_opt(open.then(|| square_panel(s, w, h - TOP_BAR_H - CONTROLS_H, d)))
        .child(square_controls(s, w, d))
        .child(
            square_top_bar(s, d)
                .group_opacity(bar_rest, 1.0)
                .motion(theme::SNAP),
        )
}

/// The lyrics or the queue, between the top bar and the controls.
fn square_panel(s: &Lyra, w: f32, h: f32, t: Theme) -> El {
    let h = h.max(0.0);
    let (fade_in, fade_out) = theme::page_fade();
    let (x, body) = if s.mini.panel == Panel::Lyrics {
        (
            18.0,
            lyrics::big(s, (w - 36.0).max(0.0), h, t.reduced_motion),
        )
    } else {
        let list = playing_next_list(s, (w - 24.0).max(160.0), t, true);
        let scroll = kit::scroll_col("drawer-scroll", 24.0).h_full();
        (0.0, scroll.child(list))
    };
    let panel = el()
        .key(format!("mini-panel-{:?}", s.mini.panel))
        .absolute(x, 0.0)
        .size((w - 2.0 * x).max(0.0), h)
        .transition(panel_switch_transition(
            s.mini.panel,
            PANEL_SWITCH_SLIDE,
            t.reduced_motion,
        ))
        .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
        .transition_opacity_motion(fade_in, fade_out)
        .child(kit::pulled(body, s, Surface::Inspector, 24.0, t));
    el().key("mini-panel-host")
        .on_wheel(Surface::Inspector.wheel())
        .absolute(0.0, TOP_BAR_H)
        .size(w, h)
        .clip_soft(0.0)
        .transition(drawer_container_transition(0.0, 12.0, t.reduced_motion))
        .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
        .child(
            pin_fill(el().key("mini-panel-stage"))
                .clip_soft(0.0)
                .mount_whole()
                .child(panel),
        )
}

/// What the player shows on the left, and how its window behaves on the right.
fn square_top_bar(s: &Lyra, t: Theme) -> El {
    let (fade_in, fade_out) = theme::page_fade();
    let btn = |key: &str, i: &'static rune::Icon, sz: f32, on: bool, title: &str| {
        mini_glyph_btn(key, 28.0, 28.0, 14.0, i, sz, on, t.text, title, t)
    };
    let panel_btn = |key: &str, i: &'static rune::Icon, target: Panel, title: &str| {
        mini_panel_btn(
            key,
            SQUARE_PANEL_PILL,
            28.0,
            28.0,
            14.0,
            i,
            14.5,
            s.mini.panel == target,
            t.text,
            title,
            t,
        )
        .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| s.toggle_mini_panel(target, tx))
    };
    let pill = |key: &str| row().key(key).h(30.0).px(1.0).center_y();
    let left = pill("mini-utility")
        .pl(6.0)
        .motion(theme::TAB_SLIDE)
        .mount_whole()
        .child(volume_slider(s, 44.0, t.text, t.track, t.text, true))
        .child(el().w(4.0))
        .child(panel_btn(
            "mini-lyrics",
            &icons::LYRICS,
            Panel::Lyrics,
            tr!("label.lyrics"),
        ))
        .child(panel_btn(
            "mini-queue",
            &icons::QUEUE,
            Panel::Queue,
            tr!("label.playing_next"),
        ))
        .child_opt((s.mini.panel == Panel::Lyrics).then(|| {
            lyrics_options::button("mini-lyrics-options", s, t.text, t.accent_text, t)
                .size(28.0, 28.0)
                .transition(panel_action_transition(t.reduced_motion))
                .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                .transition_opacity_motion(fade_in, fade_out)
        }));
    let right = pill("mini-top-actions")
        .child(
            btn(
                "mini-mode-strip",
                &icons::MINI_STRIP,
                14.0,
                false,
                tr!("player.mini_strip"),
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.set_mini_style(MiniStyle::Strip, tx)),
        )
        .child(
            btn(
                "mini-pin",
                &icons::PIN,
                13.5,
                s.mini.on_top,
                tr!("player.keep_on_top"),
            )
            .on_press(|s: &mut Lyra| s.toggle_mini_on_top()),
        )
        .child(
            btn(
                "mini-exit",
                &icons::EXPAND,
                13.0,
                false,
                tr!("player.return_to_window"),
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.set_miniplayer(false, tx)),
        );
    row()
        .key("mini-top-bar")
        .pin(Some(8.0), Some(8.0), Some(8.0), None)
        .h(30.0)
        .center_y()
        .child(glass(left, 15.0, Tint::Button, t))
        .child(el().grow(1.0).h_full().window_drag_only())
        .child(glass(right, 15.0, Tint::Button, t))
}

/// The song, how far it has got and the transport, along the bottom of the window.
fn square_controls(s: &Lyra, w: f32, t: Theme) -> El {
    let x = ((w - CONTROLS_MAX_W) * 0.5).max(PAD);
    let song = row()
        .key("mini-song")
        .w_full()
        .h(38.0)
        .gap(4.0)
        .center_y()
        .child(track_meta_block(s, t).w(0.0).grow(1.0))
        .child_opt(
            s.now
                .as_ref()
                .filter(|tr| s.favorite_action_available(tr))
                .map(|tr| bar_favorite_btn_sized(s, tr, 28.0, 15.0, t)),
        )
        .child_opt(s.now.is_some().then(|| {
            menu::more_button(
                "mini-more".into(),
                tr!("player.options"),
                28.0,
                MenuTarget::Player,
                t.text2,
                t,
            )
        }));
    col()
        .key("mini-controls")
        .pin(Some(x), None, Some(x), Some(PAD))
        .gap(10.0)
        .child(kit::pulled(song, s, Surface::Player, 10.0, t))
        .child(mini_scrubber(s, t))
        .child(square_transport(s, t))
}

fn square_transport(s: &Lyra, t: Theme) -> El {
    let in_station = s.queue.station().is_some();
    let (repeat, repeat_label) = repeat_meta(s.repeat());
    let mode = |button: El| {
        button
            .disabled(in_station)
            .opacity(if in_station { 0.4 } else { 1.0 })
    };
    row()
        .w_full()
        .h(40.0)
        .center_y()
        .justify_between()
        .child(
            mode(transport_toggle(
                "mini-shuffle",
                &icons::SHUFFLE,
                s.queue.shuffle(),
                tr!("action.shuffle"),
                t,
            ))
            .on_press(|s: &mut Lyra| s.toggle_shuffle()),
        )
        .child(mini_transport(s, false, t))
        .child(
            mode(transport_toggle(
                "mini-repeat",
                repeat,
                s.repeat() != Repeat::Off,
                repeat_label,
                t,
            ))
            .on_press(|s: &mut Lyra| s.cycle_repeat()),
        )
}

fn mini_transport(s: &Lyra, compact: bool, t: Theme) -> El {
    let has = s.now.is_some();
    let ink = if has { t.text } else { t.text3 };
    let (gap, nav_sz, nav_box, pw, ph, pr, pg) = if compact {
        (4.0, 14.0, 24.0, 28.0, 26.0, 7.0, 18.0)
    } else {
        (20.0, 21.0, 38.0, 42.0, 38.0, 10.0, 26.0)
    };
    let play_btn = play_pause_btn(
        "mini-play-pause",
        s.is_playing(),
        pw,
        ph,
        pr,
        pg,
        ink,
        t.glass.hover,
        t.press,
    );
    row()
        .key("mini-transport")
        .gap(gap)
        .center_y()
        .opacity(if has { 1.0 } else { 0.45 })
        .child(
            icon_btn(
                "mini-prev",
                &icons::PREV,
                nav_sz,
                ink,
                tr!("action.previous"),
                t,
            )
            .size(nav_box, nav_box)
            .radius(nav_box / 2.0)
            .on_press(|s: &mut Lyra| s.prev()),
        )
        .child(play_btn)
        .child(
            icon_btn(
                "mini-next",
                &icons::NEXT,
                nav_sz,
                ink,
                tr!("action.next"),
                t,
            )
            .size(nav_box, nav_box)
            .radius(nav_box / 2.0)
            .on_press(|s: &mut Lyra| s.next()),
        )
}

// ── Strip mode (540×76 / 340×84, or 340×324 with drawer) ─────────────────────

fn strip_view(s: &Lyra, w: f32, h: f32, drawer_open: bool, t: Theme) -> El {
    let docked = drawer_open && h >= 180.0;
    let tiled = !docked && h > 96.0;
    let strip_h = if docked {
        84.0
    } else if tiled {
        80.0
    } else {
        h
    };
    let card_w = if tiled {
        (w - 32.0).clamp(w.min(280.0), 560.0)
    } else {
        w
    };
    let pad_x = if card_w < 360.0 { 10.0 } else { 12.0 };
    let art_side = if card_w < 320.0 {
        44.0
    } else {
        (strip_h - 24.0).clamp(42.0, 52.0)
    };
    let wide = card_w >= 420.0;
    let utility_rest = if s.mini.controls_pinned { 1.0 } else { 0.78 };
    let bg_glass = pin_fill(el().key("mini-strip-frost"))
        .fill(if t.glass.solid {
            t.glass.opaque
        } else {
            t.glass.bar
        })
        .backdrop_blur(if t.glass.solid { 0.0 } else { 22.0 })
        .a11y_hidden();
    let top_rim = el()
        .pin(Some(0.0), Some(0.0), Some(0.0), None)
        .h(t.hair)
        .fill(t.glass.rim_top)
        .a11y_hidden();
    let thumb = match &s.now {
        Some(_) => automix::cover(s, art_side, art_side, 8.0, true, "mini-strip", t)
            .key("mini-strip-art")
            .shadow(1.0, 4.0, t.shadow_soft),
        None => el()
            .key("mini-strip-art-empty")
            .size(art_side, art_side)
            .radius(8.0)
            .continuous_corners()
            .center()
            .fill(t.control)
            .border(t.hair, t.art_border)
            .child(ic(&icons::NOTE, 18.0, t.text3)),
    };
    let identity = row()
        .key("mini-strip-identity")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .gap(if card_w < 320.0 { 8.0 } else { 10.0 })
        .center_y()
        .window_drag_only()
        .child(thumb)
        .child(strip_meta_block(s, t));
    let controls = if wide {
        let vol_w = if card_w >= 480.0 { 56.0 } else { 44.0 };
        row()
            .key("mini-strip-controls")
            .gap(10.0)
            .center_y()
            .child(mini_transport(s, true, t))
            .child(volume_slider(s, vol_w, t.text2, t.track, t.text2, t.dark))
            .child(kit::v_sep(18.0, t.sep, t))
            .child(
                strip_utility_cluster(s, false, t)
                    .group_opacity(utility_rest, 1.0)
                    .motion(theme::SNAP),
            )
    } else {
        col()
            .key("mini-strip-controls")
            .gap(4.0)
            .items_end()
            .justify_center()
            .child(
                strip_utility_cluster(s, card_w < 320.0, t)
                    .group_opacity(utility_rest, 1.0)
                    .motion(theme::SNAP),
            )
            .child(mini_transport(s, true, t))
    };
    let main_row = row()
        .key("mini-strip-row")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(3.0))
        .px(pad_x)
        .gap(if wide { 10.0 } else { 8.0 })
        .center_y()
        .child(kit::pulled(identity, s, Surface::Player, 8.0, t))
        .child(controls);

    if tiled {
        let card = glass(
            el().key("mini-strip-stage")
                .w(card_w)
                .h(strip_h)
                .clip_rounded(14.0)
                .hover_group()
                .child(main_row)
                .child(strip_edge_scrubber(s, t)),
            14.0,
            Tint::Bar,
            t,
        );
        return el()
            .key("mini-strip")
            .w_full()
            .h_full()
            .clip_rounded(0.0)
            .fill(t.bg)
            .child(
                full_bleed_artwork(s, w, h, t)
                    .blur(if t.glass.solid { 0.0 } else { 44.0 })
                    .opacity(if t.glass.solid { 0.0 } else { 0.42 })
                    .a11y_hidden(),
            )
            .child(
                pin_fill(el().key("mini-strip-backdrop-scrim"))
                    .fill(t.bg.alpha(if t.glass.solid { 1.0 } else { 0.72 }))
                    .a11y_hidden(),
            )
            .child(pin_fill(el().key("mini-drag")).window_drag_only())
            .child(pin_fill(el().center().px(16.0)).child(card));
    }

    let stage = el()
        .key("mini-strip-stage")
        .w_full()
        .h(strip_h)
        .clip_rounded(0.0)
        .hover_group()
        .child(full_bleed_artwork(s, w, strip_h, t))
        .child(bg_glass)
        .child(top_rim)
        .child(main_row)
        .child(strip_edge_scrubber(s, t));
    with_docked_drawer("mini-strip", stage, s, w, docked, t)
}

fn strip_utility_cluster(s: &Lyra, ultra_compact: bool, t: Theme) -> El {
    let (side, icon_sz, gap) = if ultra_compact {
        (22.0, 12.0, 2.0)
    } else {
        (24.0, 13.0, 4.0)
    };
    let btn = |key: &str, i: &'static rune::Icon, on: bool, lbl: &str| {
        mini_glyph_btn(key, side, side, 6.0, i, icon_sz, on, t.text2, lbl, t)
    };
    let panel_btn = |key: &str, i: &'static rune::Icon, target: Panel, lbl: &str| {
        mini_panel_btn(
            key,
            STRIP_PANEL_PILL,
            side,
            side,
            6.0,
            i,
            icon_sz,
            s.mini.panel == target,
            t.text2,
            lbl,
            t,
        )
        .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| s.toggle_mini_panel(target, tx))
    };
    row()
        .key("mini-strip-utility")
        .gap(gap)
        .center_y()
        .child(panel_btn(
            "mini-lyrics",
            &icons::LYRICS,
            Panel::Lyrics,
            tr!("label.lyrics"),
        ))
        .child(panel_btn(
            "mini-queue",
            &icons::QUEUE,
            Panel::Queue,
            tr!("label.playing_next"),
        ))
        .child(
            btn(
                "mini-mode-square",
                &icons::MINI_SQUARE,
                false,
                tr!("player.mini_square"),
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.set_mini_style(MiniStyle::Square, tx)),
        )
        .child(
            btn(
                "mini-pin",
                &icons::PIN,
                s.mini.on_top,
                tr!("player.keep_on_top"),
            )
            .on_press(|s: &mut Lyra| s.toggle_mini_on_top()),
        )
        .child(
            btn(
                "mini-exit",
                &icons::EXPAND,
                false,
                tr!("player.return_to_window"),
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.set_miniplayer(false, tx)),
        )
}

fn strip_meta_block(s: &Lyra, t: Theme) -> El {
    let Some(tr) = s.now.as_ref() else {
        return flex_col()
            .key("mini-meta")
            .gap(2.0)
            .child(kit::label_trunc(
                tr!("player.not_playing"),
                theme::BODY_STRONG,
                t.text2,
            ))
            .child(kit::label_trunc(
                tr!("player.choose_song"),
                theme::SMALL,
                t.text3,
            ));
    };
    flex_col()
        .key("mini-meta")
        .gap(2.0)
        .child(automix::handover(
            s,
            kit::title_with_explicit_marquee(
                s,
                MarqueeSlot::MiniStrip,
                &tr.title,
                theme::BODY_STRONG,
                t.text,
                5.0,
                tr.explicit,
                false,
                t,
            ),
        ))
        .child(automix::subtitle(
            s,
            credit_links(s, tr, t),
            theme::SMALL,
            t.text2,
        ))
}

fn strip_edge_scrubber(s: &Lyra, t: Theme) -> El {
    let fill = el()
        .key("mini-strip-fill")
        .w_full()
        .h_full()
        .origin(0.0, 0.5)
        .fill(t.accent)
        .live_w_frac(s.progress.bar());
    let dur = s.progress.duration_ms();
    seek_slider(
        s,
        el().key("mini-progress")
            .on_wheel(Surface::Seek.wheel())
            .pin(Some(0.0), None, Some(0.0), Some(0.0))
            .h(10.0)
            .hover_group(),
    )
    .on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
        scrub_drag(s, d, tx, dur);
    })
    .child(
        el().key("mini-strip-progress")
            .pin(Some(0.0), None, Some(0.0), Some(0.0))
            .h(3.0)
            .fill(t.track)
            .group_fill(t.badge_border)
            .motion(theme::SNAP)
            .child(fill),
    )
}

// ── Shared MiniPlayer building blocks ────────────────────────────────────────

fn full_bleed_artwork(s: &Lyra, w: f32, h: f32, t: Theme) -> El {
    automix::cover(s, w, h, 0.0, false, "mini-square", t).key("mini-art")
}

fn credit_links(s: &Lyra, tr: &Track, t: Theme) -> El {
    let link = |key: &str, label: &str, enabled: bool, want_artist: bool| {
        let txt = text(label)
            .font(theme::SMALL)
            .color(t.text2)
            .shrink()
            .min_w(0.0)
            .truncate();
        if enabled {
            let track = tr.clone();
            row()
                .key(key)
                .shrink()
                .min_w(0.0)
                .role("link")
                .label(label)
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .hover_group()
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    // The destination page belongs to the main window, not the MiniPlayer.
                    if s.mini.active {
                        s.set_miniplayer(false, tx);
                    }
                    if want_artist {
                        s.open_track_artist(&track);
                    } else {
                        s.open_track_album(&track);
                    }
                })
                .child(txt.group_color(t.text))
        } else {
            txt
        }
    };
    let mut row = row().w_full().min_w(0.0).gap(5.0).center_y();
    if !tr.artist.is_empty() {
        row = row.child(link(
            "mini-artist-link",
            &tr.artist,
            s.can_open_track_artist(tr),
            true,
        ));
    }
    if !tr.artist.is_empty() && !tr.album.is_empty() {
        row = row.child(text("·").font(theme::SMALL).color(t.text3).shrink());
    }
    if !tr.album.is_empty() {
        row = row.child(link(
            "mini-album-link",
            &tr.album,
            s.can_open_track_album(tr),
            false,
        ));
    }
    row
}

fn track_meta_block(s: &Lyra, t: Theme) -> El {
    let Some(tr) = s.now.as_ref() else {
        return col()
            .key("mini-meta")
            .w_full()
            .gap(2.0)
            .child(kit::label(
                tr!("player.not_playing"),
                theme::BODY_STRONG,
                t.text2,
            ))
            .child(kit::label_trunc(
                tr!("player.choose_song_long"),
                theme::SMALL,
                t.text3,
            ));
    };
    col()
        .key("mini-meta")
        .w_full()
        .min_w(0.0)
        .gap(2.0)
        .child(automix::handover(
            s,
            kit::title_with_explicit_marquee(
                s,
                MarqueeSlot::MiniSquare,
                &tr.title,
                theme::BODY_STRONG,
                t.text,
                5.0,
                tr.explicit,
                false,
                t,
            ),
        ))
        .child(automix::subtitle(
            s,
            credit_links(s, tr, t),
            theme::SMALL,
            t.text2,
        ))
}

fn mini_scrubber(s: &Lyra, t: Theme) -> El {
    let dur = s.progress.duration_ms();
    let el_live = s.progress.elapsed.get();
    let rem_live = s.progress.remaining.get();
    let elapsed = clock_sample(&el_live, dur, false);
    let remaining = clock_sample(&rem_live, dur, true);
    let track = scrubber_track(
        s,
        "mini-progress",
        "mini-track",
        "mini-bar-fill",
        12.0,
        3.0,
        t.track,
        t.badge_border,
        t.accent,
    )
    .grow(1.0);
    row()
        .key("mini-scrubber")
        .on_wheel(Surface::Seek.wheel())
        .w_full()
        .h(14.0)
        .gap(6.0)
        .center_y()
        .child(clock_label(
            "mini-elapsed",
            &elapsed,
            &s.progress.elapsed,
            t.text3,
        ))
        .child(track)
        .child(clock_label(
            "mini-remaining",
            &remaining,
            &s.progress.remaining,
            t.text3,
        ))
}

fn mini_drawer_inner(s: &Lyra, w: f32, t: Theme) -> El {
    let (fade_in, fade_out) = theme::page_fade();
    let (title, body) = drawer_body(s, s.mini.panel, w, 16.0, t);
    let head = row()
        .key("mini-drawer-head")
        .h(38.0)
        .w_full()
        .pl(14.0)
        .pr(8.0)
        .center_y()
        .border_sides([0.0, 0.0, t.hair, 0.0], t.sep_subtle)
        .mount_whole()
        .child(
            el().key("mini-drawer-title-slot")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .h_full()
                .clip_soft(0.0)
                .child(
                    pin_fill(row().key(format!("mini-drawer-title-{:?}", s.mini.panel)))
                        .center_y()
                        .transition(panel_switch_transition(
                            s.mini.panel,
                            PANEL_TITLE_SLIDE,
                            t.reduced_motion,
                        ))
                        .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                        .transition_opacity_motion(fade_in, fade_out)
                        .child(kit::label_trunc(title, theme::BODY_STRONG, t.text)),
                ),
        )
        .child_opt((s.mini.panel == Panel::Lyrics).then(|| {
            lyrics_options::button("mini-lyrics-options", s, t.text2, t.accent_text, t)
                .transition(panel_action_transition(t.reduced_motion))
                .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                .transition_opacity_motion(fade_in, fade_out)
        }))
        .child(
            icon_btn(
                "mini-close-drawer",
                &icons::CLOSE,
                12.5,
                t.text2,
                tr!("action.close"),
                t,
            )
            .size(24.0, 24.0)
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.toggle_mini_panel(Panel::None, tx)),
        );
    let content = el()
        .key("mini-drawer-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .clip_soft(0.0)
        .mount_whole()
        .child(
            pin_fill(col().key(format!("mini-drawer-{:?}", s.mini.panel)))
                .min_h(0.0)
                .transition(panel_switch_transition(
                    s.mini.panel,
                    PANEL_SWITCH_SLIDE,
                    t.reduced_motion,
                ))
                .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                .transition_opacity_motion(fade_in, fade_out)
                .child(body),
        );
    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(head)
        .child(content)
}

#[cfg(test)]
mod tests {
    use super::{
        MiniState, MiniStyle, SQUARE_DRAWER_SIZE, SQUARE_SIZE, STRIP_DRAWER_SIZE, STRIP_SIZE,
    };
    use crate::app::Panel;

    #[test]
    fn target_size_matches_style_and_drawer_state() {
        let mut st = MiniState::default();
        assert_eq!(st.target_size(), SQUARE_SIZE);
        st.panel = Panel::Lyrics;
        assert_eq!(st.target_size(), SQUARE_DRAWER_SIZE);
        st.style = MiniStyle::Strip;
        assert_eq!(st.target_size(), STRIP_DRAWER_SIZE);
        st.panel = Panel::None;
        assert_eq!(st.target_size(), STRIP_SIZE);
    }

    #[test]
    fn mini_artist_and_album_links_navigate_including_multi_artist_and_missing_ids() {
        use crate::app::{Lyra, Page, Saved};
        use crate::backend::Backend;
        use lyra_core::Track;
        use rune::{Env, Runtime};

        let track = Track {
            id: "170000000000".into(),
            title: "Signal".into(),
            artist: "Neon Tides & Polaris".into(),
            album: "Midnight Arcade".into(),
            artist_id: None,
            album_id: None,
            duration_ms: 180_000,
            ..Default::default()
        };
        let make = |style: MiniStyle| {
            let mut app = Lyra::new(
                Backend::mock(),
                Saved {
                    miniplayer: true,
                    miniplayer_style: style,
                    ..Saved::default()
                },
            );
            app.sync = true;
            app.now = Some(track.clone());
            app
        };

        for (style, size) in [
            (MiniStyle::Square, SQUARE_SIZE),
            (MiniStyle::Strip, STRIP_SIZE),
        ] {
            let mut rt = Runtime::new(make(style), crate::ui::view, size, Env::default());
            rt.frame(0.0);
            rt.frame(0.1);
            let artist = rt
                .elements()
                .into_iter()
                .find(|e| !e.exiting && e.key.as_deref() == Some("mini-artist-link"))
                .unwrap_or_else(|| panic!("{style:?}: missing mini-artist-link"));
            assert_eq!(artist.role, "link");
            assert_eq!(artist.label.as_deref(), Some("Neon Tides & Polaris"));
            assert!(
                rt.find("mini-album-link").is_some(),
                "{style:?}: album link missing"
            );
            rt.click("mini-artist-link");
            rt.frame(0.1);
            assert!(!rt.state.mini.active, "{style:?}: link leaves MiniPlayer");
            assert_eq!(rt.state.page, Page::Artist("artist-0".into()));
            assert_eq!(
                rt.state.now.as_ref().and_then(|t| t.artist_id.as_deref()),
                Some("artist-0"),
                "missing catalog artist id resolves on click"
            );

            let mut rt = Runtime::new(make(style), crate::ui::view, size, Env::default());
            rt.frame(0.0);
            rt.frame(0.1);
            rt.click("mini-album-link");
            rt.frame(0.1);
            assert!(
                !rt.state.mini.active,
                "{style:?}: album link leaves MiniPlayer"
            );
            assert_eq!(rt.state.page, Page::Album("album-0".into()));
            assert_eq!(
                rt.state.now.as_ref().and_then(|t| t.album_id.as_deref()),
                Some("album-0"),
                "missing catalog album id resolves on click"
            );
        }

        // Non-catalog uploads without IDs stay plain text, not dead links.
        let mut app = make(MiniStyle::Square);
        app.now.as_mut().unwrap().id = "i.upload".into();
        let mut rt = Runtime::new(app, crate::ui::view, SQUARE_SIZE, Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        assert!(rt.find("mini-artist-link").is_none());
        assert!(rt.find("mini-album-link").is_none());
    }

    #[test]
    fn square_controls_fit_and_the_top_bar_shows_for_the_keyboard() {
        use crate::app::{Lyra, Saved};
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        for (panel, (w, h)) in [
            (Panel::None, SQUARE_SIZE),
            (Panel::None, MiniStyle::Square.min_size()),
            (Panel::None, (900.0, 700.0)),
            (Panel::Lyrics, SQUARE_DRAWER_SIZE),
            (Panel::Queue, SQUARE_DRAWER_SIZE),
        ] {
            let mut s = Lyra::new(Backend::mock(), Saved::default());
            s.sync = true;
            s.boot();
            s.play_album("album-0", crate::queue::Start::Play);
            s.mini.active = true;
            s.mini.panel = panel;
            let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
            let settle = |rt: &mut Runtime<Lyra>| {
                for _ in 0..60 {
                    rt.frame(1.0 / 60.0);
                }
            };
            settle(&mut rt);
            let bar = rt.presented("mini-top-bar").unwrap();
            assert_eq!(bar.1 > 0.99, panel != Panel::None);
            let rect = |rt: &Runtime<Lyra>, key: &str| rt.presented(key).expect(key).0;
            let song = rect(&rt, "mini-song");
            for key in [
                "mini-play-pause",
                "mini-progress",
                "mini-shuffle",
                "mini-repeat",
            ] {
                let [x, y, bw, bh] = rect(&rt, key);
                assert!(
                    x >= 0.0 && x + bw <= w && y > song[1] && y + bh <= h,
                    "{key}"
                );
            }
            assert!(
                song[1] >= bar.0[1] + bar.0[3],
                "the song is clear of the top bar"
            );
            if panel == Panel::Queue {
                let [_, y, _, qh] = rect(&rt, "drawer-scroll");
                assert!(qh > 300.0 && y + qh <= song[1], "the queue fills the panel");
            }
            let (left, right) = (rect(&rt, "mini-utility"), rect(&rt, "mini-top-actions"));
            assert!(left[0] + left[2] <= right[0]);
            // Focus from the keyboard shows a bar that is waiting for the pointer.
            rt.key(rune::KeyEvent {
                key: rune::Key::Tab,
                mods: rune::Mods::default(),
            });
            settle(&mut rt);
            assert!(rt.presented("mini-top-bar").unwrap().1 > 0.99);
        }
    }

    #[test]
    fn strip_mode_docks_scrubber_directly_under_bar_on_tall_tiled_windows() {
        use crate::app::{Lyra, Saved};
        use crate::backend::Backend;
        use lyra_core::Track;
        use rune::{Env, Runtime};

        let make_app = || {
            let mut s = Lyra::new(Backend::mock(), Saved::default());
            s.sync = true;
            s.mini.active = true;
            s.mini.style = MiniStyle::Strip;
            s.mini.panel = Panel::None;
            s.now = Some(Track {
                id: "t1".into(),
                title: "Midnight City".into(),
                artist: "M83".into(),
                album: "Hurry Up, We're Dreaming".into(),
                ..Default::default()
            });
            s
        };

        // Tall tiling WM window (540x600): compact strip card is centered and scrubber sits
        // directly beneath the bar (<= 84px from bar top), NOT 500px lower at window bottom.
        let mut tall = Runtime::new(make_app(), crate::ui::view, (540.0, 600.0), Env::default());
        tall.frame(0.0);
        tall.frame(0.2);
        let stage = tall.presented("mini-strip-stage").expect("strip stage").0;
        let row_r = tall.presented("mini-strip-row").expect("strip row").0;
        let scrub = tall
            .presented("mini-strip-progress")
            .expect("strip scrubber")
            .0;
        assert!(
            stage[3] <= 84.0,
            "tiled strip card height should stay compact, got {stage:?}"
        );
        let span = (scrub[1] + scrub[3]) - row_r[1];
        assert!(
            (72.0..=84.0).contains(&span),
            "scrubber must dock directly beneath strip bar (span={span:.1}, row={row_r:?}, scrub={scrub:?})"
        );
        assert!(
            stage[1] > 200.0 && stage[1] + stage[3] < 400.0,
            "tiled strip card should center vertically in 600px window: {stage:?}"
        );

        // Normal floating strip window (540x76): fills edge-to-edge cleanly.
        let mut float = Runtime::new(make_app(), crate::ui::view, (540.0, 76.0), Env::default());
        float.frame(0.0);
        float.frame(0.2);
        let float_stage = float.presented("mini-strip-stage").unwrap().0;
        let float_scrub = float.presented("mini-strip-progress").unwrap().0;
        assert!((float_stage[0]).abs() < 0.5 && (float_stage[2] - 540.0).abs() < 0.5);
        assert!((float_stage[3] - 76.0).abs() < 0.5);
        assert!(((float_scrub[1] + float_scrub[3]) - 76.0).abs() < 0.5);
    }

    #[test]
    fn square_panel_switching_slides_pill_and_panels_and_honors_reduce_motion() {
        use crate::app::{Lyra, Saved};
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let make = |panel: Panel, reduced: bool| {
            let mut s = Lyra::new(Backend::mock(), Saved::default());
            s.sync = true;
            s.boot();
            s.reduce_motion = reduced;
            s.play_album("album-0", crate::queue::Start::Play);
            s.mini.active = true;
            s.mini.style = MiniStyle::Square;
            s.mini.panel = panel;
            let mut rt = Runtime::new(s, crate::ui::view, SQUARE_DRAWER_SIZE, Env::default());
            rt.frame(0.0);
            rt
        };
        let settle = |rt: &mut Runtime<Lyra>| {
            for _ in 0..45 {
                rt.frame(0.02);
            }
        };
        let active = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                .unwrap_or_else(|| panic!("missing active {key}"))
        };
        let leaving = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key) && e.exiting)
                .unwrap_or_else(|| panic!("missing exiting {key}"))
        };

        // Entry from None: panel host glides up cleanly while initial panel mounts whole inside it.
        let mut rt = make(Panel::None, false);
        rt.update(|s, tx| {
            tx.animated();
            s.toggle_mini_panel(Panel::Lyrics, tx);
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let entering_host = active(&rt, "mini-panel-host");
        let initial_panel = active(&rt, "mini-panel-Lyrics");
        assert!(
            (initial_panel.rect[0] - 18.0).abs() < 0.5,
            "initial square panel mounts whole without sideways drift: {:?}",
            initial_panel.rect
        );
        settle(&mut rt);

        let settled_host = active(&rt, "mini-panel-host").rect;
        let lyrics_btn = active(&rt, "mini-lyrics").rect;
        let queue_btn = active(&rt, "mini-queue").rect;
        assert!(entering_host.rect[1] > settled_host[1] + 1.0);

        // Lyrics -> Queue: selection pill slides right while Lyrics leaves left and Queue enters from right.
        rt.click("mini-queue");
        rt.frame(0.0);
        rt.frame(0.04);
        let pill = rt.presented("mini-queue/pill").expect("sliding pill").0;
        assert!(
            lyrics_btn[0] < pill[0] && pill[0] < queue_btn[0],
            "pill glides between buttons: {pill:?}"
        );
        assert!((active(&rt, "mini-lyrics").rect[0] - lyrics_btn[0]).abs() < 0.5);
        assert!((active(&rt, "mini-queue").rect[0] - queue_btn[0]).abs() < 0.5);
        assert!((active(&rt, "mini-panel-host").rect[1] - settled_host[1]).abs() < 0.5);
        let leaving_lyrics = leaving(&rt, "mini-panel-Lyrics");
        let entering_queue = active(&rt, "mini-panel-Queue");
        assert!(leaving_lyrics.rect[0] < 18.0 - 1.0);
        assert!(entering_queue.rect[0] > settled_host[0] + 1.0);
        settle(&mut rt);

        // Queue -> Lyrics: Queue leaves right and Lyrics enters from left.
        rt.click("mini-lyrics");
        rt.frame(0.0);
        rt.frame(0.04);
        let leaving_queue = leaving(&rt, "mini-panel-Queue");
        let entering_lyrics = active(&rt, "mini-panel-Lyrics");
        assert!(leaving_queue.rect[0] > settled_host[0] + 1.0);
        assert!(entering_lyrics.rect[0] < 18.0 - 1.0);
        settle(&mut rt);

        // Closing exits the host smoothly downward and restores full-bleed cover.
        rt.click("mini-lyrics");
        rt.frame(0.0);
        rt.frame(0.04);
        let exiting_host = leaving(&rt, "mini-panel-host");
        assert!(exiting_host.rect[1] > settled_host[1] + 1.0);
        settle(&mut rt);
        assert!(rt.find("mini-art").is_some());

        // Reduce Motion: pill lands directly and panel content dissolves in place.
        let mut rm = make(Panel::Lyrics, true);
        settle(&mut rm);
        let rm_queue = active(&rm, "mini-queue").rect;
        rm.click("mini-queue");
        rm.frame(0.0);
        rm.frame(0.04);
        let rm_pill = rm.presented("mini-queue/pill").expect("reduced pill").0;
        assert!((rm_pill[0] - rm_queue[0]).abs() < 0.5);
        assert!((leaving(&rm, "mini-panel-Lyrics").rect[0] - 18.0).abs() < 0.5);
        assert!((active(&rm, "mini-panel-Queue").rect[0] - 0.0).abs() < 0.5);
    }

    #[test]
    fn strip_drawer_opens_switches_directionally_and_exits_cleanly() {
        use crate::app::{Lyra, Saved};
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        s.play_album("album-0", crate::queue::Start::Play);
        s.mini.active = true;
        s.mini.style = MiniStyle::Strip;
        s.mini.panel = Panel::None;
        let mut rt = Runtime::new(s, crate::ui::view, STRIP_DRAWER_SIZE, Env::default());
        rt.frame(0.0);

        let settle = |rt: &mut Runtime<Lyra>| {
            for _ in 0..45 {
                rt.frame(0.02);
            }
        };
        let active = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                .unwrap_or_else(|| panic!("missing active {key}"))
        };
        let leaving = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key) && e.exiting)
                .unwrap_or_else(|| panic!("missing exiting {key}"))
        };

        // Open Lyrics drawer: glides up from below without overlapping the strip stage, and its
        // initial body mounts whole.
        rt.click("mini-lyrics");
        rt.frame(0.0);
        rt.frame(0.04);
        let stage = active(&rt, "mini-strip-stage").rect;
        let entering_drawer = active(&rt, "mini-drawer").rect;
        let initial_body = active(&rt, "mini-drawer-Lyrics").rect;
        assert!(
            entering_drawer[1] >= stage[1] + stage[3] - 0.5,
            "drawer must stay below strip stage while entering: {entering_drawer:?} vs {stage:?}"
        );
        assert!((initial_body[0] - entering_drawer[0]).abs() < 0.5);
        settle(&mut rt);

        let settled_drawer = active(&rt, "mini-drawer").rect;
        let settled_body = active(&rt, "mini-drawer-body").rect;
        let lyrics_btn = active(&rt, "mini-lyrics").rect;
        let queue_btn = active(&rt, "mini-queue").rect;
        assert!(entering_drawer[1] > settled_drawer[1] + 1.0);

        // Switch Lyrics -> Queue: pill glides right, Lyrics exits left, Queue enters from right,
        // and the close button keeps focus across the switch.
        rt.update(|_, tx| tx.focus("mini-close-drawer", true));
        rt.frame(0.0);
        rt.update(|s, tx| {
            tx.animated();
            s.toggle_mini_panel(Panel::Queue, tx);
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let pill = rt.presented("mini-queue/pill").expect("strip pill").0;
        assert!(
            lyrics_btn[0] < pill[0] && pill[0] < queue_btn[0],
            "strip pill glides between buttons: {pill:?}"
        );
        assert!((active(&rt, "mini-drawer").rect[1] - settled_drawer[1]).abs() < 0.5);
        let leaving_lyrics = leaving(&rt, "mini-drawer-Lyrics");
        let entering_queue = active(&rt, "mini-drawer-Queue");
        assert!(leaving_lyrics.rect[0] < settled_body[0] - 1.0);
        assert!(entering_queue.rect[0] > settled_body[0] + 1.0);
        assert!(active(&rt, "mini-close-drawer").focused);
        settle(&mut rt);

        // Close drawer: glides smoothly downward without crossing the strip and unmounts cleanly.
        rt.click("mini-close-drawer");
        rt.frame(0.0);
        rt.frame(0.04);
        let exiting_drawer = leaving(&rt, "mini-drawer");
        assert!(exiting_drawer.rect[1] > settled_drawer[1] + 1.0);
        settle(&mut rt);
        assert!(
            rt.elements()
                .iter()
                .all(|e| e.key.as_deref() != Some("mini-drawer"))
        );
    }
}
