//! The player chrome: a Liquid Glass capsule floating along the bottom of the content, a glass
//! inspector for lyrics and the queue, and full-screen Now Playing with an artwork-driven blur.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::f32::consts::PI;
use std::hash::{Hash, Hasher};

use lyra_core::{StreamQuality, Track};
use rune::{
    AnimExt, Beat, Color, Cursor, Curve, Easing, El, Icon, LoopSpec, Phase, Sequence, Shadow,
    SurfaceFit, Transition, col, el, memo, row, text,
};

use crate::app::gestures::Surface;
use crate::app::{FullscreenLayout, LibTab, Lyra, Page, Panel, PlaybarStyle};
use crate::icons;
use crate::queue::Repeat;
use crate::theme::{self, Theme};
use crate::ui::automix;
use crate::ui::kit::{
    self, ChildOpt, Tint, artwork, button_box, flex_col, glass, ic, icon_btn, pin_fill,
};
use crate::ui::lyrics_options;
use crate::ui::marquee::Slot as MarqueeSlot;
use crate::ui::menu::{self, MenuTarget};
use crate::ui::{BAR_H, INSET, PANEL_R, TOP};

const NP_ART: &str = "np-art";
/// Shared label for live stream radio stations across all player chrome surfaces.
const LIVE_STATION_LABEL: rune_i18n::Key = msg!("label.live_unsupported");

/// Outer corner radius of the bottom playback bar, matching the sidebar and inspector (`PANEL_R`).
const BAR_R: f32 = PANEL_R;
/// Uniform frame inset around the playback bar artwork on top, bottom, and left edges (`8pt`).
const BAR_ART_INSET: f32 = 8.0;
/// Concentric corner radius (`BAR_R - BAR_ART_INSET = 10pt`) so top, bottom, left, and diagonal
/// corner clearances are uniformly `8pt` with zero corner pinch.
const BAR_ART_R: f32 = BAR_R - BAR_ART_INSET;
/// Square album/song artwork size in the playback bar (`60 - 16 = 44pt`).
const BAR_ART_SIDE: f32 = BAR_H - 2.0 * BAR_ART_INSET;
/// Floating Apple-style Liquid Glass playback capsule dimensions (`56pt` pill matching
/// Apple Music's web player proportions).
const TAHOE_BAR_H: f32 = 56.0;
const TAHOE_BAR_R: f32 = TAHOE_BAR_H / 2.0;
const TAHOE_MAX_W: f32 = 680.0;
const TAHOE_ART_SIDE: f32 = 34.0;
const TAHOE_ART_R: f32 = 6.0;
/// Center the rail in the gap between the bottom of the cover and the capsule rim.
const TAHOE_ART_TOP: f32 = 9.0;
const TAHOE_RAIL_H: f32 = TAHOE_BAR_H - TAHOE_ART_TOP - TAHOE_ART_SIDE;
const TAHOE_RAIL_OVERHANG: f32 = 5.0;
/// Minimum Apple-style play bar width that keeps the lyrics, queue and volume buttons visible.
pub const MACOS_BAR_MIN_W: f32 = 380.0;
/// Minimum Apple-style play bar width that shows the audio quality mark.
pub const MACOS_QUALITY_MIN_W: f32 = 550.0;

static HEART_OUTLINE: Icon = Icon {
    name: "heart-outline",
    view: 24.0,
    body: concat!(
        r#"<path d="M12 7.2C11.1 5.4 9.7 4.5 8.2 4.5C5.6 4.5 3.8 6.4 3.8 9.1C3.8 13.7 8.4 16.9 12 19.8C15.6 16.9 20.2 13.7 20.2 9.1C20.2 6.4 18.4 4.5 15.8 4.5C14.3 4.5 12.9 5.4 12 7.2Z""#,
        r#" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#
    ),
};

static HEART_FILLED: Icon = Icon {
    name: "heart-filled",
    view: 24.0,
    body: r#"<path d="M12 6.9C11.0 5.0 9.6 4.1 8.0 4.1C5.2 4.1 3.3 6.1 3.3 9.0C3.3 13.9 8.2 17.2 12 20.2C15.8 17.2 20.7 13.9 20.7 9.0C20.7 6.1 18.8 4.1 16.0 4.1C14.4 4.1 13.0 5.0 12 6.9Z" fill="currentColor"/>"#,
};

// ── Shared playback building blocks (used by bar, fullscreen, and miniplayer) ─

/// Morphing play/pause glyph without any glowing orb.
pub(super) fn play_glyph(playing: bool, size: f32, color: Color) -> El {
    let glyph = if playing { &icons::PAUSE } else { &icons::PLAY };
    el().key(if playing { "g-pause" } else { "g-play" })
        .center()
        .transition(Transition::scale(0.55).combined(Transition::opacity()))
        .transition_motion(theme::SNAP, rune::Spring::new(0.14, 0.0))
        .offset(if playing { 0.0 } else { size * 0.04 }, 0.0)
        .child(ic(glyph, size, color))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn play_pause_btn(
    key: &str,
    playing: bool,
    w: f32,
    h: f32,
    radius: f32,
    glyph_size: f32,
    ink: Color,
    hover: Color,
    press: Color,
) -> El {
    button_box(
        key,
        w,
        h,
        radius,
        if playing {
            tr!("action.pause")
        } else {
            tr!("action.play")
        },
    )
    .hover(hover)
    .press(press)
    .press_scale(0.9)
    .motion(theme::SNAP)
    .on_press(|s: &mut Lyra| s.toggle_play())
    .child(play_glyph(playing, glyph_size, ink))
}

pub(super) fn scrub_drag(s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx, dur: f64) {
    let f = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
    match d.phase {
        Phase::Down => s.progress.preview(f),
        Phase::Move => {
            s.progress.preview(f);
            tx.live_only();
        }
        Phase::Up => {
            s.progress.scrub = None;
            if d.cancelled() {
                s.progress.cancel_preview(s.clock);
            } else {
                s.seek_ms(f as f64 * dur);
            }
        }
    }
}

pub(super) fn seek_slider(s: &Lyra, slider: El) -> El {
    slider
        .role("slider")
        .label(tr!("label.song_position"))
        .range_value(0.0, 0.0, 1.0)
        .live_range_value(s.progress.bar())
        .focusable(true)
        .on_step(|s: &mut Lyra, delta: i32, _tx: &mut rune::Tx| {
            s.seek_by(f64::from(delta) * 5_000.0);
        })
        .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut rune::Tx| {
            let target = if max { s.progress.duration_ms() } else { 0.0 };
            s.seek_ms(target);
        })
}

/// Interactive scrubber rail shared by the main player bar, full-screen Now Playing and MiniPlayer.
#[allow(clippy::too_many_arguments)]
pub(super) fn scrubber_track(
    s: &Lyra,
    slider_key: &str,
    track_key: &str,
    fill_key: &str,
    hit_h: f32,
    rail_h: f32,
    rail_fill: Color,
    rail_hover: Color,
    active_fill: Color,
) -> El {
    let r = rail_h / 2.0;
    let fill = el()
        .key(fill_key)
        .w_full()
        .h_full()
        .radius(r)
        .origin(0.0, 0.5)
        .fill(active_fill)
        .live_w_frac(s.progress.bar());
    let dur = s.progress.duration_ms();
    seek_slider(s, el().key(slider_key).h(hit_h).center_y().hover_group())
        .on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
            scrub_drag(s, d, tx, dur);
        })
        .child(
            el().key(track_key)
                .w_full()
                .h(rail_h)
                .radius(r)
                .fill(rail_fill)
                .group_fill(rail_hover)
                .motion(theme::SNAP)
                .child(fill),
        )
}

/// Widest label the clock can show for this track. Live text does not relayout, so the
/// box has to fit `h:mm:ss` up front. Tabular figures keep the width steady as digits change.
pub(super) fn clock_sample<'a>(
    current: &'a str,
    duration_ms: f64,
    remaining: bool,
) -> Cow<'a, str> {
    let cap: Cow<'static, str> = if duration_ms <= 0.0 {
        Cow::Borrowed(if remaining { "-:--" } else { "00:00:00" })
    } else if remaining {
        Cow::Owned(format!("-{}", theme::fmt_time(duration_ms as u64)))
    } else {
        Cow::Owned(theme::fmt_time(duration_ms as u64))
    };
    if current.len() >= cap.len() {
        Cow::Borrowed(current)
    } else {
        cap
    }
}

pub(super) fn clock_label(key: &str, sample: &str, live: &rune::LiveText, color: Color) -> El {
    text(sample)
        .key(key)
        .font(theme::NUM_TINY)
        .color(color)
        .live_text(live)
}

/// Scrollable drawer content for Lyrics or Playing Next (shared with MiniPlayer).
pub(super) fn drawer_body(
    s: &Lyra,
    panel: Panel,
    w: f32,
    fade: f32,
    t: Theme,
) -> (&'static str, El) {
    let (title, body) = match panel {
        Panel::Lyrics => (
            tr!("label.lyrics"),
            super::lyrics::drawer(s, (w - 2.0 * super::lyrics::DRAWER_PAD_X).max(120.0), t),
        ),
        _ => (
            tr!("label.playing_next"),
            playing_next_list(s, (w - 24.0).max(160.0), t, false),
        ),
    };
    let mut scroll = kit::scroll_col("drawer-scroll", fade);
    if panel == Panel::Lyrics {
        let hand = s.lyric_hand.clone();
        scroll = scroll
            .on_scroll_offset(move |pos| {
                crate::ui::lyrics::note_scroll(&hand, pos);
            })
            .on_layout_tx(|app: &mut Lyra, rect, tx| {
                app.note_drawer_lyric_box(rect[2], rect[3], tx)
            });
    }
    (
        title,
        kit::pulled(scroll.child(body), s, Surface::Inspector, 32.0, t),
    )
}

// ── Player capsule ───────────────────────────────────────────────────────────

/// Whether the page under the capsule is mostly artwork, where glass is hardest to read.
fn busy_page(s: &Lyra) -> bool {
    matches!(
        s.page,
        Page::Home
            | Page::Browse
            | Page::Radio
            | Page::Genre(_)
            | Page::Search
            | Page::Artist(_)
            | Page::Library(
                LibTab::Recent
                    | LibTab::Artists
                    | LibTab::Albums
                    | LibTab::MadeForYou
                    | LibTab::Playlists
            )
    )
}

/// Subtle bottom-edge fade covering the floating gap beneath the play bar so scrolled page
/// slivers never peek beneath the capsule while preserving Liquid Glass blur across the bar
/// itself. Stops at `lead` and `trail` so full-height side columns keep an untinted backdrop.
pub fn floating_bottom_mask(lead: f32, trail: f32, t: Theme) -> El {
    el().key("player-bottom-mask")
        .pin(Some(lead), None, Some(trail), Some(0.0))
        .h(INSET + 16.0)
        .linear_gradient(0.0, [(0.0, t.bg), (0.45, t.bg), (1.0, t.bg.alpha(0.0))])
        .a11y_hidden()
}

/// Bottom clearance reserved for the active playback bar style (`inspector`, `toast`, etc.).
pub const fn bar_clear_bottom(style: PlaybarStyle) -> f32 {
    match style {
        PlaybarStyle::Floating => BAR_H + INSET * 2.0,
        PlaybarStyle::MacOs => TAHOE_BAR_H + INSET * 2.0,
    }
}

/// Bottom playback bar, dispatched between Lyra's full-width Liquid Glass capsule and the
/// centered floating macOS 26 Tahoe Apple Music Liquid Glass pill.
pub fn bar(s: &Lyra, lead: f32, trail: f32, width: f32, mut t: Theme) -> El {
    // The bar floats over page content, so it keeps its frosted backdrop through the flight.
    t.glass_plain = false;
    match s.playbar_style {
        PlaybarStyle::Floating => bar_floating(s, lead, width, t),
        PlaybarStyle::MacOs => bar_macos(s, lead, trail, width, t),
    }
}

/// Both styles use the same keyed parents. Animate their frames together so reversing
/// a switch retargets each control from its current position inside the moving capsule.
fn bar_slot(e: El) -> El {
    e.frame_motion(theme::GLIDE)
        .transition(Transition::opacity())
        .transition_motion(rune::Anim::INSTANT, theme::GLIDE_EXIT)
}

// Transport swaps sides with the title and the wider quality label crosses
// the panel buttons. Keep the slots interactive while their contents change.
fn style_slot(s: &Lyra, key: &'static str, style: PlaybarStyle, content: El, t: Theme) -> El {
    // Wait only for controls to cross. A bar that comes back has nothing to wait for.
    let switched = s.mounted_playbar_style.is_some_and(|last| last != style);
    let content = content
        .key(format!("{key}-{style:?}"))
        .transition(Transition::opacity())
        .on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
            s.mounted_playbar_style = Some(style);
            tx.live_only();
        });
    let content = if !switched {
        content.transition_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
    } else if t.reduced_motion {
        content.mount_whole()
    } else {
        // Delay the opacity alone: the controls take clicks while they are hidden.
        content.transition_opacity_motion(theme::quick_fade().0.delay(0.22), rune::Anim::INSTANT)
    };
    bar_slot(row().key(key).child(content))
}

/// Fade transition for controls present in only one playbar style or breakpoint.
fn bar_fade(e: El) -> El {
    e.transition(Transition::opacity())
        .transition_motion(theme::SNAP, theme::GLIDE_EXIT)
}

/// The floating player: artwork, title, artist and quick favourite on the left; primary transport
/// over a refined scrubber in the middle; precision audio readout, volume and panel controls on
/// the right.
fn bar_floating(s: &Lyra, lead: f32, width: f32, t: Theme) -> El {
    let compact = width < 1150.0;
    let show_favorite = width >= 680.0;
    let show_quality = width >= 720.0;
    let show_volume = width >= 610.0;
    let show_secondary = width >= 545.0;
    let show_panels = width >= 430.0;
    let show_more = width >= 760.0;
    let more_w = if show_more { 32.0 } else { 0.0 };
    let transport_w = if !show_secondary {
        (width - 290.0 - more_w).clamp(136.0, 200.0)
    } else if !show_volume {
        (width - 355.0 - more_w).clamp(188.0, 240.0)
    } else {
        (width - 535.0 - more_w).clamp(196.0, 340.0)
    };
    let live_stream = s
        .queue
        .station()
        .is_some_and(|session| session.station.is_stream());

    let centre = bar_slot(
        col()
            .key("bar-centre")
            .w(transport_w)
            .shrink()
            .pt(1.0)
            .gap(3.0)
            .items_center()
            .opacity(if s.now.is_some() || live_stream {
                1.0
            } else {
                0.4
            })
            .child(bar_transport(s, show_secondary, compact, t))
            .child(if live_stream {
                el().key("bar-live")
                    .w_full()
                    .h(12.0)
                    .center()
                    .child(kit::label(tr!("label.live"), theme::NUM_TINY, t.text2))
                    .frame_motion(theme::GLIDE)
            } else {
                bar_scrubber(s, transport_w < 175.0, t)
            }),
    );

    let mut right = row()
        .key("bar-right")
        .gap(2.0)
        .center_y()
        .justify_end()
        .frame_motion(theme::GLIDE);
    if show_volume {
        right = right.w(0.0).grow(1.0).min_w(0.0);
        let vol_fill = if t.dark {
            Color::WHITE.alpha(0.78)
        } else {
            Color::BLACK.alpha(0.68)
        };
        let volume = bar_fade(volume_slider(
            s,
            if compact { 64.0 } else { 72.0 },
            t.text2,
            t.track,
            vol_fill,
            t.dark,
        ));
        let audio = bar_slot(
            if compact { col() } else { row() }
                .key("bar-audio")
                .center_y()
                .items_center()
                .gap(if compact { 2.0 } else { 10.0 })
                .child_opt(
                    show_quality
                        .then_some(s.quality.as_ref())
                        .flatten()
                        .map(|q| bar_quality_badge(s, q, compact, PlaybarStyle::Floating, t)),
                )
                .child(volume),
        );
        let mut output_btn = bar_fade(
            super::sound::output_button(s, t)
                .radius(14.0)
                .frame_motion(theme::GLIDE),
        );
        if s.output_picker_open {
            output_btn = output_btn
                .fill(t.accent.alpha(if t.dark { 0.18 } else { 0.11 }))
                .border(t.hair, t.accent.alpha(if t.dark { 0.32 } else { 0.22 }));
        }
        right = right
            .child(audio)
            .child(bar_fade(
                el().key("bar-sep-vol")
                    .px(if compact { 3.0 } else { 6.0 })
                    .center()
                    .child(kit::v_sep(16.0, t.sep, t)),
            ))
            .child(output_btn);
    }
    if show_panels {
        right = right
            .child(bar_panel_btn(s, Panel::Lyrics, t))
            .child(bar_panel_btn(s, Panel::Queue, t))
            .child_opt(show_more.then(|| {
                bar_fade(
                    menu::more_button(
                        "bar-more".into(),
                        tr!("player.options"),
                        28.0,
                        MenuTarget::Player,
                        t.text2,
                        t,
                    )
                    .frame_motion(theme::GLIDE),
                )
            }));
    }

    let bar_row = row()
        .key("player")
        .pin(Some(lead + INSET), None, Some(INSET), Some(INSET))
        .h(BAR_H)
        .pl(BAR_ART_INSET)
        .pr(12.0)
        .gap(if compact { 8.0 } else { 18.0 })
        .center_y()
        .clip_rounded(BAR_R)
        .motion(theme::GLIDE)
        .child(kit::pulled(
            bar_now(s, show_favorite, t),
            s,
            Surface::Player,
            8.0,
            t,
        ))
        .child(centre)
        .child_opt((show_volume || show_panels).then_some(right))
        .child_opt((s.output_picker_open && !show_volume).then(|| {
            // Audio Output can also open from the app menu while the button is hidden.
            el().key("output-toggle")
                .pin(None, Some(0.0), Some(12.0), None)
                .size(1.0, 1.0)
                .inert()
                .a11y_hidden()
        }));
    let capsule = glass(bar_row, BAR_R, Tint::Bar, t);
    if busy_page(s) && !t.glass.solid {
        let boost = if t.dark { 0.07 } else { 0.06 };
        capsule.fill(t.glass.bar.alpha((t.glass.bar.a + boost).min(0.94)))
    } else {
        capsule
    }
}

/// Centred floating Apple Music web-player style Liquid Glass capsule: transport on the left,
/// artwork + title/favourite star + Artist · Album + subtle hover-reveal progress bar + boxless
/// quality mark + "..." in the centre, and lyrics, queue and volume/output button on the right,
/// with no divider lines.
fn bar_macos(s: &Lyra, lead: f32, trail: f32, width: f32, t: Theme) -> El {
    let pill_w = width.min(TAHOE_MAX_W);
    let side_margin = ((width - pill_w) * 0.5).max(0.0);
    let compact = pill_w < 640.0;
    // Drop-out order as the bar narrows: quality mark first, shuffle/repeat second,
    // right-side utility toggles third; song, transport and "..." (with Favourite) stay.
    let show_quality = pill_w >= MACOS_QUALITY_MIN_W;
    let show_secondary = pill_w >= 500.0;
    let show_panels = pill_w >= MACOS_BAR_MIN_W;
    let live_stream = s
        .queue
        .station()
        .is_some_and(|session| session.station.is_stream());

    let pad_l = if compact { 12.0 } else { 16.0 };
    let pad_r = if compact { 10.0 } else { 14.0 };
    let gap = if compact { 10.0 } else { 16.0 };
    let panel_gap = if compact { 2.0 } else { 4.0 };
    let buttons_w = if show_panels {
        3.0 * 28.0 + 2.0 * panel_gap + gap
    } else {
        0.0
    };
    let (transport, transport_w) = macos_transport(s, show_secondary, compact, t);
    let art_gap = if compact { 8.0 } else { 10.0 };
    let rail_left = transport_w + gap;
    // Without panel buttons the time sits inside the rail's slot. Keep it clear
    // of the curved rim even at the bottom of the clock text.
    let rail_right = if show_panels {
        pad_r + buttons_w - TAHOE_RAIL_OVERHANG
    } else {
        TAHOE_BAR_R - 5.0
    };
    // Keep the scrubber in the same keyed transport group as Floating.
    let scrub = s.now.as_ref().map(|_| {
        let e = if live_stream {
            row()
                .key("bar-live")
                .h(TAHOE_RAIL_H)
                .center_y()
                .child(kit::label(
                    tr!("label.live"),
                    theme::NUM_TINY,
                    readable_on_bar(t.accent_text, t),
                ))
        } else {
            macos_scrubber(s, !show_panels, t)
        };
        kit::pulled(e, s, Surface::Player, 10.0, t)
            .pin(Some(rail_left), None, None, Some(0.0))
            .w((pill_w - pad_l - rail_left - rail_right).max(0.0))
            .frame_motion(theme::GLIDE)
    });
    let left = bar_slot(
        row()
            .key("bar-centre")
            .h(TAHOE_BAR_H)
            .center_y()
            .opacity(if s.now.is_some() || live_stream {
                1.0
            } else {
                0.42
            })
            .child(transport)
            .child_opt(scrub),
    );
    let center = tahoe_now_playing(s, art_gap, t);
    let quality = s
        .quality
        .as_ref()
        .filter(|_| show_quality && s.now.is_some());
    let mut right = row()
        .key("bar-right")
        .center_y()
        .frame_motion(theme::GLIDE)
        .child_opt(quality.map(|q| {
            bar_slot(
                row()
                    .key("bar-audio")
                    .center_y()
                    .mr(4.0)
                    .child(bar_quality_badge(s, q, true, PlaybarStyle::MacOs, t)),
            )
        }))
        .child(player_options(t));
    if show_panels {
        right = right
            .child(bar_panel_btn(s, Panel::Lyrics, t).ml(gap))
            .child(bar_panel_btn(s, Panel::Queue, t).ml(panel_gap))
            .child(macos_volume_btn(s, t).ml(panel_gap));
    }

    // A narrow inspector ends above the bar. Keep both popovers to its left even
    // when quality is hidden. Full-height inspectors already shorten the bar.
    let reserved = if trail == 0.0 && s.panel != Panel::None {
        super::inspector_width(width + 2.0 * INSET, false) + INSET
    } else {
        0.0
    };
    let anchor = |key: &str, right: f32| {
        el().key(key)
            .pin(None, Some(0.0), Some(right.max(reserved)), None)
            .size(1.0, 1.0)
            .inert()
            .a11y_hidden()
    };

    let bar_row = row()
        .key("player")
        .pin(
            Some(lead + INSET + side_margin),
            None,
            Some(trail + INSET + side_margin),
            Some(INSET),
        )
        .h(TAHOE_BAR_H)
        .pl(pad_l)
        .pr(pad_r)
        .center_y()
        .clip_rounded(TAHOE_BAR_R)
        .motion(theme::GLIDE)
        .child(left.mr(gap))
        .child(kit::pulled(center, s, Surface::Player, 10.0, t))
        .child(right.ml(6.0))
        .child(anchor("bar-quality-anchor", rail_right))
        .child(anchor("bar-output-anchor", pad_r));

    let capsule = glass(bar_row, TAHOE_BAR_R, Tint::Bar, t).box_shadow(Shadow::core_animation(
        0.0,
        12.0,
        28.0,
        Color::BLACK.alpha(if t.dark { 0.40 } else { 0.16 }),
    ));
    if !t.glass.solid {
        // Tahoe Liquid Glass tint: luminous translucent frost that preserves legibility over
        // bright album covers and scrolling grids without washing out.
        let boost = if busy_page(s) {
            if t.dark { 0.08 } else { 0.07 }
        } else if t.dark {
            0.03
        } else {
            0.04
        };
        capsule.fill(t.glass.bar.alpha((t.glass.bar.a + boost).min(0.94)))
    } else {
        capsule
    }
}

fn macos_volume_btn(s: &Lyra, t: Theme) -> El {
    let bit_perfect = s.bit_perfect_enabled();
    let v = if bit_perfect { 1.0 } else { s.volume };
    let icon_ = if v <= 0.0 {
        &icons::BAR_VOLUME_MUTED
    } else if v < 0.5 {
        &icons::BAR_VOLUME_LOW
    } else {
        &icons::BAR_VOLUME
    };
    let ink = if s.output_picker_open {
        t.accent_text
    } else if bit_perfect {
        t.text2.alpha(kit::BYPASSED)
    } else {
        t.text
    };
    let mut btn = button_box(
        "output-toggle",
        28.0,
        28.0,
        14.0,
        tr!("player.volume_and_output"),
    )
    .on_wheel(Surface::Volume.wheel())
    .checked(s.output_picker_open)
    .hover(t.glass.hover)
    .press(t.press)
    .press_scale(0.93)
    .motion(theme::SNAP)
    .on_press(|s: &mut Lyra| s.toggle_output_picker())
    .child(
        // Inner key keeps the trackpad volume-swipe target (`vol-hit`) mounted on the bar
        // while the anchored popover owns its own slider keys.
        el().key("vol-hit")
            .w_full()
            .h_full()
            .center()
            .inert()
            .a11y_hidden()
            .child(ic(icon_, 21.0, ink)),
    );
    if s.output_picker_open {
        btn = btn
            .fill(t.accent.alpha(if t.dark { 0.18 } else { 0.11 }))
            .border(t.hair, t.accent.alpha(if t.dark { 0.32 } else { 0.22 }));
    }
    bar_fade(btn.frame_motion(theme::GLIDE))
}

fn macos_transport(s: &Lyra, show_secondary: bool, compact: bool, t: Theme) -> (El, f32) {
    let has_media = s.now.is_some();
    let playing = s.is_playing();
    let ink = if has_media { t.text } else { t.text3 };
    let in_station = s.queue.station().is_some();
    let repeat = s.repeat();
    let (rep_icon, rep_label) = repeat_meta(repeat);
    let side = if compact { 26.0 } else { 28.0 };
    // The double triangles are centred at y=11 in the shared 24-unit view box.
    // Place their ink on the same centre line as the primary glyph.
    let skip = |key: &str, glyph: &'static Icon, label: &str| {
        let size = if compact { 26.0 } else { 27.0 };
        button_box(key, side, 28.0, 14.0, label)
            .hover(t.glass.hover)
            .press(t.press)
            .press_scale(0.94)
            .motion(theme::SNAP)
            .frame_motion(theme::GLIDE)
            .child(ic(glyph, size, ink).offset(0.0, size / 24.0))
    };
    let play_btn = play_pause_btn(
        "play-pause",
        playing,
        34.0,
        32.0,
        16.0,
        29.0,
        ink,
        t.glass.hover,
        t.press,
    )
    .frame_motion(theme::GLIDE);
    let gap = if compact { 1.0 } else { 2.0 };
    let width = 34.0
        + 2.0 * (side + gap)
        + if show_secondary {
            2.0 * (26.0 + gap)
        } else {
            0.0
        };
    let transport = style_slot(
        s,
        "transport",
        PlaybarStyle::MacOs,
        row()
            .gap(gap)
            .h(34.0)
            .center_y()
            .child_opt(show_secondary.then(|| {
                bar_fade(
                    transport_toggle(
                        "shuffle",
                        &icons::SHUFFLE,
                        s.queue.shuffle(),
                        tr!("action.shuffle"),
                        t,
                    )
                    .size(26.0, 28.0)
                    .radius(13.0)
                    .disabled(in_station)
                    .opacity(if in_station { 0.4 } else { 1.0 })
                    .on_press(|s: &mut Lyra| s.toggle_shuffle())
                    .frame_motion(theme::GLIDE),
                )
            }))
            .child(
                skip("prev", &icons::PREV, tr!("action.previous"))
                    .on_press(|s: &mut Lyra| s.prev()),
            )
            .child(play_btn)
            .child(skip("next", &icons::NEXT, tr!("action.next")).on_press(|s: &mut Lyra| s.next()))
            .child_opt(show_secondary.then(|| {
                bar_fade(
                    transport_toggle("repeat", rep_icon, repeat != Repeat::Off, rep_label, t)
                        .size(26.0, 28.0)
                        .radius(13.0)
                        .disabled(in_station)
                        .opacity(if in_station { 0.4 } else { 1.0 })
                        .on_press(|s: &mut Lyra| s.cycle_repeat())
                        .frame_motion(theme::GLIDE),
                )
            })),
        t,
    );
    (transport, width)
}

fn player_options(t: Theme) -> El {
    bar_fade(
        menu::more_button(
            "bar-more".into(),
            tr!("player.options"),
            28.0,
            MenuTarget::Player,
            t.text,
            t,
        )
        .size(22.0, 22.0)
        .radius(11.0)
        .frame_motion(theme::GLIDE),
    )
}

/// Non-interactive accent star shown straight after the song title in the Apple-style play bar
/// when the current song is already a favourite.
fn macos_favorite_star(t: Theme) -> El {
    bar_fade(
        el().key("bar-favorite-star")
            .size(11.0, 11.0)
            .center()
            .role("img")
            .label(tr!("action.favourited"))
            .child(ic(&kit::FAVORITE_STAR, 10.5, t.accent)),
    )
}

/// During a style switch Drag::w is already the destination width. Use the rail
/// the user actually hit, including when it moves between pointer events.
fn bar_scrub_drag(mut d: rune::Drag, tx: &mut rune::Tx, duration: f64) {
    if d.phase == Phase::Move {
        tx.live_only();
    }
    tx.read_presented("np-progress", move |s: &mut Lyra, drawn, tx| {
        if let Some(([x, _, width, _], _)) = drawn {
            d.x = d.window_point()[0] - x;
            d.w = width;
        }
        scrub_drag(s, &mut d, tx, duration);
    });
}

/// Thin neutral progress line pinned along the bottom of the Apple-style now-playing block.
/// At rest no timestamps show; hovering, focusing with the keyboard or scrubbing thickens the
/// line and reveals elapsed and remaining time in place without moving the title or controls.
fn macos_scrubber(s: &Lyra, clock_in_slot: bool, t: Theme) -> El {
    let dur = s.progress.duration_ms();
    let el_live = s.progress.elapsed.get();
    let rem_live = s.progress.remaining.get();
    let elapsed = clock_sample(&el_live, dur, false);
    let remaining = clock_sample(&rem_live, dur, true);
    let scrubbing = s.progress.scrub.is_some();
    let reveal_rest = if scrubbing { 1.0 } else { 0.0 };
    let rail_rest = if t.dark {
        Color::WHITE.alpha(0.16)
    } else {
        Color::BLACK.alpha(0.14)
    };
    let rail_active = if t.dark {
        Color::WHITE.alpha(0.24)
    } else {
        Color::BLACK.alpha(0.22)
    };
    let fill_rest = t.text.alpha(if t.dark { 0.84 } else { 0.76 });
    let fill_active = t.text;
    let time_font = rune::tok::TextStyle::new(9.5, 520.0)
        .lh(10.0)
        .features("'tnum' 1");
    let time_ink = readable_on_bar(t.text2, t);

    let thin_rail = el()
        .key("bar-track")
        .w_full()
        .h(2.0)
        .radius(1.0)
        .fill(rail_rest)
        .group_opacity(if scrubbing { 0.0 } else { 1.0 }, 0.0)
        .group_focus_within("np-progress")
        .group_motion(theme::SNAP, theme::SNAP)
        .child(
            el().key("bar-fill")
                .w_full()
                .h_full()
                .radius(1.0)
                .origin(0.0, 0.5)
                .fill(fill_rest)
                .live_w_frac(s.progress.bar()),
        )
        .frame_motion(theme::GLIDE);
    let thick_rail = el()
        .key("bar-track-active")
        .w_full()
        .h(4.0)
        .radius(2.0)
        .fill(rail_active)
        .group_opacity(reveal_rest, 1.0)
        .group_focus_within("np-progress")
        .group_motion(theme::SNAP, theme::SNAP)
        .child(
            el().key("bar-fill-active")
                .w_full()
                .h_full()
                .radius(2.0)
                .origin(0.0, 0.5)
                .fill(fill_active)
                .live_w_frac(s.progress.bar()),
        );

    // Timestamps flank the line. The full drawn width remains the seek target,
    // including during a drag, and neither the artist nor the cover has to move.
    let clock = |key: &str, sample: &str, live: &rune::LiveText| {
        text(sample)
            .key(key)
            .font(time_font)
            .color(time_ink)
            .live_text(live)
            .a11y_hidden()
            .group_opacity(reveal_rest, 1.0)
            .group_focus_within("np-progress")
            .group_motion(theme::SNAP, theme::SNAP)
    };

    let remaining = clock("bar-remaining", &remaining, &s.progress.remaining);
    let slider = seek_slider(
        s,
        row()
            .key("np-progress")
            .grow(1.0)
            .min_w(0.0)
            .h(TAHOE_RAIL_H)
            .center_y(),
    )
    .cursor(Cursor::Pointer)
    .focus_ring_radius(4.0)
    .on_drag(move |_: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
        bar_scrub_drag(*d, tx, dur);
    })
    .child(
        clock("bar-elapsed", &elapsed, &s.progress.elapsed)
            .pin_frac(None, None, Some(1.0), None)
            .offset(-5.0, 0.0),
    )
    .child(thin_rail)
    .child(thick_rail.pin(Some(0.0), None, Some(0.0), None))
    .frame_motion(theme::GLIDE);

    let slot = row()
        .key("bar-scrub")
        .on_wheel(Surface::Seek.wheel())
        .w_full()
        .h(TAHOE_RAIL_H)
        .center_y();
    bar_slot(if clock_in_slot {
        slot.hover_group().gap(5.0).child(slider).child(remaining)
    } else {
        slot.child(
            slider.hover_group().child(
                remaining
                    .pin_frac(Some(1.0), None, None, None)
                    .offset(5.0, 0.0),
            ),
        )
    })
}

// The matched frame animates its own corners. A rim inside it would grow from a
// hairline to a thick outline when a fullscreen cover returns to the player.
fn bar_cover(s: &Lyra, side: f32, radius: f32, t: Theme) -> El {
    // Keep the play bar's spot while the full-screen cover is open, so the matched flight
    // has no source node and the shell can stay drawn under the opening wash.
    if s.fullscreen {
        return el().key("bar-cover-gap").size(side, side);
    }
    automix::cover(s, side, side, 0.0, false, "player-bar", t)
        .key("bar-cover")
        .radius(radius)
        .clip_rounded(radius)
        .matched(NP_ART)
        .matched_motion(fs_cover_flight(s))
}

fn tahoe_now_playing(s: &Lyra, art_gap: f32, t: Theme) -> El {
    let shell = row()
        .key("bar-now")
        .w(0.0)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(TAHOE_BAR_H)
        .gap(art_gap)
        .center_y()
        .frame_motion(theme::GLIDE);

    let Some(tr) = s.now.as_ref() else {
        if let Some(session) = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
        {
            return shell.child(station_hold(s, &session.station, TAHOE_ART_SIDE, t));
        }
        return shell.justify_center().child(
            row()
                .key("macos-lcd-idle")
                .gap(8.0)
                .center_y()
                .child(
                    el().key("bar-idle-art")
                        .size(28.0, 28.0)
                        .radius(7.0)
                        .continuous_corners()
                        .center()
                        .fill(t.control)
                        .border(t.hair, t.art_border)
                        .child(ic(&icons::NOTE, 14.0, t.text3)),
                )
                .child(
                    kit::label(tr!("player.not_playing_title"), theme::SMALL, t.text3)
                        .key("bar-idle-label"),
                ),
        );
    };

    // Same path (`player/bar-now/np-art-btn`) as `bar_floating` so the cover glides in lockstep
    // with the capsule on style switches while preserving `NP_ART` flights to/from fullscreen.
    let art = el()
        .key("np-art-btn")
        .size(TAHOE_ART_SIDE, TAHOE_ART_SIDE)
        .radius(TAHOE_ART_R)
        .continuous_corners()
        .shadow(1.5, 5.0, t.shadow_soft)
        .frame_motion(theme::GLIDE)
        .hover_group()
        .role("button")
        .label(tr!("player.open_now_playing"))
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(bar_cover(s, TAHOE_ART_SIDE, TAHOE_ART_R, t))
        .child(kit::artwork_border(TAHOE_ART_R, t))
        .child(
            pin_fill(el())
                .radius(TAHOE_ART_R)
                .continuous_corners()
                .center()
                .fill(Color::BLACK.alpha(0.42))
                .group_opacity(0.0, 1.0)
                .child(ic(&icons::EXPAND, 13.0, Color::WHITE)),
        );

    let is_fav = s.is_favorite(tr);
    let title_row = kit::title_with_explicit_marquee(
        s,
        MarqueeSlot::Bar,
        &tr.title,
        theme::SMALL_STRONG,
        t.text,
        5.0,
        tr.explicit,
        false,
        t,
    )
    .key("bar-title")
    .child_opt(is_fav.then(|| macos_favorite_star(t)));

    let track_meta = col()
        .key("bar-meta")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(0.5)
        .role("button")
        .label(tr!("player.open_now_playing"))
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(automix::handover(s, title_row))
        .child(bar_subtitle(s, tr, t))
        .frame_motion(theme::GLIDE);

    // Balance the top margin against the taller scrubber below the cover.
    shell
        .child(art.mb(TAHOE_RAIL_H - TAHOE_ART_TOP))
        .child(track_meta.mb(11.5))
}

/// Apple Music lossless lockup proportions (symbol aspect 1.586, cap height ~0.43 of symbol
/// height, stacked Hi-Res / Lossless matching the symbol's height, gap ~0.22 of symbol height).
/// Fits inside the 22 pt action row without shifting the title, subtitle, times or scrubber.
const LOSSLESS_ICON: f32 = 30.2;
const LOSSLESS_W: f32 = 25.5;
const LOSSLESS_H: f32 = 16.0;
const LOSSLESS_BADGE_H: f32 = 22.0;
const LOSSLESS_TEXT: rune::tok::TextStyle = rune::tok::TextStyle::new(9.5, 580.0).lh(10.2);

fn is_hi_res_lossless(q: &StreamQuality) -> bool {
    q.is_lossless() && q.sample_rate.is_some_and(|r| r > 48_000)
}

fn lossless_tier(q: &StreamQuality) -> &'static str {
    if is_hi_res_lossless(q) {
        tr!("label.hi_res_lossless")
    } else {
        tr!("label.lossless")
    }
}

fn bar_quality_label(q: &StreamQuality, include_lossless_tier: bool) -> String {
    let title = kit::format_stream_quality(q);
    if include_lossless_tier && q.is_lossless() {
        let tier = lossless_tier(q);
        let full = format!("{tier} · {title}");
        tr!("label.audio_quality_now", quality = full)
    } else {
        tr!("label.audio_quality_now", quality = title)
    }
}

/// Play bar fill as painted (opaque under Reduce Transparency, else frosted bar tint over `bg`).
fn macos_bar_surface(t: Theme) -> Color {
    if t.glass.solid {
        t.glass.opaque
    } else {
        let a = (t.glass.bar.a + if t.dark { 0.03 } else { 0.04 }).min(0.94);
        let mix = |f: f32, b: f32| f * a + b * (1.0 - a);
        Color {
            r: mix(t.glass.bar.r, t.bg.r),
            g: mix(t.glass.bar.g, t.bg.g),
            b: mix(t.glass.bar.b, t.bg.b),
            a: 1.0,
        }
    }
}

/// Ensures foreground `fg` reaches WCAG AA (4.5:1) over the macOS play bar surface, nudging
/// toward `t.text` only when a custom theme's `glass_panel`/`glass_bar` drifts past `surface`.
fn readable_on_bar(fg: Color, t: Theme) -> Color {
    let bg = macos_bar_surface(t);
    if theme::contrast_ratio(fg, bg) >= 4.5 {
        return fg;
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..10 {
        let mid = 0.5 * (lo + hi);
        if theme::contrast_ratio(fg.mix(t.text, mid), bg) >= 4.55 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    fg.mix(t.text, hi)
}

/// Audio quality sits directly on the Apple-style bar.
fn macos_quality_badge(q: &StreamQuality, active: bool, t: Theme) -> El {
    let (ink, hover) = if active {
        let c = readable_on_bar(t.accent_text, t);
        (c, c)
    } else {
        (readable_on_bar(t.text2, t), readable_on_bar(t.text, t))
    };
    let lossless = q.is_lossless();
    let glyph = if lossless {
        Some(
            el().size(LOSSLESS_W, LOSSLESS_H)
                .center()
                .child(ic(&icons::LOSSLESS, LOSSLESS_ICON, ink).group_color(hover)),
        )
    } else {
        q.is_dolby()
            .then(|| ic(&icons::DOLBY, 10.5, ink).group_color(hover))
    };
    let label = |s| kit::label(s, LOSSLESS_TEXT, ink).group_color(hover);
    let words = if is_hi_res_lossless(q) {
        col()
            .items_start()
            .child(label(tr!("player.hi_res_line1")))
            .child(label(tr!("player.hi_res_line2")))
    } else if lossless {
        label(tr!("label.lossless"))
    } else {
        let title = kit::format_stream_quality(q);
        kit::label(title, LOSSLESS_TEXT, ink).group_color(hover)
    };
    bar_fade(
        row()
            .key("bar-quality")
            .h(LOSSLESS_BADGE_H)
            .px(3.0)
            .gap(3.5)
            .center_y()
            .hover_group()
            .role("button")
            .label(bar_quality_label(q, lossless))
            .checked(active)
            .focusable(true)
            .focus_ring_radius(6.0)
            .press_on_return()
            .cursor(Cursor::Pointer)
            .press_scale(0.94)
            .motion(theme::SNAP)
            .on_press(|s: &mut Lyra| s.toggle_quality_popover())
            .child_opt(glyph)
            .child(words)
            .frame_motion(theme::GLIDE),
    )
}

fn bar_quality_badge(
    s: &Lyra,
    q: &StreamQuality,
    compact: bool,
    style: PlaybarStyle,
    t: Theme,
) -> El {
    let active = s.quality_popover_open;
    let badge = match style {
        PlaybarStyle::MacOs => macos_quality_badge(q, active, t),
        PlaybarStyle::Floating => floating_quality_badge(q, active, compact, t),
    };
    style_slot(s, "quality-slot", style, row().child(badge), t)
}

fn floating_quality_badge(q: &StreamQuality, active: bool, compact: bool, t: Theme) -> El {
    let title = kit::format_stream_quality(q);
    let glyph = if q.is_lossless() {
        Some(&icons::WAVE)
    } else if q.is_dolby() {
        Some(&icons::DOLBY)
    } else {
        None
    };
    let (badge_fill, badge_border, ink) = if active {
        (
            t.accent.alpha(if t.dark { 0.18 } else { 0.11 }),
            t.accent.alpha(if t.dark { 0.32 } else { 0.22 }),
            t.accent_text,
        )
    } else {
        (
            if t.dark {
                Color::WHITE.alpha(0.065)
            } else {
                Color::BLACK.alpha(0.048)
            },
            if t.dark {
                Color::WHITE.alpha(0.16)
            } else {
                Color::BLACK.alpha(0.16)
            },
            t.text2,
        )
    };
    bar_fade(
        row()
            .key("bar-quality")
            .h(if compact { 18.0 } else { 20.0 })
            .px(if compact { 6.0 } else { 7.0 })
            .gap(4.0)
            .center_y()
            .radius(5.0)
            .continuous_corners()
            .fill(badge_fill)
            .border(t.hair, badge_border)
            .role("button")
            .label(bar_quality_label(q, false))
            .checked(active)
            .focusable(true)
            .press_on_return()
            .cursor(Cursor::Pointer)
            .hover(t.glass.hover)
            .press(t.press)
            .press_scale(0.95)
            .motion(theme::SNAP)
            .on_press(|s: &mut Lyra| s.toggle_quality_popover())
            .child_opt(glyph.map(|i| ic(i, 10.5, ink)))
            .child(kit::label(title, theme::NUM_TINY, ink))
            .frame_motion(theme::GLIDE),
    )
}

#[cfg(test)]
mod bar_quality_tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    fn bar_app(style: PlaybarStyle, quality: StreamQuality) -> Lyra {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        s.playbar_style = style;
        s.now = Some(Track {
            id: "t1".into(),
            title: "Midnight Arcade".into(),
            artist: "Neon Tides".into(),
            album: "Afterglow".into(),
            duration_ms: 215_000,
            ..Default::default()
        });
        s.quality = Some(quality);
        s.progress.sync(72_000.0, 215_000.0, false, 0.0);
        s
    }

    fn active_elem(rt: &Runtime<Lyra>, key: &str) -> rune::ElementInfo {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .unwrap_or_else(|| panic!("expected active element {key}"))
    }

    fn child_text_elems(rt: &Runtime<Lyra>, parent_path: &str) -> Vec<rune::ElementInfo> {
        let prefix = format!("{parent_path}/");
        rt.elements()
            .into_iter()
            .filter(|e| !e.exiting && e.path.starts_with(&prefix) && e.text.is_some())
            .collect()
    }

    fn child_texts(rt: &Runtime<Lyra>, parent_path: &str) -> Vec<String> {
        child_text_elems(rt, parent_path)
            .into_iter()
            .filter_map(|e| e.text)
            .collect()
    }

    #[test]
    fn macos_playbar_names_the_lossless_tier_and_opens_its_details() {
        let cases: [(StreamQuality, &[&str], &str, Key); 2] = [
            (
                StreamQuality {
                    codec: "alac".into(),
                    bit_depth: Some(24),
                    sample_rate: Some(48_000),
                    bitrate_kbps: None,
                    channels: Some(2),
                    spatial: false,
                },
                &["Lossless"],
                "Audio quality: Lossless · ALAC 24-bit/48 kHz",
                Key::Text(" ".into()),
            ),
            (
                StreamQuality {
                    codec: "alac".into(),
                    bit_depth: Some(24),
                    sample_rate: Some(192_000),
                    bitrate_kbps: None,
                    channels: Some(2),
                    spatial: false,
                },
                &["Hi-Res", "Lossless"],
                "Audio quality: Hi-Res Lossless · ALAC 24-bit/192 kHz",
                Key::Enter,
            ),
        ];

        for (quality, expected_lines, expected_label, activation_key) in cases {
            let app = bar_app(PlaybarStyle::MacOs, quality.clone());
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.on_key = Some(crate::keys::on_key);
            rt.frame(0.0);
            rt.frame(0.2);

            let badge = active_elem(&rt, "bar-quality");
            assert_eq!(badge.role, "button");
            assert!(badge.focusable);
            assert_eq!(badge.label.as_deref(), Some(expected_label));
            let text_elems = child_text_elems(&rt, &badge.path);
            let texts: Vec<&str> = text_elems
                .iter()
                .filter_map(|e| e.text.as_deref())
                .collect();
            assert_eq!(texts, expected_lines);
            if text_elems.len() == 2 {
                // "Hi-Res" and "Lossless" are stacked and left-aligned to each other.
                assert!(
                    (text_elems[0].rect[0] - text_elems[1].rect[0]).abs() < 0.5,
                    "two-line hi-res lines not left-aligned: {:?} vs {:?}",
                    text_elems[0].rect,
                    text_elems[1].rect
                );
                assert!(
                    text_elems[1].rect[1] > text_elems[0].rect[1] + 5.0,
                    "two-line hi-res lines not stacked: {:?} vs {:?}",
                    text_elems[0].rect,
                    text_elems[1].rect
                );
            }
            assert_eq!(rt.state.quality.as_ref(), Some(&quality));

            // No box (fill or border) around the lossless badge at rest.
            let near_badge = |r: [f32; 4]| {
                (r[0] - badge.rect[0]).abs() < 1.5
                    && (r[1] - badge.rect[1]).abs() < 1.5
                    && (r[2] - badge.rect[2]).abs() < 1.5
                    && (r[3] - badge.rect[3]).abs() < 1.5
            };
            assert!(
                !rt.instances().iter().any(|i| {
                    i.kind() == Some(rune::render::Kind::Rect)
                        && near_badge(i.rect)
                        && (i.fill[3] > 0.01 || i.border[3] > 0.01)
                }),
                "macos lossless badge should have no box at rest"
            );

            // Click opens the anchored quality popover with exact stream details.
            rt.click("bar-quality");
            rt.frame(0.2);
            assert!(rt.state.quality_popover_open);
            assert!(rt.find("quality-popover").is_some());
            assert!(rt.find("qp-codec").is_some());
            assert!(rt.find("qp-depth").is_some());
            assert!(rt.find("qp-rate").is_some());

            // Escape closes the popover cleanly.
            rt.key(KeyEvent {
                key: Key::Escape,
                mods: Mods::default(),
            });
            rt.frame(0.5);
            assert!(!rt.state.quality_popover_open);

            // Keyboard focus shows a focus ring and Space / Return reopen the popover.
            rt.update(|_, tx| tx.focus("bar-quality", true));
            rt.frame(0.1);
            assert!(active_elem(&rt, "bar-quality").focused);
            let ring_visible = rt.instances().iter().any(|i| {
                i.kind() == Some(rune::render::Kind::Rect)
                    && i.border[3] > 0.1
                    && i.rect[0] <= badge.rect[0]
                    && i.rect[0] + i.rect[2] >= badge.rect[0] + badge.rect[2]
                    && (i.rect[2] - badge.rect[2]).abs() <= 12.0
                    && (i.rect[3] - badge.rect[3]).abs() <= 12.0
            });
            assert!(ring_visible, "keyboard focus ring missing on bar-quality");
            rt.key(KeyEvent {
                key: activation_key,
                mods: Mods::default(),
            });
            rt.frame(0.2);
            assert!(rt.state.quality_popover_open);
            assert!(rt.find("quality-popover").is_some());
        }
    }

    #[test]
    fn macos_playbar_non_alac_is_boxless_and_other_styles_preserve_text_chips() {
        // Non-ALAC codecs in the Apple-style play bar keep their text in the same quiet,
        // boxless style and still open the quality popover.
        for (quality, expected_text, expected_label) in [
            (
                StreamQuality {
                    codec: "atmos".into(),
                    sample_rate: None,
                    bit_depth: None,
                    bitrate_kbps: None,
                    channels: Some(6),
                    spatial: false,
                },
                "Dolby Atmos 5.1",
                "Audio quality: Dolby Atmos 5.1",
            ),
            (
                StreamQuality {
                    codec: "aac".into(),
                    sample_rate: None,
                    bit_depth: None,
                    bitrate_kbps: Some(256),
                    channels: Some(2),
                    spatial: false,
                },
                "AAC 256 kbps",
                "Audio quality: AAC 256 kbps",
            ),
        ] {
            let app = bar_app(PlaybarStyle::MacOs, quality);
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.frame(0.0);
            rt.frame(0.2);

            let badge = active_elem(&rt, "bar-quality");
            assert_eq!(badge.label.as_deref(), Some(expected_label));
            assert_eq!(child_texts(&rt, &badge.path), vec![expected_text]);
            let near_badge = |r: [f32; 4]| {
                (r[0] - badge.rect[0]).abs() < 1.5
                    && (r[1] - badge.rect[1]).abs() < 1.5
                    && (r[2] - badge.rect[2]).abs() < 1.5
                    && (r[3] - badge.rect[3]).abs() < 1.5
            };
            assert!(
                !rt.instances().iter().any(|i| {
                    i.kind() == Some(rune::render::Kind::Rect)
                        && near_badge(i.rect)
                        && (i.fill[3] > 0.01 || i.border[3] > 0.01)
                }),
                "{expected_text} in macos bar should have no box at rest"
            );
            rt.click("bar-quality");
            rt.frame(0.2);
            assert!(rt.state.quality_popover_open);
            assert!(rt.find("quality-popover").is_some());
        }

        // Floating playbar keeps its full ALAC text chip at both wide and compact widths.
        let hi_res = StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(192_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        };
        for size in [(1440.0, 900.0), (1040.0, 700.0)] {
            let app = bar_app(PlaybarStyle::Floating, hi_res.clone());
            let mut rt = Runtime::new(app, crate::ui::view, size, Env::default());
            rt.frame(0.0);
            rt.frame(0.2);

            let badge = active_elem(&rt, "bar-quality");
            assert_eq!(
                badge.label.as_deref(),
                Some("Audio quality: ALAC 24-bit/192 kHz")
            );
            assert_eq!(child_texts(&rt, &badge.path), vec!["ALAC 24-bit/192 kHz"]);
        }

        // Fullscreen Now Playing keeps its full ALAC readout even when PlaybarStyle::MacOs is active.
        let mut fs_app = bar_app(PlaybarStyle::MacOs, hi_res);
        fs_app.fullscreen = true;
        let mut rt = Runtime::new(fs_app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);
        let fs_badge = active_elem(&rt, "fs-quality");
        assert_eq!(
            fs_badge.label.as_deref(),
            Some("Audio quality: ALAC 24-bit/192 kHz")
        );
        assert_eq!(
            child_texts(&rt, &fs_badge.path),
            vec!["ALAC 24-bit/192 kHz"]
        );
    }

    #[test]
    fn macos_lossless_badge_keeps_bar_rows_steady_and_gives_long_titles_room() {
        let hi_res = StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(192_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        };
        let lossless = StreamQuality {
            sample_rate: Some(48_000),
            ..hi_res.clone()
        };

        let row_ys = |q: Option<StreamQuality>| {
            let mut s = bar_app(PlaybarStyle::MacOs, hi_res.clone());
            s.quality = q;
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.frame(0.0);
            rt.frame(0.2);
            [
                active_elem(&rt, "bar-title").rect[1],
                active_elem(&rt, "bar-subtitle").rect[1],
                active_elem(&rt, "bar-elapsed").rect[1],
                active_elem(&rt, "np-progress").rect[1],
                active_elem(&rt, "bar-remaining").rect[1],
            ]
        };

        let base_ys = row_ys(None);
        for q in [lossless.clone(), hi_res.clone()] {
            let ys = row_ys(Some(q));
            for (a, b) in base_ys.iter().zip(ys.iter()) {
                assert!(
                    (a - b).abs() < 0.5,
                    "lossless badge shifted bar row vertically: base={base_ys:?} vs got={ys:?}"
                );
            }
        }

        // Long titles stay clear of the badge and keep the favourite star visible from
        // MACOS_QUALITY_MIN_W upward.
        let title = "Midnight Broadcast Across the Harbour (Extended Analog Tape Dub Version)";
        for (win_w, sidebar_open) in [(620.0, false), (860.0, true), (1440.0, true)] {
            let mut s = bar_app(PlaybarStyle::MacOs, hi_res.clone());
            s.sidebar_open = sidebar_open;
            s.favorites.insert("t1".into());
            let now = s.now.as_mut().unwrap();
            now.title = title.into();
            now.explicit = true;
            let mut rt = Runtime::new(s, crate::ui::view, (win_w, 900.0), Env::default());
            rt.frame(0.0);
            rt.frame(0.2);
            let title_r = active_elem(&rt, "bar-title").rect;
            let star_r = active_elem(&rt, "bar-favorite-star").rect;
            let badge_r = active_elem(&rt, "bar-quality").rect;
            let more_r = active_elem(&rt, "bar-more").rect;
            assert!(
                title_r[2] >= 140.0,
                "at {win_w}: title squeezed to {:.1}pt",
                title_r[2]
            );
            assert!(star_r[2] >= 10.0 && star_r[0] + star_r[2] <= title_r[0] + title_r[2] + 0.5);
            assert!(title_r[0] + title_r[2] <= badge_r[0] + 0.5);
            assert!(badge_r[0] + badge_r[2] <= more_r[0] + 0.5);
            assert!(rt.find("bar-favorite").is_none());
            // Badge and "..." share the same vertical center line.
            let cy = |r: [f32; 4]| r[1] + r[3] * 0.5;
            assert!((cy(badge_r) - cy(more_r)).abs() < 0.5);
        }
    }

    #[test]
    fn macos_lossless_badge_meets_wcag_aa_contrast_across_all_themes() {
        use crate::theme::{Accent, contrast_ratio};

        let check_theme = |name: &str, t: Theme| {
            let bg = macos_bar_surface(t);
            let surface_name = if t.glass.solid { "opaque" } else { "glass" };
            for (state, fg) in [
                ("rest", readable_on_bar(t.text2, t)),
                ("hover", readable_on_bar(t.text, t)),
                ("active", readable_on_bar(t.accent_text, t)),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{name} ({surface_name}) {state} contrast {ratio:.2}:1 < 4.5:1"
                );
            }
        };

        for dark in [true, false] {
            for (accent, accent_name) in Accent::OPTIONS {
                let t = Theme::resolve(dark, 2.0, accent);
                check_theme(
                    &format!("{}-{accent_name}", if dark { "dark" } else { "light" }),
                    t,
                );
                check_theme(
                    &format!(
                        "{}-{accent_name}-solid",
                        if dark { "dark" } else { "light" }
                    ),
                    t.solid_chrome(),
                );
            }
        }
        for palette in crate::custom_theme::builtin_themes() {
            let accent = palette
                .default_accent
                .map(Accent::custom)
                .unwrap_or(Accent::Red);
            let t = Theme::resolve_custom(&palette, 2.0, accent);
            check_theme(&palette.id, t);
            check_theme(&format!("{}-solid", palette.id), t.solid_chrome());
        }
    }
}

fn bar_panel_btn(s: &Lyra, target: Panel, t: Theme) -> El {
    let apple = s.playbar_style == PlaybarStyle::MacOs;
    let (key, icon, label) = match target {
        Panel::Lyrics => (
            "lyrics-toggle",
            if apple {
                &icons::BAR_LYRICS
            } else {
                &icons::LYRICS
            },
            tr!("label.lyrics"),
        ),
        Panel::Queue => (
            "queue-toggle",
            if apple {
                &icons::BAR_QUEUE
            } else {
                &icons::QUEUE
            },
            tr!("label.playing_next"),
        ),
        Panel::None => unreachable!("a panel toggle needs a panel"),
    };
    let active = s.panel == target;
    let ink = if active {
        t.accent_text
    } else if apple {
        t.text
    } else {
        t.text2
    };
    button_box(key, 28.0, 28.0, 14.0, label)
        .checked(active)
        .paint_order(-i16::from(active))
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.93)
        .motion(theme::SNAP)
        .frame_motion(theme::GLIDE)
        .on_press(move |s: &mut Lyra| {
            s.sidebar_overlay = false;
            s.panel = if s.panel == target {
                Panel::None
            } else {
                target
            };
        })
        .child_opt(active.then(|| {
            kit::sliding_pill("bar-panel-selection", 14.0)
                .fill(t.accent.alpha(if t.dark { 0.18 } else { 0.11 }))
                .border(t.hair, t.accent.alpha(if t.dark { 0.32 } else { 0.22 }))
        }))
        .child(ic(icon, if apple { 18.0 } else { 15.0 }, ink))
}

fn bar_favorite_btn(s: &Lyra, tr: &Track, t: Theme) -> El {
    bar_favorite_btn_sized(s, tr, 28.0, 14.5, t)
}

pub(super) fn bar_favorite_btn_sized(
    s: &Lyra,
    tr: &Track,
    side: f32,
    icon_size: f32,
    t: Theme,
) -> El {
    let fav = s.is_favorite(tr);
    let pending = s.is_song_rating_pending(tr);
    let track = tr.clone();
    button_box(
        "bar-favorite",
        side,
        side,
        side / 2.0,
        if fav {
            tr!("action.unfavourite")
        } else {
            tr!("action.favourite")
        },
    )
    .checked(fav)
    .opacity(if pending { 0.6 } else { 1.0 })
    .hover(t.glass.hover)
    .press(t.press)
    .press_scale(0.90)
    .motion(theme::SNAP)
    .on_press(move |s: &mut Lyra| s.toggle_favorite(&track))
    .child(ic(
        if fav { &HEART_FILLED } else { &HEART_OUTLINE },
        icon_size,
        if fav { t.accent } else { t.text3 },
    ))
}

fn bar_now(s: &Lyra, show_favorite: bool, t: Theme) -> El {
    let side = BAR_ART_SIDE;
    let left = row()
        .key("bar-now")
        .w(0.0)
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .frame_motion(theme::GLIDE);
    let Some(tr) = s.now.as_ref() else {
        if let Some(session) = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
        {
            return left
                .gap(12.0)
                .child(station_hold(s, &session.station, side, t));
        }
        return left
            .gap(12.0)
            .child(
                el().key("bar-idle-art")
                    .size(side, side)
                    .radius(BAR_ART_R)
                    .continuous_corners()
                    .center()
                    .fill(t.control)
                    .border(t.hair, t.art_border)
                    .child(ic(&icons::NOTE, 16.0, t.text3))
                    .frame_motion(theme::GLIDE),
            )
            .child(
                kit::label(tr!("player.not_playing"), theme::SMALL, t.text3)
                    .key("bar-idle-label")
                    .frame_motion(theme::GLIDE),
            );
    };
    let art = el()
        .key("np-art-btn")
        .size(side, side)
        .radius(BAR_ART_R)
        .continuous_corners()
        .shadow(2.0, 6.0, t.shadow_soft)
        .frame_motion(theme::GLIDE)
        .hover_group()
        .role("button")
        .label(tr!("player.open_now_playing"))
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(bar_cover(s, side, BAR_ART_R, t))
        .child(kit::artwork_border(BAR_ART_R, t))
        .child(
            pin_fill(el())
                .radius(BAR_ART_R)
                .continuous_corners()
                .center()
                .fill(Color::BLACK.alpha(0.45))
                .group_opacity(0.0, 1.0)
                .child(ic(&icons::EXPAND, 13.0, Color::WHITE)),
        );
    let can_fav = show_favorite && s.favorite_action_available(tr);
    let meta = col()
        .key("bar-meta")
        .shrink()
        .min_w(0.0)
        .gap(1.0)
        .role("button")
        .label(tr!("player.open_now_playing"))
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(automix::handover(
            s,
            kit::title_with_explicit_marquee(
                s,
                MarqueeSlot::Bar,
                &tr.title,
                theme::SMALL_STRONG,
                t.text,
                6.0,
                tr.explicit,
                false,
                t,
            )
            .key("bar-title"),
        ))
        .child(bar_subtitle(s, tr, t))
        .frame_motion(theme::GLIDE);
    left.gap(0.0)
        .child(art)
        .child(
            el().key("bar-art-gap")
                .w(12.0)
                .transition(Transition::none())
                .a11y_hidden(),
        )
        .child(meta)
        .child_opt(can_fav.then(|| {
            el().key("bar-fav-gap")
                .w(4.0)
                .transition(Transition::none())
                .a11y_hidden()
        }))
        // Sits after the title, so it changes place with it.
        .child_opt(can_fav.then(|| bar_fade(automix::handover(s, bar_favorite_btn(s, tr, t)))))
}

fn station_subtitle(s: &Lyra) -> Option<String> {
    s.queue
        .station()
        .map(|session| tr!("player.station_name", station = session.station.name))
}

fn bar_subtitle(s: &Lyra, tr: &Track, t: Theme) -> El {
    let (font, ink, dot) = match s.playbar_style {
        PlaybarStyle::Floating => (theme::CARD_SUB, t.text2, t.text3),
        PlaybarStyle::MacOs => {
            let ink = readable_on_bar(t.text2, t);
            (rune::tok::TextStyle::new(11.5, 400.0).lh(14.0), ink, ink)
        }
    };
    if let Some(label) = station_subtitle(s) {
        let station = text(label).font(font).color(ink).w_full().truncate();
        return automix::subtitle(s, station, font, ink);
    }
    let link = |key: &str, label: &str, enabled: bool, want_artist: bool| {
        let shrink_factor = if want_artist { 1.0 } else { 1000.0 };
        let txt = text(label)
            .font(font)
            .color(ink)
            .shrink_by(shrink_factor)
            .min_w(0.0)
            .truncate();
        if enabled {
            let track = tr.clone();
            row()
                .key(key)
                .shrink_by(shrink_factor)
                .min_w(0.0)
                .role("link")
                .label(label)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover_group()
                .on_press(move |s: &mut Lyra| {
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
    let mut sub = row()
        .key("bar-subtitle")
        .w_full()
        .min_w(0.0)
        .gap(5.0)
        .center_y();
    if !tr.artist.is_empty() {
        sub = sub.child(link(
            "bar-artist-link",
            &tr.artist,
            s.can_open_track_artist(tr),
            true,
        ));
    }
    if !tr.artist.is_empty() && !tr.album.is_empty() {
        sub = sub.child(text("·").font(font).color(dot).shrink());
    }
    if !tr.album.is_empty() {
        sub = sub.child(link(
            "bar-album-link",
            &tr.album,
            s.can_open_track_album(tr),
            false,
        ));
    }
    automix::subtitle(s, sub, font, ink)
}

/// The Now Playing subtitle: the artist and album names as links to their pages. Tapping
/// either opens the page, which leaves full screen. A name without a catalog id stays plain
/// text, and a station keeps its "Station · name" line.
fn fs_subtitle(s: &Lyra, tr: &Track, font: rune::tok::TextStyle) -> El {
    if let Some(label) = station_subtitle(s) {
        return row().key("fs-subtitle").w_full().min_w(0.0).child(
            text(label)
                .font(font)
                .color(Color::WHITE.alpha(0.68))
                .min_w(0.0)
                .truncate(),
        );
    }
    // A link rests at the subtitle's colour and turns full white while hovered or focused,
    // as menu rows do. `hover_brightness` can't do this: it scales RGB, and white is already
    // at the top.
    let link = |key: &str, label: &str, enabled: bool, want_artist: bool| {
        let shrink_factor = if want_artist { 1.0 } else { 1000.0 };
        let t = text(label)
            .font(font)
            .color(Color::WHITE.alpha(0.68))
            .shrink_by(shrink_factor)
            .min_w(0.0)
            .truncate();
        if enabled {
            let track = tr.clone();
            row()
                .key(key)
                .shrink_by(shrink_factor)
                .min_w(0.0)
                .role("link")
                .label(label)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover_group()
                .on_press(move |s: &mut Lyra| {
                    if want_artist {
                        s.open_track_artist(&track);
                    } else {
                        s.open_track_album(&track);
                    }
                })
                .child(t.group_color(Color::WHITE))
        } else {
            t
        }
    };
    let mut sub = row()
        .key("fs-subtitle")
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y();
    if !tr.artist.is_empty() {
        sub = sub.child(link(
            "fs-artist-link",
            &tr.artist,
            s.can_open_track_artist(tr),
            true,
        ));
    }
    if !tr.artist.is_empty() && !tr.album.is_empty() {
        sub = sub.child(
            text("·")
                .font(font)
                .color(Color::WHITE.alpha(0.42))
                .shrink(),
        );
    }
    if !tr.album.is_empty() {
        sub = sub.child(link(
            "fs-album-link",
            &tr.album,
            s.can_open_track_album(tr),
            false,
        ));
    }
    sub
}

fn station_hold(s: &Lyra, station: &lyra_core::Station, side: f32, t: Theme) -> El {
    row()
        .key("bar-station")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            artwork(s, station.artwork.as_ref(), side, side, BAR_ART_R, t)
                .key("station-art")
                .frame_motion(theme::GLIDE),
        )
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label_trunc(
                    station.name.as_str(),
                    theme::SMALL_STRONG,
                    t.text,
                ))
                .child(
                    kit::label_trunc(
                        crate::i18n::text(LIVE_STATION_LABEL),
                        theme::CARD_SUB,
                        t.text2,
                    )
                    .key("station-unplayable"),
                ),
        )
}

pub(super) fn repeat_meta(repeat: Repeat) -> (&'static rune::Icon, &'static str) {
    match repeat {
        Repeat::Off => (&icons::REPEAT, tr!("player.repeat")),
        Repeat::All => (&icons::REPEAT, tr!("player.repeat_all")),
        Repeat::One => (&icons::REPEAT_ONE, tr!("player.repeat_one")),
    }
}

pub(super) fn transport_toggle(
    key: &str,
    icon_: &'static Icon,
    on: bool,
    label: &str,
    t: Theme,
) -> El {
    let mut btn = button_box(key, 28.0, 28.0, 14.0, label)
        .checked(on)
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.92)
        .motion(theme::SNAP)
        .child(
            ic(icon_, 13.5, if on { t.accent_text } else { t.text2 })
                .offset(0.0, if on { -1.5 } else { 0.0 }),
        );
    if on {
        btn = btn
            .fill(t.accent.alpha(if t.dark { 0.16 } else { 0.10 }))
            .border(t.hair, t.accent.alpha(if t.dark { 0.28 } else { 0.20 }))
            .child(
                el().absolute(12.5, 22.0)
                    .size(3.0, 3.0)
                    .radius(1.5)
                    .fill(t.accent_text)
                    .a11y_hidden(),
            );
    }
    btn
}

fn bar_transport(s: &Lyra, show_secondary: bool, compact: bool, t: Theme) -> El {
    let has_media = s.now.is_some();
    let playing = s.is_playing();
    let ink = if has_media { t.text } else { t.text3 };
    let in_station = s.queue.station().is_some();
    let repeat = s.repeat();
    let (rep_icon, rep_label) = repeat_meta(repeat);
    let play_btn = play_pause_btn(
        "play-pause",
        playing,
        34.0,
        30.0,
        8.0,
        21.0,
        ink,
        t.glass.hover,
        t.press,
    )
    .frame_motion(theme::GLIDE);
    style_slot(
        s,
        "transport",
        PlaybarStyle::Floating,
        row()
            .gap(if compact { 6.0 } else { 10.0 })
            .h(32.0)
            .center_y()
            .child_opt(show_secondary.then(|| {
                bar_fade(
                    transport_toggle(
                        "shuffle",
                        &icons::SHUFFLE,
                        s.queue.shuffle(),
                        tr!("action.shuffle"),
                        t,
                    )
                    .disabled(in_station)
                    .opacity(if in_station { 0.4 } else { 1.0 })
                    .on_press(|s: &mut Lyra| s.toggle_shuffle())
                    .frame_motion(theme::GLIDE),
                )
            }))
            .child(
                icon_btn("prev", &icons::PREV, 16.0, ink, tr!("action.previous"), t)
                    .size(30.0, 30.0)
                    .radius(15.0)
                    .hover(t.glass.hover)
                    .on_press(|s: &mut Lyra| s.prev())
                    .frame_motion(theme::GLIDE),
            )
            .child(play_btn)
            .child(
                icon_btn("next", &icons::NEXT, 16.0, ink, tr!("action.next"), t)
                    .size(30.0, 30.0)
                    .radius(15.0)
                    .hover(t.glass.hover)
                    .on_press(|s: &mut Lyra| s.next())
                    .frame_motion(theme::GLIDE),
            )
            .child_opt(show_secondary.then(|| {
                bar_fade(
                    transport_toggle("repeat", rep_icon, repeat != Repeat::Off, rep_label, t)
                        .disabled(in_station)
                        .opacity(if in_station { 0.4 } else { 1.0 })
                        .on_press(|s: &mut Lyra| s.cycle_repeat())
                        .frame_motion(theme::GLIDE),
                )
            })),
        t,
    )
}

fn bar_scrubber(s: &Lyra, narrow: bool, t: Theme) -> El {
    let dur = s.progress.duration_ms();
    let el_live = s.progress.elapsed.get();
    let rem_live = s.progress.remaining.get();
    let elapsed = clock_sample(&el_live, dur, false);
    let remaining = clock_sample(&rem_live, dur, true);
    let rail_hover = if t.dark {
        Color::WHITE.alpha(0.28)
    } else {
        Color::BLACK.alpha(0.26)
    };
    let fill = el()
        .key("bar-fill")
        .w_full()
        .h_full()
        .radius(1.75)
        .origin(0.0, 0.5)
        .fill(t.accent)
        .live_w_frac(s.progress.bar());
    let track = seek_slider(
        s,
        el().key("np-progress")
            .h(12.0)
            .grow(1.0)
            .center_y()
            .hover_group(),
    )
    .on_drag(move |_: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
        bar_scrub_drag(*d, tx, dur);
    })
    .child(
        el().key("bar-track")
            .w_full()
            .h(3.5)
            .radius(1.75)
            .fill(t.track)
            .group_fill(rail_hover)
            .motion(theme::SNAP)
            .child(fill)
            .frame_motion(theme::GLIDE),
    )
    .frame_motion(theme::GLIDE);
    bar_slot(
        row()
            .key("bar-scrub")
            .on_wheel(Surface::Seek.wheel())
            .w_full()
            .h(12.0)
            .gap(if narrow { 5.0 } else { 8.0 })
            .center_y()
            .child(bar_fade(
                clock_label("bar-elapsed", &elapsed, &s.progress.elapsed, t.text2)
                    .offset(0.0, -0.5),
            ))
            .child(track)
            .child(bar_fade(
                clock_label("bar-remaining", &remaining, &s.progress.remaining, t.text2)
                    .offset(0.0, -0.5),
            )),
    )
}

pub(super) fn volume_slider(
    s: &Lyra,
    w: f32,
    icon_color: Color,
    track_color: Color,
    fill_color: Color,
    dark: bool,
) -> El {
    volume_slider_keyed(
        s,
        "",
        Surface::Volume,
        w,
        icon_color,
        track_color,
        fill_color,
        dark,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn volume_slider_keyed(
    s: &Lyra,
    prefix: &str,
    surface: Surface,
    w: f32,
    icon_color: Color,
    track_color: Color,
    fill_color: Color,
    dark: bool,
) -> El {
    let bit_perfect = s.bit_perfect_enabled();
    let v = if bit_perfect { 1.0 } else { s.volume };
    let icon_ = if v <= 0.0 {
        &icons::VOLUME_MUTED
    } else if v < 0.5 {
        &icons::VOLUME_LOW
    } else {
        &icons::VOLUME
    };
    let thumb = 10.0;
    let thumb_x = ((w - thumb) * v).clamp(0.0, w - thumb);
    let track_hover = if dark {
        Color::WHITE.alpha(0.26)
    } else {
        Color::BLACK.alpha(0.24)
    };
    let k = |name: &str| {
        if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}{name}")
        }
    };
    let mute_key = k("mute");
    row()
        .key(k("volume"))
        // Rune skips disabled controls. Keep the gesture on their enabled parent
        // so a bit-perfect slider cannot pass a swipe through to track navigation.
        .on_wheel(surface.wheel())
        .gap(4.0)
        .center_y()
        .opacity(if bit_perfect { kit::BYPASSED } else { 1.0 })
        .child(
            button_box(
                &mute_key,
                20.0,
                20.0,
                6.0,
                if v > 0.0 {
                    tr!("action.mute")
                } else {
                    tr!("action.unmute")
                },
            )
            .hover(track_color)
            .disabled(bit_perfect)
            .on_press(|s: &mut Lyra| s.toggle_mute())
            .child(ic(icon_, 14.0, icon_color)),
        )
        .child(
            el().key(k("vol-hit"))
                .w(w)
                .h(20.0)
                .center_y()
                .hover_group()
                .role("slider")
                .label(tr!("player.volume"))
                .range_value((v * 100.0) as f64, 0.0, 100.0)
                .disabled(bit_perfect)
                .focusable(true)
                .on_step(|s: &mut Lyra, delta: i32, _tx: &mut rune::Tx| {
                    s.nudge_volume(delta as f32 * 0.05);
                })
                .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut rune::Tx| {
                    s.set_volume(if max { 1.0 } else { 0.0 });
                    s.save_soon();
                })
                .on_drag(
                    move |s: &mut Lyra, d: &mut rune::Drag, _tx: &mut rune::Tx| {
                        let travel = (d.w - thumb).max(1.0);
                        if d.phase == Phase::Down {
                            // Pressing the knob off its middle must not move it.
                            let off = d.x - (s.volume * travel + thumb / 2.0);
                            d.data = if off.abs() <= thumb / 2.0 { off } else { 0.0 };
                        }
                        let f = ((d.x - d.data - thumb / 2.0) / travel).clamp(0.0, 1.0);
                        if d.phase == Phase::Up {
                            s.set_volume(f);
                            s.save_soon();
                        } else {
                            s.preview_volume(f);
                        }
                    },
                )
                .child(
                    el().w(w)
                        .h(3.5)
                        .radius(1.75)
                        .fill(track_color)
                        .group_fill(track_hover)
                        .motion(theme::SNAP)
                        .child(el().w(w * v).h_full().radius(1.75).fill(fill_color)),
                )
                .child(
                    el().key(k("vol-knob"))
                        .absolute(thumb_x, (20.0 - thumb) / 2.0)
                        .size(thumb, thumb)
                        .radius(thumb / 2.0)
                        .fill(if dark {
                            Color::srgb(0xF5F5F7)
                        } else {
                            Color::WHITE
                        })
                        .border(0.75, Color::BLACK.alpha(if dark { 0.28 } else { 0.20 }))
                        .shadow(
                            1.0,
                            if dark { 3.0 } else { 3.5 },
                            Color::BLACK.alpha(if dark { 0.30 } else { 0.20 }),
                        ),
                ),
        )
}

// ── Inspector (Lyrics / Playing next) ────────────────────────────────────────

/// The inspector header's options and close buttons, and the least room its title needs.
const INSPECTOR_BUTTONS: f32 = 60.0;
const INSPECTOR_TITLE: f32 = 120.0;
/// Horizontal travel when Lyrics (leading) and Playing Next (trailing) trade places inside an
/// already-open drawer or MiniPlayer panel.
pub(super) const PANEL_SWITCH_SLIDE: f32 = 16.0;
pub(super) const PANEL_TITLE_SLIDE: f32 = 10.0;

/// Directional transition for switching between Lyrics (left) and Playing Next (right) inside a
/// stable panel host. Lyrics enters from and leaves to the left (`-slide`) while Playing Next
/// enters from and leaves to the right (`+slide`), keeping content motion aligned with the
/// left-to-right selection pill. Under Reduce Motion, dissolves cleanly in place.
pub(super) fn panel_switch_transition(panel: Panel, slide: f32, reduced: bool) -> Transition {
    if reduced {
        return Transition::opacity();
    }
    let dx = match panel {
        Panel::Lyrics => -slide,
        Panel::Queue => slide,
        Panel::None => 0.0,
    };
    Transition::offset(dx, 0.0).combined(Transition::opacity())
}

/// Intentional entrance and exit transition for a drawer container opening or closing.
pub(super) fn drawer_container_transition(dx: f32, dy: f32, reduced: bool) -> Transition {
    if reduced {
        Transition::opacity()
    } else {
        Transition::offset(dx, dy).combined(Transition::opacity())
    }
}

/// Subtle reveal for contextual header controls (such as Lyrics Options) tied to the active panel.
pub(super) fn panel_action_transition(reduced: bool) -> Transition {
    if reduced {
        Transition::opacity()
    } else {
        Transition::scale(0.88).combined(Transition::opacity())
    }
}

/// A floating glass inspector on the right. Under `PlaybarStyle::MacOs` when `full_height` is
/// set, it runs top to bottom with the normal inset and slides from the window's right edge on
/// `theme::GLIDE` so its travel stays locked to the Apple play bar's resize. Under
/// `PlaybarStyle::Floating` (or narrow widths) it stops above the player capsule. `trail` is the
/// room the window's own buttons take from the window's right edge, over the panel's top-right
/// corner: the header keeps its title and close button clear of them.
pub fn inspector(s: &Lyra, w: f32, trail: f32, full_height: bool, t: Theme) -> El {
    let (fade_in, fade_out) = theme::page_fade();
    let (title, body) = drawer_body(s, s.panel, w, 18.0, t);
    // Clear of the window buttons by the header's own 10-point margin. Where that leaves too
    // little room for the title, the header moves down below the buttons instead.
    let clear = (trail - INSET).max(0.0);
    let header_below = clear > 0.0 && w - 18.0 - 10.0 - clear - INSPECTOR_BUTTONS < INSPECTOR_TITLE;
    let head_pr = if header_below { 10.0 } else { 10.0 + clear };
    let bottom = if full_height {
        INSET
    } else {
        bar_clear_bottom(s.playbar_style)
    };
    let panel = el().key("inspector");
    let artist = matches!(s.page, Page::Artist(_));
    // A portrait returns immediately under Reduce Motion. Don't leave fading
    // lyrics over it. Otherwise the panel and portrait travel together.
    let panel = if artist && t.reduced_motion {
        panel.transition(Transition::none())
    } else {
        let (dx, exit) = if full_height || artist {
            (w + INSET, theme::GLIDE)
        } else {
            (28.0, theme::GLIDE_EXIT)
        };
        panel
            .transition(drawer_container_transition(dx, 0.0, t.reduced_motion))
            .transition_motion(theme::GLIDE, exit)
    };
    glass(
        panel
            .pin(None, Some(INSET), Some(INSET), Some(bottom))
            .w(w)
            .clip_rounded(PANEL_R)
            .motion(theme::GLIDE)
            .child(
                col()
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .child_opt(header_below.then(|| {
                        el().key("inspector-caption-clear")
                            .h(TOP - INSET)
                            .a11y_hidden()
                    }))
                    .child(
                        row()
                            .key("inspector-head")
                            .h(TOP - INSET)
                            .w_full()
                            .pl(18.0)
                            .pr(head_pr)
                            .center_y()
                            .border_sides([0.0, 0.0, t.hair, 0.0], t.sep_subtle)
                            .mount_whole()
                            .child(
                                el().key("inspector-title-slot")
                                    .grow(1.0)
                                    .shrink()
                                    .min_w(0.0)
                                    .h_full()
                                    .clip_soft(0.0)
                                    .child(
                                        pin_fill(
                                            row().key(format!("inspector-title-{:?}", s.panel)),
                                        )
                                        .center_y()
                                        .transition(panel_switch_transition(
                                            s.panel,
                                            PANEL_TITLE_SLIDE,
                                            t.reduced_motion,
                                        ))
                                        .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                                        .transition_opacity_motion(fade_in, fade_out)
                                        .child(kit::label_trunc(title, theme::H3, t.text)),
                                    ),
                            )
                            .child_opt((s.panel == Panel::Lyrics).then(|| {
                                lyrics_options::button(
                                    "lyrics-options",
                                    s,
                                    t.text2,
                                    t.accent_text,
                                    t,
                                )
                                .hover(t.glass.hover)
                                .transition(panel_action_transition(t.reduced_motion))
                                .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                                .transition_opacity_motion(fade_in, fade_out)
                            }))
                            .child(
                                icon_btn(
                                    "close-drawer",
                                    &icons::CLOSE,
                                    13.5,
                                    t.text2,
                                    tr!("action.close"),
                                    t,
                                )
                                .radius(14.0)
                                .hover(t.glass.hover)
                                .on_press(|s: &mut Lyra| s.panel = Panel::None),
                            ),
                    )
                    .child(
                        // Lyrics and the queue trade places inside the same glass.
                        el().key("inspector-body")
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .clip_soft(0.0)
                            .mount_whole()
                            .child(
                                pin_fill(col().key(format!("drawer-{:?}", s.panel)))
                                    .min_h(0.0)
                                    .transition(panel_switch_transition(
                                        s.panel,
                                        PANEL_SWITCH_SLIDE,
                                        t.reduced_motion,
                                    ))
                                    .transition_motion(theme::TAB_SLIDE, theme::GLIDE_EXIT)
                                    .transition_opacity_motion(fade_in, fade_out)
                                    .child(body),
                            ),
                    ),
            ),
        PANEL_R,
        Tint::Panel,
        t,
    )
}

const QUEUE_ROW_HEIGHT: f32 = 50.0;
const QUEUE_GAP: f32 = 2.0;
const QUEUE_STRIDE: f32 = QUEUE_ROW_HEIGHT + QUEUE_GAP;
const QUEUE_LIMIT: usize = 50;

pub(super) fn playing_next_list(s: &Lyra, w: f32, t: Theme, on_dark: bool) -> El {
    let hdr_color = if on_dark {
        Color::WHITE.alpha(0.55)
    } else {
        t.text3
    };
    let mut c = col()
        .key("up-next")
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(20.0)
        .gap(QUEUE_GAP);
    let mut header = row().w_full().center_y().pl(8.0).pb(6.0).child(
        text(if s.now.is_some() {
            tr!("player.now_playing")
        } else {
            tr!("player.queue")
        })
        .font(theme::SIDEBAR_SECTION)
        .color(hdr_color)
        .grow(1.0),
    );
    if s.queue.station().is_none() {
        let (ink, fill, label) = if s.autoplay {
            (Color::WHITE, t.accent, tr!("player.autoplay_off"))
        } else if on_dark {
            (
                Color::WHITE.alpha(0.8),
                Color::WHITE.alpha(0.12),
                tr!("player.autoplay_on"),
            )
        } else {
            (t.text2, t.control, tr!("player.autoplay_on"))
        };
        header = header.pr(4.0).child(
            icon_btn("autoplay", &icons::INFINITY, 18.0, ink, label, t)
                .size(40.0, 26.0)
                .radius(13.0)
                .fill(fill)
                .cursor(Cursor::Pointer)
                .checked(s.autoplay)
                .on_press(|s: &mut Lyra| s.toggle_autoplay()),
        );
    }
    let surface = queue_surface_version(s, w, t, on_dark);
    c = c.child(header).child_opt(s.now.as_ref().map(|tr| {
        let key = queue_row_key(tr, None);
        let version = queue_row_version(s, surface, tr, None, true);
        queue_row_memo(key, version, || {
            #[cfg(test)]
            note_queue_row_build();
            queue_row(s, tr, None, w, true, t, on_dark)
        })
    }));

    let up = s.queue.upcoming_refs(QUEUE_LIMIT);
    let explicit = s.queue.remaining();
    let is_station = s.queue.station().is_some();
    let suggestions = !is_station && s.repeat() == Repeat::Off && up.len() > explicit;
    if !is_station && (!up.is_empty() || s.recommendations.loading) {
        let title = if suggestions && explicit == 0 {
            tr!("player.similar")
        } else {
            tr!("label.playing_next")
        };
        let (ink, fill) = if on_dark {
            (Color::WHITE.alpha(0.9), Color::WHITE.alpha(0.12))
        } else {
            (t.text2, t.control)
        };
        c = c.child(
            row()
                .w_full()
                .center_y()
                .pl(8.0)
                .pr(4.0)
                .pt(9.0)
                .pb(3.0)
                .child(
                    text(title)
                        .font(theme::SIDEBAR_SECTION)
                        .color(hdr_color)
                        .grow(1.0),
                )
                .child(
                    el().key("clear-queue")
                        .role("button")
                        .label(tr!("player.clear_queue"))
                        .focusable(true)
                        .cursor(Cursor::Pointer)
                        .px(11.0)
                        .h(26.0)
                        .center()
                        .radius(13.0)
                        .fill(fill)
                        .hover(t.hover)
                        .press(t.press)
                        .press_scale(0.96)
                        .motion(theme::SNAP)
                        .child(
                            text(tr!("player.clear_queue"))
                                .font(theme::SMALL)
                                .color(ink),
                        )
                        .on_press(|s: &mut Lyra| s.clear_queue()),
                ),
        );
    }
    if up.is_empty() {
        if s.now.is_some() && !is_station {
            let message = if s.recommendations.cleared && s.autoplay {
                tr!("player.queue_cleared")
            } else if !s.autoplay {
                tr!("player.turn_on_autoplay_hint")
            } else if s.recommendations.loading {
                tr!("player.finding_similar")
            } else {
                tr!("player.no_recommendations")
            };
            return c.child(
                text(message)
                    .font(theme::SMALL)
                    .color(hdr_color)
                    .padding(8.0)
                    .wrap(),
            );
        }
        return c.child(if on_dark {
            kit::dark_empty_state(None, tr!("player.empty"), tr!("player.empty_note"))
                .w_full()
                .py(48.0)
        } else {
            kit::empty_state(
                "queue-empty",
                &icons::QUEUE,
                tr!("player.empty"),
                tr!("player.empty_note"),
                t,
            )
        });
    }
    let section = |title: &'static str| {
        text(title)
            .font(theme::SIDEBAR_SECTION)
            .color(hdr_color)
            .px(8.0)
            .pt(14.0)
            .pb(if is_station { 0.0 } else { 6.0 })
    };
    let station_user_queued = if is_station {
        s.queue.station_user_queued()
    } else {
        0
    };
    let station_user_queued_total = if is_station {
        s.queue.station_user_queued_count()
    } else {
        0
    };
    if is_station {
        if s.queue.is_track_station() && station_user_queued_total > 0 {
            let (ink, fill) = if on_dark {
                (Color::WHITE.alpha(0.9), Color::WHITE.alpha(0.12))
            } else {
                (t.text2, t.control)
            };
            c = c.child(
                row()
                    .w_full()
                    .center_y()
                    .pl(8.0)
                    .pr(4.0)
                    .pt(9.0)
                    .pb(3.0)
                    .child(
                        text(tr!("label.playing_next"))
                            .font(theme::SIDEBAR_SECTION)
                            .color(hdr_color)
                            .grow(1.0),
                    )
                    .child(
                        el().key("clear-queue")
                            .role("button")
                            .label(tr!("player.clear_queue"))
                            .focusable(true)
                            .cursor(Cursor::Pointer)
                            .px(11.0)
                            .h(26.0)
                            .center()
                            .radius(13.0)
                            .fill(fill)
                            .hover(t.hover)
                            .press(t.press)
                            .press_scale(0.96)
                            .motion(theme::SNAP)
                            .child(
                                text(tr!("player.clear_queue"))
                                    .font(theme::SMALL)
                                    .color(ink),
                            )
                            .on_press(|s: &mut Lyra| s.clear_queue()),
                    ),
            );
        } else {
            c = c.child(section(tr!("label.playing_next"))).child_opt(
                (station_user_queued == 0).then(|| {
                    text(tr!("player.station_order"))
                        .key("station-queue-note")
                        .font(theme::SMALL)
                        .color(hdr_color)
                        .px(8.0)
                        .pb(6.0)
                }),
            );
        }
    }
    for (k, tr) in up.iter().enumerate() {
        if suggestions && explicit > 0 && k == explicit {
            c = c.child(section(tr!("player.autoplay_similar")));
        } else if is_station && station_user_queued > 0 && k == station_user_queued {
            c = c.child(section(tr!("player.station_up_next")));
        }
        let key = queue_row_key(tr, Some(k));
        let version = queue_row_version(s, surface, tr, Some(k), false);
        c = c.child(queue_row_memo(key, version, || {
            #[cfg(test)]
            note_queue_row_build();
            queue_row(s, tr, Some(k), w, false, t, on_dark)
        }));
    }
    let hidden = if is_station {
        0
    } else {
        explicit.saturating_sub(up.len())
    };
    c.child_opt((hidden > 0).then(|| {
        text(tr_count!("player.hidden", hidden))
            .key("queue-hidden")
            .font(theme::SMALL)
            .color(hdr_color)
            .px(8.0)
            .pt(8.0)
    }))
}

fn queue_row_key(tr: &Track, k: Option<usize>) -> String {
    format!("q-{}-{}", tr.id, k.map_or(-1, |k| k as i64))
}

/// Queue-wide inputs that a row's memoized subtree can depend on. Per-row track fields, art
/// loading state and drag position join this in [`queue_row_version`].
fn queue_surface_version(s: &Lyra, w: f32, t: Theme, on_dark: bool) -> u64 {
    let mut h = DefaultHasher::new();
    crate::i18n::revision().hash(&mut h);
    w.to_bits().hash(&mut h);
    on_dark.hash(&mut h);
    match s.repeat() {
        Repeat::Off => 0u8,
        Repeat::All => 1,
        Repeat::One => 2,
    }
    .hash(&mut h);
    (
        s.queue.station().is_some(),
        s.queue.is_track_station(),
        s.queue.remaining(),
        s.queue.suggestion_count(),
        s.queue.station_user_queued(),
        s.queue.station_user_queued_count(),
    )
        .hash(&mut h);
    (
        t.hair.to_bits(),
        t.surface,
        t.sidebar_sel,
        t.hover,
        t.press,
        t.sep_subtle,
        t.art_border,
        t.text,
        t.text2,
        t.text3,
        t.accent,
        t.accent_text,
    )
        .hash(&mut h);
    h.finish()
}

fn queue_row_version(s: &Lyra, surface: u64, tr: &Track, k: Option<usize>, current: bool) -> u64 {
    let mut h = DefaultHasher::new();
    surface.hash(&mut h);
    k.hash(&mut h);
    current.hash(&mut h);
    tr.id.hash(&mut h);
    tr.title.hash(&mut h);
    tr.artist.hash(&mut h);
    tr.duration_ms.hash(&mut h);
    tr.artwork
        .as_ref()
        .map(|a| {
            (
                a.url_template.as_str(),
                a.width,
                a.height,
                a.bg_color.as_deref(),
            )
        })
        .hash(&mut h);
    s.art
        .get(tr.artwork.as_ref())
        .map(|a| rune::Pixels::signature(&a.px))
        .hash(&mut h);
    if current {
        s.is_playing().hash(&mut h);
    } else if let Some(k) = k {
        let drag = match &s.queue_drag {
            Some(d) if d.from == k && d.dy.abs() >= super::playlists::REORDER_SLOP => {
                (1u8, d.dy.to_bits())
            }
            Some(d) if d.from < k && k <= d.to => (2u8, 0),
            Some(d) if d.to <= k && k < d.from => (3u8, 0),
            _ => (0u8, 0),
        };
        drag.hash(&mut h);
    }
    h.finish()
}

fn queue_row_memo<H: std::hash::Hash>(key: String, version: H, build: impl FnOnce() -> El) -> El {
    #[cfg(test)]
    if !queue_memo_enabled() {
        return build().key(key);
    }
    memo(key, version, build)
}

#[cfg(test)]
thread_local! {
    static QUEUE_MEMO_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static QUEUE_ROW_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn queue_memo_enabled() -> bool {
    !QUEUE_MEMO_OFF.with(|off| off.get())
}

#[cfg(test)]
fn set_queue_memo_off(off: bool) {
    QUEUE_MEMO_OFF.with(|cell| cell.set(off));
}

#[cfg(test)]
fn note_queue_row_build() {
    QUEUE_ROW_BUILDS.with(|builds| builds.set(builds.get().saturating_add(1)));
}

#[cfg(test)]
fn take_queue_row_builds() -> usize {
    QUEUE_ROW_BUILDS.with(|builds| builds.replace(0))
}

fn draggable_song(mut row: El, s: &Lyra, k: usize, id: String, start: usize, end: usize) -> El {
    use super::playlists::REORDER_SLOP;
    row = row.cursor(Cursor::Grab).click_slop(REORDER_SLOP);
    if let Some(drag) = &s.queue_drag {
        if k == drag.from && drag.dy.abs() >= REORDER_SLOP {
            row = row.offset(0.0, drag.dy).raise().cursor(Cursor::Grabbing);
        } else if drag.from < k && k <= drag.to {
            row = row.offset(0.0, -QUEUE_STRIDE).offset_motion(theme::SNAP);
        } else if drag.to <= k && k < drag.from {
            row = row.offset(0.0, QUEUE_STRIDE).offset_motion(theme::SNAP);
        }
    }
    row.on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
        tx.instant();
        match d.phase {
            Phase::Down => {
                s.queue_drag = Some(menu::QueueDrag {
                    from: k,
                    to: k,
                    dy: 0.0,
                    id: id.clone(),
                })
            }
            Phase::Move => {
                if let Some(drag) = &mut s.queue_drag {
                    let origin = drag.from as f32;
                    drag.dy = d.dy.clamp(
                        (start as f32 - origin) * QUEUE_STRIDE,
                        ((end - 1) as f32 - origin) * QUEUE_STRIDE,
                    );
                    drag.to = (origin + drag.dy / QUEUE_STRIDE).round() as usize;
                }
            }
            Phase::Up => {
                if let Some(drag) = s.queue_drag.take()
                    && !d.cancelled()
                    && drag.from != drag.to
                {
                    s.edit_queue(
                        drag.from,
                        &drag.id,
                        crate::queue::QueueEdit::MoveTo(drag.to),
                    );
                }
            }
        }
    })
}

fn queue_row(
    s: &Lyra,
    tr: &Track,
    k: Option<usize>,
    w: f32,
    current: bool,
    t: Theme,
    on_dark: bool,
) -> El {
    let (title_c, sub_c, time_c, hover_c, press_c, sep_c, eq_c) = if on_dark {
        (
            if current {
                Color::WHITE
            } else {
                Color::WHITE.alpha(0.92)
            },
            Color::WHITE.alpha(0.60),
            Color::WHITE.alpha(0.45),
            Color::WHITE.alpha(0.08),
            Color::WHITE.alpha(0.16),
            Color::WHITE.alpha(0.08),
            Color::WHITE,
        )
    } else {
        (
            if current { t.accent_text } else { t.text },
            t.text2,
            t.text3,
            t.hover,
            t.press,
            t.sep_subtle,
            t.accent,
        )
    };

    let mut r = row()
        .w(w)
        .h(QUEUE_ROW_HEIGHT)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .hover(hover_c)
        .press(press_c)
        .child(
            el().pin(Some(8.0), None, Some(8.0), Some(0.0))
                .h(t.hair)
                .fill(sep_c)
                .a11y_hidden(),
        )
        .child(kit::thumb(s, tr, 36.0, t))
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label_trunc(
                    tr.title.as_str(),
                    theme::CARD_TITLE,
                    title_c,
                ))
                .child(kit::label_trunc(tr.artist.as_str(), theme::SMALL, sub_c)),
        );
    if current {
        return r
            .fill(if on_dark {
                Color::WHITE.alpha(0.10)
            } else {
                t.sidebar_sel
            })
            .child(kit::equalizer("q-eq", s.is_playing(), eq_c))
            .role("button")
            .label(tr.title.as_str())
            .focusable(true)
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                s.panel = Panel::None;
                s.go_to_current(tx);
            });
    }
    r = r.child(
        text(theme::fmt_time(tr.duration_ms))
            .font(theme::NUM)
            .color(time_c),
    );
    if let Some(k) = k {
        if s.queue.station().is_none() {
            let remaining = s.queue.remaining();
            if k < remaining || s.repeat() == Repeat::Off {
                let (start, end) = if k < remaining {
                    (0, remaining)
                } else {
                    (remaining, remaining + s.queue.suggestion_count())
                };
                let end = end.min(QUEUE_LIMIT);
                if end > start + 1 {
                    if s.queue_drag.as_ref().is_some_and(|d| {
                        d.from == k && d.dy.abs() >= super::playlists::REORDER_SLOP
                    }) {
                        r = r.fill(if on_dark {
                            Color::srgb(0x343438)
                        } else {
                            t.sidebar_sel
                        });
                    }
                    r = draggable_song(r, s, k, tr.id.clone(), start, end);
                }
                r = r.child(menu::more_button(
                    format!("queue-more-{k}"),
                    tr!("player.queue_options"),
                    26.0,
                    MenuTarget::Queue {
                        k,
                        id: tr.id.clone(),
                    },
                    sub_c,
                    t,
                ));
            }
            r = r
                .role("button")
                .label(tr.title.as_str())
                .focusable(true)
                .on_press(move |s: &mut Lyra| s.jump_upcoming(k));
        } else if s.queue.is_track_station() && k < s.queue.station_user_queued() {
            let end = s.queue.station_user_queued().min(QUEUE_LIMIT);
            if end > 1 {
                if s.queue_drag
                    .as_ref()
                    .is_some_and(|d| d.from == k && d.dy.abs() >= super::playlists::REORDER_SLOP)
                {
                    r = r.fill(if on_dark {
                        Color::srgb(0x343438)
                    } else {
                        t.sidebar_sel
                    });
                }
                r = draggable_song(r, s, k, tr.id.clone(), 0, end);
            }
            r = r.child(menu::more_button(
                format!("queue-more-{k}"),
                tr!("player.queue_options"),
                26.0,
                MenuTarget::Queue {
                    k,
                    id: tr.id.clone(),
                },
                sub_c,
                t,
            ));
        }
    }
    r
}

// ── Full-screen Now Playing + Lyrics ─────────────────────────────────────────

/// Slow Ken Burns on the blurred artwork. Holds still when paused or under Reduce Motion.
static FS_ART_DRIFT: [Beat; 3] = [
    Beat::new(0.0),
    Beat::new(22.0).translate(-36.0, 22.0).scale(1.06),
    Beat::new(44.0),
];

/// Marks the opening wash's fade so the page unmounts only after it is covered.
const FS_COVERED_TOKEN: u64 = 0x4653_434f_5645_5231;
/// Marks the opening cover flight so glass blurs only after the cover has landed.
const FS_LANDED_TOKEN: u64 = 0x4653_4c41_4e44_3031;

fn fullscreen_backdrop(s: &Lyra, w: f32, h: f32, reduced: bool) -> El {
    let album = |tr: Option<&Track>| -> String {
        tr.and_then(|t| t.album_id.as_deref())
            .unwrap_or("idle")
            .into()
    };
    // During an AutoMix overlap the incoming song's backdrop arrives over the outgoing one's.
    let mix = s
        .mix
        .as_ref()
        .filter(|m| album(Some(&m.from)) != album(Some(&m.to)));
    let songs = match mix {
        Some(m) => [Some(Some(&m.from)), Some(Some(&m.to))],
        None => [Some(s.now.as_ref()), None],
    };
    let layers = songs.map(|song| {
        song.map(|tr| {
            let artwork = tr.and_then(|tr| tr.artwork.as_ref());
            let base = tr
                .map(|_| s.art.palette(artwork))
                .unwrap_or_default()
                .fs_base();
            let blurred = s.art.get(artwork).and_then(|a| a.blurred.as_ref());
            (album(tr), artwork, blurred, base)
        })
    });
    let playing = s.is_playing();
    let ver = (
        layers.each_ref().map(|layer| {
            layer.as_ref().map(|(key, artwork, art, base)| {
                (
                    key.clone(),
                    artwork.map(|a| a.url_template.as_str()),
                    art.map(rune::Pixels::signature),
                    kit::color_bits(*base),
                )
            })
        }),
        mix.map(crate::automix::Mix::rev),
        w.to_bits(),
        h.to_bits(),
        reduced,
        playing,
        s.fullscreen_covered,
        s.fullscreen_session,
    );
    memo("fs-backdrop", ver, || {
        let mut backdrop = fs_backdrop_host();
        for (index, (key, _, art, base)) in layers.into_iter().flatten().enumerate() {
            let incoming = mix.filter(|_| index == 1);
            let fade: rune::Anim = if s.fullscreen_covered {
                FS_BACKDROP_IN.into()
            } else {
                FS_BACKDROP_IN.completion(FS_COVERED_TOKEN)
            };
            let out: rune::Anim = FS_BACKDROP_OUT
                .completion(crate::app::FS_DEPARTED_TOKEN.wrapping_add(s.fullscreen_session));
            let wash = fs_backdrop_fade(pin_fill(el().key(format!("fs-wash-{key}"))).fill(base))
                .transition_motion(fade, out)
                .on_anim_complete(|s: &mut Lyra, token, finished, tx| {
                    if finished
                        && token == FS_COVERED_TOKEN
                        && s.fullscreen
                        && !s.fullscreen_covered
                    {
                        s.fullscreen_covered = true;
                        tx.instant();
                    }
                });
            backdrop = backdrop.child(if incoming.is_some() {
                automix::arrive(s, wash)
            } else {
                wash
            });
            if let Some(art) = art {
                let mut image = fs_backdrop_fade(
                    el().key(format!("fs-art-blur-{key}"))
                        .absolute(-w * 0.18, -h * 0.18)
                        .size(w * 1.36, h * 1.36)
                        .pixels_fit(art, SurfaceFit::Fill)
                        .opacity(0.72),
                );
                if !reduced && playing {
                    image = image.looping(
                        LoopSpec::sequence(Sequence::new(&FS_ART_DRIFT).repeating()).fps(24.0),
                    );
                }
                backdrop = backdrop.child(if let Some(mix) = incoming {
                    mix.fade(image, 0.0, 0.72, s.clock)
                } else {
                    image
                });
            }
        }
        backdrop.child(fs_backdrop_fade(
            pin_fill(el().key("fs-scrim")).linear_gradient(
                PI,
                [
                    (0.0, Color::BLACK.alpha(0.46)),
                    (0.5, Color::BLACK.alpha(0.55)),
                    (1.0, Color::BLACK.alpha(0.68)),
                ],
            ),
        ))
    })
}

fn fs_backdrop_host() -> El {
    pin_fill(el().key("fs-backdrop"))
        .clip_soft(0.0)
        .transition(Transition::none())
        .a11y_hidden()
}

// Fade individual quads so Rune can draw the wash directly into the window.
fn fs_backdrop_fade(leaf: El) -> El {
    leaf.transition(Transition::opacity())
        .transition_motion(FS_BACKDROP_IN, FS_BACKDROP_OUT)
}

/// The backdrop from `from` on, coming in over what is under it within `fade` points. Fading the
/// cover out instead would take a layer of its own each time the cover changes.
pub(super) fn backdrop_over(
    s: &Lyra,
    (w, h): (f32, f32),
    from: [f32; 2],
    fade: [f32; 2],
    reduced: bool,
) -> El {
    let [x, y] = from;
    el().absolute(x, y)
        .size(w - x, h - y)
        .clip_fade(fade[0], fade[1], 0.0, 0.0)
        .child(
            el().absolute(-x, -y)
                .size(w, h)
                .child(fullscreen_backdrop(s, w, h, reduced)),
        )
}

fn fs_live(s: &Lyra, station: &lyra_core::Station, w: f32, h: f32, t: Theme) -> El {
    let side = (w.min(h) * 0.42).clamp(160.0, 320.0);
    pin_fill(col().key("fs-live"))
        .center()
        .gap(16.0)
        .child(artwork(s, station.artwork.as_ref(), side, side, 12.0, t).key("fs-live-art"))
        .child(
            kit::label(station.name.as_str(), theme::PAGE_TITLE, Color::WHITE)
                .w((w - 48.0).max(200.0))
                .truncate(),
        )
        .child(kit::label(
            tr!("label.station"),
            theme::BODY,
            Color::WHITE.alpha(0.72),
        ))
        .child(kit::label(
            crate::i18n::text(LIVE_STATION_LABEL),
            theme::SMALL,
            Color::WHITE.alpha(0.55),
        ))
}

/// Let the regular cover arrive first. The optional larger request can then fail or be
/// cancelled without leaving a placeholder. Both sleeves remain visible during AutoMix.
fn fs_detail(s: &Lyra, mut cover: El, display_px: f32) -> El {
    // A large detail decode lands as a 10 MiB upload; wait until the open flight settles so
    // it never arrives mid-animation.
    if s.fullscreen_detail_at.is_some() {
        return cover;
    }
    fn template(tr: &Track) -> Option<&str> {
        tr.artwork.as_ref().map(|a| a.url_template.as_str())
    }
    let tracks = match &s.mix {
        Some(m) if template(&m.from) != template(&m.to) => [Some(&m.from), Some(&m.to)],
        _ => [s.now.as_ref(), None],
    };
    for art in tracks
        .into_iter()
        .flatten()
        .filter_map(|tr| tr.artwork.as_ref())
    {
        // With no image the regular artwork surface already requests its first cover.
        if let Some(a) = s.art.get(Some(art))
            && let Some(side) = crate::art::fullscreen_side(art, display_px, a.px.size().0)
        {
            cover = cover.child(kit::artwork_loader(art, side));
        }
    }
    cover
}

fn note_cover_landed(s: &mut Lyra, token: u64, finished: bool, _: &mut rune::Tx) {
    if token == FS_LANDED_TOKEN && finished && s.fullscreen {
        s.fullscreen_landed = true;
    }
}

fn fs_art(s: &Lyra, side: f32, compact: bool, t: Theme) -> El {
    let (radius, sy, sb, sa) = if compact {
        (10.0, 10.0, 28.0, 0.45)
    } else {
        (12.0, 22.0, 60.0, 0.48)
    };
    automix::cover(s, side, side, 0.0, false, "player-fs-art", t)
        .key("fs-art")
        .radius(radius)
        .clip_rounded(radius)
        .matched(NP_ART)
        .matched_motion(fs_art_flight(s).completion(FS_LANDED_TOKEN))
        .on_anim_complete(note_cover_landed)
        .shadow(sy, sb, Color::BLACK.alpha(sa))
        .border(1.0, Color::WHITE.alpha(0.12))
        .scale(if s.is_playing() { 1.0 } else { 0.94 })
        .motion(theme::GLIDE)
}

fn fs_meta(s: &Lyra, tr: &Track, width: f32, t: Theme) -> El {
    let (title, sub_font, gap) = if width < 360.0 {
        (theme::SECTION, theme::BODY, 3.0)
    } else if width >= 500.0 || (width >= 420.0 && s.fullscreen_layout == FullscreenLayout::Classic)
    {
        (theme::ALBUM_TITLE, theme::H3, 4.0)
    } else {
        (theme::SECTION, theme::H3, 4.0)
    };
    automix::handover(s, col().key("fs-meta"))
        .min_w(0.0)
        .gap(gap)
        .child(kit::title_with_explicit_marquee(
            s,
            MarqueeSlot::Fullscreen,
            &tr.title,
            title,
            Color::WHITE,
            7.0,
            tr.explicit,
            true,
            t,
        ))
        .child(fs_subtitle(s, tr, sub_font))
}

const FS_QUALITY_H: f32 = 20.0;

/// The stream quality, between the elapsed and the remaining time.
fn fs_quality(s: &Lyra, q: &StreamQuality, font: rune::TextStyle) -> El {
    let title = kit::format_stream_quality(q);
    let glyph = if q.is_lossless() {
        Some(&icons::WAVE)
    } else if q.is_dolby() {
        Some(&icons::DOLBY)
    } else {
        None
    };
    let open = s.quality_popover_open;
    let ink = Color::WHITE.alpha(if open { 1.0 } else { 0.60 });
    row()
        .key("fs-quality")
        .h(FS_QUALITY_H)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .radius(5.0)
        .continuous_corners()
        .fill(if open {
            Color::WHITE.alpha(0.16)
        } else {
            Color::TRANSPARENT
        })
        .role("button")
        .label(tr!("label.audio_quality_now", quality = title))
        .checked(open)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(Color::WHITE.alpha(0.12))
        .press(Color::WHITE.alpha(0.20))
        .motion(theme::SNAP)
        .on_press(|s: &mut Lyra| s.toggle_quality_popover())
        .child_opt(glyph.map(|i| ic(i, font.size + 0.5, ink)))
        .child(kit::label(title, font, ink))
}

fn fs_times(s: &Lyra, w: f32) -> El {
    let dur = s.progress.duration_ms();
    let (digits, label) = if s.fullscreen_layout == FullscreenLayout::Classic && w >= 340.0 {
        (theme::NUM, theme::SMALL_STRONG)
    } else {
        (theme::NUM_TINY, theme::TINY)
    };
    let ink = Color::WHITE.alpha(0.78);
    let el_live = s.progress.elapsed.get();
    let rem_live = s.progress.remaining.get();
    let elapsed = clock_sample(&el_live, dur, false);
    let remaining = clock_sample(&rem_live, dur, true);
    let times = pin_fill(row())
        .center_y()
        .child(clock_label("fs-elapsed", &elapsed, &s.progress.elapsed, ink).font(digits))
        .child(el().grow(1.0))
        .child(clock_label("fs-remaining", &remaining, &s.progress.remaining, ink).font(digits));
    // Pinned times keep the badge at the exact centre, however wide each time is.
    let badge = s.quality.as_ref().map(|q| fs_quality(s, q, label));
    el().key("fs-times")
        .w(w)
        .h(FS_QUALITY_H)
        .child(times)
        .child(automix::quality(s, badge, label))
}

fn fs_volume(s: &Lyra, vol_w: f32) -> El {
    row()
        .gap(8.0)
        .center_y()
        .child(volume_slider(
            s,
            vol_w,
            Color::WHITE.alpha(0.55),
            Color::WHITE.alpha(0.22),
            Color::WHITE.alpha(0.88),
            true,
        ))
        .child(ic(&icons::VOLUME, 14.0, Color::WHITE.alpha(0.65)))
}

const FS_BAR_H: f32 = TOP + 6.0;
const FS_META_H: f32 = 56.0;
const FS_PROGRESS_H: f32 = 18.0;
const FS_TIME_GAP: f32 = 2.0;

fn fs_play_side(s: &Lyra) -> f32 {
    match s.fullscreen_layout {
        FullscreenLayout::Classic => 56.0,
        FullscreenLayout::Immersive => 48.0,
    }
}

// The panel in a single-column window gets all the space the controls leave.
fn fs_controls_height(s: &Lyra, gap: f32) -> f32 {
    FS_PROGRESS_H + FS_TIME_GAP + FS_QUALITY_H + fs_play_side(s) + 20.0 + 2.0 * gap
}

fn fs_controls(s: &Lyra, w: f32, gap: f32) -> El {
    let (rail, volume) = match s.fullscreen_layout {
        FullscreenLayout::Classic => (5.5, (w * 0.56).clamp(164.0, 310.0)),
        FullscreenLayout::Immersive => (4.5, (w * 0.48).clamp(144.0, 260.0)),
    };
    let track = scrubber_track(
        s,
        "fs-progress",
        "fs-track",
        "fs-fill",
        FS_PROGRESS_H,
        rail,
        Color::WHITE.alpha(0.22),
        Color::WHITE.alpha(0.32),
        Color::WHITE.alpha(0.90),
    )
    .w(w);
    let progress = col()
        .w(w)
        .gap(FS_TIME_GAP)
        .child(track)
        .child(fs_times(s, w));
    col()
        .key("fs-controls")
        .w(w)
        .gap(gap)
        .items_center()
        .child(progress)
        .child(fs_transport(s, w))
        .child(fs_volume(s, volume))
}

/// Below this width the square cover moves into a header above the lyrics.
const FS_COLUMN_W: f32 = 780.0;
/// A tall window leaves too little space for the sleeve above the on-cover controls.
fn fs_halves(w: f32, h: f32) -> bool {
    w >= 900.0 && w >= h * 1.2
}

/// The panel area the large lyrics get when a full-screen panel is open.
pub(crate) fn fs_panel_box(s: &Lyra, w: f32, h: f32) -> (f32, f32) {
    match s.fullscreen_layout {
        FullscreenLayout::Immersive if fs_halves(w, h) => {
            let half = (w * 0.5).min(h * 1.2);
            let inset = (half * FS_PANEL_INSET).round();
            (
                (half - 2.0 * inset).min(1024.0).floor(),
                h - FS_BAR_H - (h * 0.035).clamp(16.0, 48.0),
            )
        }
        FullscreenLayout::Classic if w >= FS_COLUMN_W => {
            let stage_w = w.min(h * 2.0).min(2240.0);
            let space = (h * 0.02).clamp(10.0, 22.0).round();
            ((stage_w * 0.43).floor(), h - FS_BAR_H - space * 2.0)
        }
        _ => {
            let gap = (h * 0.02).clamp(10.0, 18.0).round();
            let control_gap = gap * 0.75;
            let controls_h = fs_controls_height(s, control_gap);
            let content_w = (w * 0.88).min(720.0).floor();
            let thumb = (h * 0.105).clamp(60.0, 96.0).round();
            let header_y = FS_BAR_H + gap * 0.5;
            let panel_y = header_y + thumb + gap;
            let control_y = h - gap * 1.5 - controls_h;
            (content_w, control_y - gap - panel_y)
        }
    }
}

pub fn fullscreen(
    s: &Lyra,
    w: f32,
    h: f32,
    chrome_lead: f32,
    chrome_trail: f32,
    scale: f32,
    t: Theme,
) -> El {
    // The fullscreen host stays mounted so a departing backdrop, top bar and stage children
    // can finish their own exit transitions. The root itself never fades, so it never opens a
    // full-window isolated `Kind::Layer` around `BackdropBlur` children.
    // Keep the wash in normal paint order so the matched cover can fly above it.
    let root = pin_fill(el().key("fullscreen")).transition(Transition::none());
    if !s.fullscreen {
        return root
            .child(fs_backdrop_host())
            .child(fs_stage_host(s, w, h))
            .inert()
            .a11y_hidden();
    }
    let top = fs_top_bar(s, chrome_lead, chrome_trail, t);
    let scrim = el()
        .key("fs-top-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), None)
        .h(FS_BAR_H * 2.0)
        .linear_gradient(
            PI,
            [(0.0, Color::BLACK.alpha(0.34)), (1.0, Color::TRANSPARENT)],
        )
        .transition(Transition::opacity())
        .transition_motion(FS_CHROME_IN, FS_CHROME_OUT)
        .raise()
        .inert()
        .a11y_hidden();
    let root = root.child(fullscreen_backdrop(s, w, h, t.reduced_motion));
    let Some(tr) = s.now.as_ref() else {
        let station = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
            .map(|session| fs_live(s, &session.station, w, h, t));
        return root
            .child(fs_stage_host(s, w, h))
            .child_opt(station)
            .child(scrim)
            .child(top);
    };
    let stage = match s.fullscreen_layout {
        FullscreenLayout::Immersive if fs_halves(w, h) => fs_immersive(s, tr, w, h, scale, t),
        FullscreenLayout::Classic if w >= FS_COLUMN_W => fs_classic(s, tr, w, h, scale, t),
        _ => fs_stack(s, tr, w, h, scale, t),
    };
    root.child(stage).child(scrim).child(top)
}

/// The empty counterpart of the active stage wrapper, kept mounted while fullscreen is closed
/// so its departing children animate instead of being cut off with their parent.
fn fs_stage_host(s: &Lyra, w: f32, h: f32) -> El {
    match s.fullscreen_layout {
        FullscreenLayout::Immersive if fs_halves(w, h) => {
            pin_fill(el().key("fs-immersive")).transition(Transition::none())
        }
        FullscreenLayout::Classic if w >= FS_COLUMN_W => {
            let space = (h * 0.02).clamp(10.0, 22.0).round();
            row()
                .key("fs-square")
                .pin(Some(0.0), Some(FS_BAR_H), Some(0.0), Some(space))
                .center()
                .transition(Transition::none())
        }
        _ => pin_fill(el().key("fs-stack")).transition(Transition::none()),
    }
}

/// In a narrow window the square shrinks into a header and makes room for the panel.
/// The controls stay mounted below both layouts so there is only one moving timeline.
fn fs_stack(s: &Lyra, tr: &Track, w: f32, h: f32, scale: f32, t: Theme) -> El {
    let open = s.fs_panel != Panel::None;
    let gap = (h * 0.02).clamp(10.0, 18.0).round();
    let control_gap = gap * 0.75;
    let controls_h = fs_controls_height(s, control_gap);
    let content_w = (w * 0.88).min(720.0).floor();
    let left = (w - content_w) * 0.5;
    let thumb = (h * 0.105).clamp(60.0, 96.0).round();
    let header_y = FS_BAR_H + gap * 0.5;
    let panel_y = header_y + thumb + gap;
    let under_cover = FS_META_H + controls_h + 2.0 * gap;
    let side = (w * 0.76)
        .min(h * 0.56)
        .min(h - FS_BAR_H - under_cover - gap * 3.0)
        .floor();
    let solo_y = ((h - side - under_cover) * 0.5).max(FS_BAR_H + gap).round();
    let (art, meta, control_w, control_y) = if open {
        let art = el()
            .key("fs-thumb")
            .absolute(left, header_y)
            .size(thumb, thumb)
            .child(fs_art(s, thumb, true, t));
        let width = content_w - thumb - 16.0;
        let meta = row()
            .key("fs-heading")
            .absolute(left + thumb + 16.0, header_y)
            .size(width, thumb)
            .center_y()
            .child(fs_meta(s, tr, width, t).w(width));
        (art, meta, content_w, h - gap * 1.5 - controls_h)
    } else {
        let art = fs_centred_cover(s, w * 0.5, solo_y, side, scale, t);
        let width = side.max(280.0);
        let y = solo_y + side + gap;
        let meta = row()
            .key("fs-caption")
            .absolute((w - width) * 0.5, y)
            .size(width, FS_META_H)
            .center_y()
            .child(fs_meta(s, tr, width, t).w(width));
        (art, meta, width, y + FS_META_H + gap)
    };
    pin_fill(el().key("fs-stack"))
        .transition(Transition::none())
        .child(art)
        .child(
            meta.transition(Transition::opacity())
                .transition_motion(fs_fade_in(), FS_FADE),
        )
        .child_opt(open.then(|| {
            let height = control_y - gap - panel_y;
            el().key("fs-panel-area")
                .absolute(left, panel_y)
                .size(content_w, height)
                .transition(Transition::opacity())
                .transition_motion(fs_panel_fade_in(s), FS_FADE)
                .child(fs_panel_view(s, content_w, height, t))
        }))
        .child(
            fs_controls(s, control_w, control_gap)
                .absolute((w - control_w) * 0.5, control_y)
                // Keep the width and the children's centres on the same spring.
                .motion(theme::SNAP),
        )
}

/// Classic keeps a separate square and a timeline aligned to its edges.
fn fs_classic(s: &Lyra, tr: &Track, w: f32, h: f32, scale: f32, t: Theme) -> El {
    let panel = s.fs_panel != Panel::None;
    // Give each half its own alignment. Bound the whole stage on ultrawide displays.
    let stage_w = w.min(h * 2.0).min(2240.0);
    let half = stage_w * 0.5;
    let space = (h * 0.02).clamp(10.0, 22.0).round();
    // Reserve the two metadata lines and the gaps above and below them.
    let under_cover = FS_META_H + fs_controls_height(s, space * 0.75) + space * 2.0;
    let max_side = h - FS_BAR_H - under_cover - space * 3.0;
    let target = if panel {
        (stage_w * 0.325).max(336.0).min(half - 80.0)
    } else {
        (w * 0.325).max(420.0)
    };
    let side = target
        .round()
        .min(max_side)
        .min(h * 0.56)
        .min(680.0)
        .floor();
    let column_w = side.max(280.0);
    let column = col()
        .key("fs-left")
        .w(column_w)
        .gap(space)
        .items_center()
        .child(fs_detail(s, fs_art(s, side, false, t), side * scale))
        .child(fs_meta(s, tr, column_w, t).w(column_w))
        .child(fs_controls(s, column_w, space * 0.75));
    // Centre the player as a whole when there is room to clear the top bar.
    let bottom = (h - FS_BAR_H - side - under_cover).clamp(space, FS_BAR_H);
    let player = row()
        .w(if panel { half } else { w })
        .pb(bottom - space)
        .center()
        .child(column);
    let stage = row()
        .key("fs-square")
        .pin(Some(0.0), Some(FS_BAR_H), Some(0.0), Some(space))
        .center()
        .transition(Transition::none())
        .child(player);
    if !panel {
        return stage;
    }
    // Lyrics begin just inside the right half. The two voices of a duet share its width.
    let panel_w = (stage_w * 0.43).floor();
    let inset = (stage_w * 0.013).round();
    let right = fs_panel_view(s, panel_w, h - FS_BAR_H - space * 2.0, t);
    stage.child(row().w(half).pl(inset).center_y().child(right))
}

/// Both tabs take the same path to and from the centred player. When one tab replaces the
/// other only the panel contents change. The cover, its backdrop and the controls stay put.
const FS_HALF_TIME: f32 = 0.18;
const FS_SLIDE: rune::Anim = Curve::tween_proportional(2.0 * FS_HALF_TIME, Easing::EASE_IN_OUT);
const FS_FADE: Curve = Curve::tween(FS_HALF_TIME, Easing::EASE_IN_OUT);
/// Backdrop fade-in/out curves synced to the cover flight. The exit stays opaque well past
/// 200 ms so the dark wash remains behind the returning sleeve all the way home.
const FS_BACKDROP_IN: rune::Curve = rune::Curve::tween(0.30, rune::Easing::EASE_OUT);
const FS_BACKDROP_OUT: rune::Spring = rune::Spring::new(0.56, 0.0);
const FS_CHROME_IN: rune::Spring = rune::Spring::new(0.30, 0.0);
const FS_CHROME_OUT: rune::Spring = rune::Spring::new(0.22, 0.0);
const FS_OPEN_SPRING: rune::Spring = rune::Spring::new(0.42, 0.05);
fn fs_fade_in() -> rune::Anim {
    FS_FADE.delay(FS_HALF_TIME)
}

fn fs_panel_fade_in(s: &Lyra) -> rune::Anim {
    if s.fullscreen_detail_at.is_some() {
        FS_FADE.delay(0.06)
    } else {
        fs_fade_in()
    }
}

/// Open/close flight uses a fluid spring; panel toggles inside an open fullscreen keep the
/// exact reversible half-time tween.
fn fs_cover_flight(s: &Lyra) -> rune::Anim {
    match s.fullscreen_layout {
        FullscreenLayout::Classic => theme::FLIGHT.into(),
        FullscreenLayout::Immersive => FS_OPEN_SPRING.into(),
    }
}

fn fs_art_flight(s: &Lyra) -> rune::Anim {
    match s.fullscreen_layout {
        FullscreenLayout::Classic => theme::FLIGHT.into(),
        FullscreenLayout::Immersive if s.fullscreen_detail_at.is_some() => FS_OPEN_SPRING.into(),
        FullscreenLayout::Immersive => FS_SLIDE,
    }
}

fn fs_centred_cover(s: &Lyra, mid: f32, top: f32, side: f32, scale: f32, t: Theme) -> El {
    el().key("fs-centred-cover")
        .absolute(mid - side * 0.5, top)
        .size(side, side)
        // The moving fade follows the square's edges on the way to the full sleeve.
        .clip_soft(0.0)
        .transition(Transition::none())
        .child(fs_detail(s, fs_art(s, side, false, t), side * scale))
}

// Fractions of the immersive stage's half-width. The panel keeps its mirrored
// margins while the artwork fades from 42% to 53%, just clear of the text at 54%.
const FS_PANEL_INSET: f32 = 0.08;
const FS_DISSOLVE_LEAD: f32 = 0.16;
const FS_DISSOLVE_OVERHANG: f32 = 0.06;

fn fs_immersive(s: &Lyra, tr: &Track, w: f32, h: f32, scale: f32, t: Theme) -> El {
    let open = s.fs_panel != Panel::None;
    let mid = w * 0.5;
    // Keep the two halves equally far from the middle, even when an ultrawide display
    // leaves more room than a square sleeve can fill.
    let half = mid.min(h * 1.2);
    let inset = (half * FS_PANEL_INSET).round();
    let sleeve_w = (half + inset).min(h * 1.08);
    let sleeve_y = (FS_BAR_H - h.min(sleeve_w) * 0.085).max(0.0).round();
    let sleeve_h = (h - sleeve_y).min(sleeve_w * 1.08).floor();

    // Share one live title, scrubber and transport between the two positions. They keep
    // their sizes and remain usable while the glass behind them fades in or out.
    let card_w = (half * 0.70)
        .min(sleeve_w * 0.76)
        .clamp(344.0, 632.0)
        .round();
    let pad = (card_w * 0.05).round();
    let inner = card_w - 2.0 * pad;
    let song_h = if inner >= 500.0 { FS_META_H } else { 50.0 };
    let card_h = 1.5 * pad + song_h + 10.0 + fs_controls_height(s, 8.0);
    let side = inner.min(h - FS_BAR_H - card_h - 16.0).floor();
    let top = ((h - side - card_h) * 0.5).max(FS_BAR_H).round();
    let (art, cx, cy) = if open {
        let x = mid + inset - sleeve_w;
        let sleeve = fs_sleeve(s, [x, sleeve_y, sleeve_w, sleeve_h], half, scale, t);
        let bottom = (h * 0.055)
            .clamp(22.0, 80.0)
            .max((h - sleeve_h - sleeve_y) * 0.5);
        (sleeve, mid - half * 0.5, h - bottom.round() - card_h)
    } else {
        let square = fs_centred_cover(s, mid, top, side, scale, t);
        (square, mid, top + side)
    };

    let glass_motion = if open { FS_FADE.into() } else { fs_fade_in() };
    let g = kit::over_art(s, t);
    let controls = col()
        .key("fs-left")
        .absolute(cx - card_w * 0.5, cy)
        .size(card_w, card_h)
        .px(pad)
        .py(pad * 0.75)
        .gap(10.0)
        .items_center()
        .frame_motion(FS_SLIDE)
        .transition(Transition::offset(0.0, 24.0).combined(Transition::opacity()))
        .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
        .child(
            glass(pin_fill(el().key("fs-glass")), 24.0, Tint::Bar, g)
                .opacity(if open { 1.0 } else { 0.0 })
                .opacity_motion(glass_motion)
                .a11y_hidden(),
        )
        .child(
            row()
                .w(inner)
                .h(song_h)
                .gap(8.0)
                .center_y()
                .child(fs_meta(s, tr, inner, t).grow(1.0).shrink())
                .child_opt(
                    s.favorite_action_available(tr)
                        .then(|| bar_favorite_btn_sized(s, tr, 32.0, 17.0, g)),
                ),
        )
        .child(fs_controls(s, inner, 8.0));

    let panel = open.then(|| {
        let panel_w = (half - 2.0 * inset).min(1024.0).floor();
        let panel_h = h - FS_BAR_H - (h * 0.035).clamp(16.0, 48.0);
        let x = mid + (half - panel_w) * 0.5;
        el().key("fs-panel-area")
            .absolute(x, FS_BAR_H)
            .size(panel_w, panel_h)
            .transition(Transition::offset(inset, 0.0).combined(Transition::opacity()))
            .transition_motion(FS_SLIDE, FS_SLIDE)
            .transition_opacity_motion(fs_panel_fade_in(s), FS_FADE)
            .child(fs_panel_view(s, panel_w, panel_h, t))
            .raise()
    });

    pin_fill(el().key("fs-immersive"))
        .transition(Transition::none())
        .child(art)
        .child(controls.raise())
        .child_opt(panel)
}

/// Shorten only the clip so the matched artwork keeps its crop and flight geometry.
fn fs_sleeve(s: &Lyra, [x, y, w, h]: [f32; 4], half: f32, scale: f32, t: Theme) -> El {
    let lead = (half * FS_DISSOLVE_LEAD).round();
    let overhang = (half * FS_DISSOLVE_OVERHANG).round();
    let clip_w = w - (half * FS_PANEL_INSET).round() + overhang;
    let cover = automix::cover(s, w, h, 0.0, false, "player-fs-sleeve", t)
        .key("fs-art")
        .matched(NP_ART)
        .matched_motion(fs_art_flight(s).completion(FS_LANDED_TOKEN))
        .on_anim_complete(note_cover_landed);
    el().key("fs-sleeve")
        .absolute(x, y)
        .size(clip_w, h)
        .transition(Transition::none())
        .clip_fade((x * 2.0).min(w * 0.14), y * 2.0, lead + overhang, h * 0.26)
        .child(fs_detail(s, cover, w.max(h) * scale))
}

fn fs_panel_view(s: &Lyra, panel_w: f32, panel_h: f32, t: Theme) -> El {
    let panel = if s.fs_panel == Panel::Queue {
        el().key("fs-queue")
            .w(panel_w)
            .h(panel_h)
            .clip_rounded(12.0)
            .child(
                kit::scroll_col("fs-queue-scroll", 32.0)
                    .h_full()
                    .child(playing_next_list(s, panel_w - 24.0, t, true)),
            )
    } else {
        super::lyrics::big(s, panel_w, panel_h, t.reduced_motion)
    };
    let (fade_in, fade_out) = theme::page_fade();
    el().key(format!("fs-panel-{:?}", s.fs_panel))
        .size(panel_w, panel_h)
        .transition(Transition::offset(0.0, 12.0).combined(Transition::opacity()))
        .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
        .transition_opacity_motion(fade_in, fade_out)
        .child(panel)
}

fn fs_top_bar(s: &Lyra, chrome_lead: f32, chrome_trail: f32, t: Theme) -> El {
    let ver = (
        chrome_lead.to_bits(),
        chrome_trail.to_bits(),
        s.fs_panel as u8,
        (
            s.lyrics_options_open,
            s.sing_along.enabled,
            s.status.sing_along_bypassed,
            s.bit_perfect_enabled(),
        ),
        s.accent,
        t.hair.to_bits(),
        t.glass.solid,
        t.glass_plain,
        s.now.as_ref().map(|tr| {
            (
                tr.id.as_str(),
                tr.title.as_str(),
                tr.artist.as_str(),
                tr.album.as_str(),
                tr.album_id.as_deref(),
                tr.artist_id.as_deref(),
                tr.in_library,
            )
        }),
    );
    memo("fs-top", (crate::i18n::revision(), ver), || {
        let g = kit::over_art(s, t);
        row()
            .pin(Some(0.0), Some(0.0), Some(0.0), None)
            .h(FS_BAR_H)
            .transition(Transition::opacity())
            .transition_motion(FS_CHROME_IN, FS_CHROME_OUT)
            // Keep the controls above the scrim while both retire.
            .raise()
            .paint_order(1)
            .pl((chrome_lead + 12.0).max(22.0))
            .pr((chrome_trail + 12.0).max(22.0))
            .center_y()
            .window_drag()
            .child(glass(
                el().key("fs-close")
                    .size(34.0, 34.0)
                    .center()
                    .hover_brightness(1.25)
                    .press_scale(0.94)
                    .motion(theme::SNAP)
                    .role("button")
                    .label(tr!("player.close_now_playing"))
                    .focusable(true)
                    .on_press(|s: &mut Lyra| s.fullscreen = false)
                    .child(ic(&icons::CHEVRON_DOWN, 18.0, Color::WHITE)),
                17.0,
                Tint::Button,
                g,
            ))
            .child(el().grow(1.0))
            .child(
                // Tabs last, so the options button can come and go without moving them.
                row()
                    .gap(8.0)
                    .center_y()
                    .child_opt(fs_actions(s, &g).map(|a| glass(a, 17.0, Tint::Button, g)))
                    .child(glass(fs_tabs(s), 17.0, Tint::Button, g)),
            )
    })
}

fn fs_tabs(s: &Lyra) -> El {
    let tab = |key: &str, label: &str, target: Panel| {
        let active = s.fs_panel == target;
        el().key(key)
            .h(28.0)
            .px(12.0)
            .center()
            .radius(14.0)
            .hover(if active {
                Color::TRANSPARENT
            } else {
                Color::WHITE.alpha(0.10)
            })
            .press(Color::WHITE.alpha(0.18))
            .role("tab")
            .label(label)
            .checked(active)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.toggle_fs_panel(target))
            .child_opt(
                active
                    .then(|| kit::sliding_pill("fs-tab-pill", 14.0).fill(Color::WHITE.alpha(0.18))),
            )
            .child(text(label).font(theme::SMALL_STRONG).color(if active {
                Color::WHITE
            } else {
                Color::WHITE.alpha(0.65)
            }))
    };
    row()
        .key("fs-tabs")
        .gap(2.0)
        .padding(3.0)
        .center_y()
        .child(tab("fs-tab-lyrics", tr!("label.lyrics"), Panel::Lyrics))
        .child(tab("fs-tab-queue", tr!("label.playing_next"), Panel::Queue))
}

/// The current song's buttons: lyrics options on the lyrics tab, and the track menu.
fn fs_actions(s: &Lyra, g: &Theme) -> Option<El> {
    let tr = s.now.as_ref()?;
    let ink = Color::WHITE.alpha(0.82);
    let over_art = |button: El| {
        button
            .hover(Color::WHITE.alpha(0.10))
            .press(Color::WHITE.alpha(0.18))
    };
    let target = MenuTarget::Track {
        track: Box::new(tr.clone()),
        playlist: None,
    };
    Some(
        row()
            .key("fs-actions")
            .gap(2.0)
            .padding(3.0)
            .center_y()
            .child_opt((s.fs_panel == Panel::Lyrics).then(|| {
                over_art(lyrics_options::button(
                    "fs-lyrics-options",
                    s,
                    ink,
                    g.accent_text,
                    *g,
                ))
            }))
            .child(over_art(menu::more_button(
                "fs-more".into(),
                tr!("label.track_options"),
                28.0,
                target,
                ink,
                *g,
            ))),
    )
}

fn fs_transport(s: &Lyra, width: f32) -> El {
    let play_side = fs_play_side(s);
    let (toggle_size, skip_size, play_size) = match s.fullscreen_layout {
        FullscreenLayout::Classic => (19.0, 28.0, 37.0),
        FullscreenLayout::Immersive if width >= 500.0 => (16.0, 25.0, 34.0),
        FullscreenLayout::Immersive => (16.0, 22.0, 30.0),
    };
    let in_station = s.queue.station().is_some();
    let playing = s.is_playing();
    let repeat = s.repeat();
    let (rep_icon, rep_label) = repeat_meta(repeat);
    let btn =
        |key: &str, icon_: &'static rune::Icon, sz: f32, active: Option<bool>, label: &str| {
            let on = active.unwrap_or(true);
            let e = button_box(key, sz + 18.0, sz + 18.0, 8.0, label)
                .hover(Color::WHITE.alpha(0.12))
                .press(Color::WHITE.alpha(0.20))
                .press_scale(0.92)
                .motion(theme::SNAP)
                .child(ic(
                    icon_,
                    sz,
                    if on {
                        Color::WHITE
                    } else {
                        Color::WHITE.alpha(0.60)
                    },
                ));
            if active == Some(true) {
                e.fill(Color::WHITE.alpha(0.14))
            } else {
                e
            }
        };
    let transport = match s.fullscreen_layout {
        FullscreenLayout::Classic => row()
            .w((width * 0.76).clamp(264.0, 392.0))
            .justify_between(),
        FullscreenLayout::Immersive => row().gap((width * 0.05).clamp(12.0, 30.0)),
    };
    transport
        .key("transport")
        .center_y()
        .child(
            btn(
                "shuffle",
                &icons::SHUFFLE,
                toggle_size,
                Some(s.queue.shuffle()),
                tr!("action.shuffle"),
            )
            .disabled(in_station)
            .opacity(if in_station { 0.4 } else { 1.0 })
            .on_press(|s: &mut Lyra| s.toggle_shuffle()),
        )
        .child(
            btn(
                "prev",
                &icons::PREV,
                skip_size,
                None,
                tr!("action.previous"),
            )
            .on_press(|s: &mut Lyra| s.prev()),
        )
        .child(play_pause_btn(
            "play-pause",
            playing,
            play_side,
            play_side,
            play_side * 0.5,
            play_size,
            Color::WHITE,
            Color::WHITE.alpha(0.14),
            Color::WHITE.alpha(0.22),
        ))
        .child(
            btn("next", &icons::NEXT, skip_size, None, tr!("action.next"))
                .on_press(|s: &mut Lyra| s.next()),
        )
        .child(
            btn(
                "repeat",
                rep_icon,
                toggle_size,
                Some(repeat != Repeat::Off),
                rep_label,
            )
            .disabled(in_station)
            .opacity(if in_station { 0.4 } else { 1.0 })
            .on_press(|s: &mut Lyra| s.cycle_repeat()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use rune::{Env, Runtime};

    fn fullscreen_player() -> Lyra {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.fullscreen = true;
        let now = Track {
            id: "t1".into(),
            title: "BOOMERAN".into(),
            artist: "Jaze".into(),
            album: "QNEPT: 0001 (Live Session)".into(),
            artist_id: Some("artist-2".into()),
            album_id: Some("album-0".into()),
            ..Default::default()
        };
        s.hydrate_song_favorites(std::iter::once(&now));
        s.now = Some(now);
        s
    }

    fn wash_coverage(rt: &Runtime<Lyra>) -> f32 {
        rt.elements()
            .iter()
            .filter_map(|e| e.key.as_deref())
            .filter(|key| key.starts_with("fs-wash-"))
            .filter_map(|key| rt.presented(key).map(|(_, opacity)| opacity))
            .fold(0.0, f32::max)
    }

    fn tap_key(rt: &mut Runtime<Lyra>, key: &str) {
        let [x, y, w, h] = rt
            .presented(key)
            .unwrap_or_else(|| panic!("missing {key}"))
            .0;
        rt.pointer_move(x + w * 0.5, y + h * 0.5);
        rt.pointer_down(x + w * 0.5, y + h * 0.5);
        rt.pointer_up(x + w * 0.5, y + h * 0.5);
    }

    /// How much of a shell region shows outside the wash, its opacity, whether this frame's
    /// wash is painted above it, and the wash opacity. A region under an opaque wash is fully
    /// the finished full screen, so its leak is zero.
    fn region_leak(rt: &Runtime<Lyra>, key: &str, w: f32, h: f32) -> (f32, f32, bool, f32) {
        let wash = wash_coverage(rt);
        let Some(([x, y, rw, rh], opacity)) = rt.presented(key) else {
            return (0.0, 0.0, false, wash);
        };
        if opacity <= 0.01 || x >= w || y >= h || x + rw <= 0.0 || y + rh <= 0.0 {
            return (0.0, 0.0, false, wash);
        }
        let under = wash > 0.001
            && rt.drawn_above(key).into_iter().any(|o| {
                o.color.is_some()
                    && o.rect[0] <= 0.5
                    && o.rect[1] <= 0.5
                    && o.rect[2] >= w - 0.5
                    && o.rect[3] >= h - 0.5
                    && (o.alpha - wash).abs() <= 0.03
            });
        let cover = if under { wash } else { 0.0 };
        (opacity * (1.0 - cover), opacity, under, wash)
    }

    fn wash_present(rt: &Runtime<Lyra>) -> bool {
        rt.elements()
            .iter()
            .any(|e| e.key.as_deref().is_some_and(|k| k.starts_with("fs-wash-")))
    }

    fn glass_blur(rt: &Runtime<Lyra>, key: &str) -> f32 {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .map_or(0.0, |e| e.backdrop_blur)
    }

    fn sample_regions(
        rt: &Runtime<Lyra>,
        expected: &[&str],
        (w, h): (f32, f32),
        last: &mut [f32],
        label: &str,
        step: &str,
        frame: usize,
    ) -> f32 {
        let wash = wash_coverage(rt);
        if label.contains("Overlaid") && rt.presented("sidebar").is_some() {
            assert!(
                glass_blur(rt, "sidebar") > 0.0,
                "{label}: overlay sidebar lost its frosted glass at {step} frame {frame}"
            );
        }
        if rt.presented("player").is_some() {
            assert!(
                glass_blur(rt, "player") > 0.0,
                "{label}: play bar lost its frosted glass at {step} frame {frame}"
            );
        }
        for (i, key) in expected.iter().enumerate() {
            let (leak, opacity, under, _) = region_leak(rt, key, w, h);
            if opacity > 0.05 && wash > 0.01 {
                assert!(
                    under,
                    "{label}: {key} outside wash at {step} frame {frame}: wash {wash}"
                );
            }
            assert!(
                (leak - last[i]).abs() <= 0.28,
                "{label}: {key} jumped at {step} frame {frame}: {} to {leak}",
                last[i]
            );
            if wash >= 0.99 {
                assert!(
                    leak <= 0.02,
                    "{label}: {key} visible over opaque wash at {step} frame {frame}: leak {leak}"
                );
            }
            last[i] = leak;
        }
        wash
    }

    #[test]
    fn immersive_sleeve_flies_both_ways_and_can_reverse_midway() {
        for bar in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
            let mut app = fullscreen_player();
            app.fullscreen = false;
            app.playbar_style = bar;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            let width = |rt: &Runtime<Lyra>, key| rt.presented(key).expect(key).0[2];
            let advance = |rt: &mut Runtime<Lyra>, frames| {
                for _ in 0..frames {
                    rt.frame(1.0 / 60.0);
                }
            };
            advance(&mut rt, 2);
            let small = width(&rt, "bar-cover");
            rt.click("bar-meta");
            advance(&mut rt, 5);
            let mid = width(&rt, "fs-art");
            assert!(mid > small && mid < 700.0, "{bar:?}: {mid}");
            // Runtime::click settles pending motion before dispatching the tap.
            let [x, y, w, h] = rt.presented("fs-close").unwrap().0;
            rt.pointer_down(x + w / 2.0, y + h / 2.0);
            rt.pointer_up(x + w / 2.0, y + h / 2.0);
            rt.frame(0.0);
            let reversed = width(&rt, "bar-cover");
            assert!((reversed - mid).abs() < 4.0, "{bar:?}: {mid} to {reversed}");
            advance(&mut rt, 50);
            assert!((width(&rt, "bar-cover") - small).abs() < 0.5);
            rt.click("bar-meta");
            let mut previous_width = small;
            let mut saw_scrim_overlap = false;
            for _ in 0..50 {
                rt.frame(1.0 / 60.0);
                let (Some((art, _)), Some((scrim, opacity))) =
                    (rt.presented("fs-art"), rt.presented("fs-top-scrim"))
                else {
                    continue;
                };
                let flying = (art[2] - previous_width).abs() > 0.5;
                previous_width = art[2];
                if flying && opacity > 0.05 && art[1] < scrim[1] + scrim[3] {
                    saw_scrim_overlap = true;
                    assert!(
                        rt.drawn_above("fs-art")
                            .iter()
                            .any(|surface| surface.rect == scrim && surface.color.is_none()),
                        "{bar:?}: top scrim did not cover the flying sleeve"
                    );
                    let close = rt.presented("fs-close").expect("close control").0;
                    assert!(
                        rt.drawn_above("fs-top-scrim")
                            .iter()
                            .any(|surface| surface.rect == close),
                        "{bar:?}: top scrim covered the close control"
                    );
                }
            }
            assert!(
                saw_scrim_overlap,
                "{bar:?}: sleeve did not fly under the scrim"
            );
            let big = width(&rt, "fs-art");
            assert!(big > 700.0);
            rt.click("fs-tab-queue");
            advance(&mut rt, 5);
            assert!(
                (width(&rt, "fs-art") - big).abs() < 0.5,
                "switching panels keeps the sleeve still"
            );
            rt.click("fs-close");
            advance(&mut rt, 5);
            let returning = width(&rt, "bar-cover");
            assert!(returning > small && returning < big);
            advance(&mut rt, 50);
            assert!((width(&rt, "bar-cover") - small).abs() < 0.5);
            assert!(rt.presented("fs-art").is_none());
        }
    }

    #[test]
    fn fullscreen_scrim_keeps_its_paint_order_on_repeated_closes() {
        let mut app = fullscreen_player();
        app.fullscreen = false;
        app.fullscreen_layout = FullscreenLayout::Immersive;
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.poll = Some(|s, t, tx| s.tick(t, tx));
        rt.frame(0.0);

        let rect_matches =
            |a: [f32; 4], b: [f32; 4]| a.into_iter().zip(b).all(|(a, b)| (a - b).abs() < 1.0);
        for page in [Page::Home, Page::Settings, Page::Home] {
            rt.update(|s, _| s.go(page));
            rt.frame(1.0 / 60.0);
            rt.click("np-art-btn");
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            assert!(rt.state.fullscreen);

            tap_key(&mut rt, "fs-close");
            let mut saw_cover_under_scrim = false;
            for _ in 0..12 {
                rt.frame(1.0 / 60.0);
                assert!(!rt.state.fullscreen);
                let (Some((scrim, scrim_opacity)), Some((close, close_opacity))) =
                    (rt.presented("fs-top-scrim"), rt.presented("fs-close"))
                else {
                    continue;
                };
                if scrim_opacity <= 0.05 || close_opacity <= 0.05 {
                    continue;
                }
                assert!(
                    rt.drawn_above("fs-top-scrim")
                        .iter()
                        .any(|surface| rect_matches(surface.rect, close)),
                    "{:?}: closing scrim covered the close control",
                    rt.state.page
                );
                if let Some((art, opacity)) = rt.presented("bar-cover")
                    && opacity > 0.05
                    && art[1] < scrim[1] + scrim[3]
                {
                    assert!(
                        rt.drawn_above("bar-cover").iter().any(|surface| {
                            surface.color.is_none() && rect_matches(surface.rect, scrim)
                        }),
                        "{:?}: the returning cover painted over the closing scrim",
                        rt.state.page
                    );
                    saw_cover_under_scrim = true;
                }
            }
            assert!(saw_cover_under_scrim, "no overlap during the close");
            for _ in 12..80 {
                rt.frame(1.0 / 60.0);
            }
            assert!(rt.presented("fs-top-scrim").is_none());
        }
    }

    #[test]
    fn immersive_lyrics_and_queue_share_one_reversible_transition() {
        fn tap(rt: &mut Runtime<Lyra>, tab: &str) {
            let (x, y) = rt.find(tab).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
        }
        let pose = |rt: &Runtime<Lyra>| {
            let art = rt.presented("fs-art").unwrap().0;
            let ([x, _, w, _], opacity) = rt.presented("play-pause").unwrap();
            assert!(opacity > 0.99, "controls remain visible throughout");
            [art[0], art[2], x + w * 0.5]
        };
        let mut s = fullscreen_player();
        s.status.state = lyra_core::PlayerState::Playing;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        let spread = pose(&rt);
        let [x, _, w, _] = rt.presented("fs-panel-area").unwrap().0;
        assert_eq!(spread[2], 360.0);
        assert_eq!(x + w * 0.5, 1080.0);
        assert_eq!(spread[0] + spread[1], x, "fade ends where the lyrics begin");

        for tab in ["fs-tab-lyrics", "fs-tab-queue"] {
            tap(&mut rt, tab);
            assert_eq!(rt.state.fs_panel, Panel::None);
            rt.frame(0.12);
            let closing = pose(&rt);
            assert!(closing[0] > spread[0] && closing[1] < spread[1]);
            assert!((360.0..720.0).contains(&closing[2]));
            rt.frame(0.40);
            let centred = pose(&rt);
            assert_eq!(centred[0] + centred[1] / 2.0, 720.0);
            assert_eq!(centred[2], 720.0);
            assert!(rt.presented("fs-panel-area").is_none());
            tap(&mut rt, tab);
            rt.frame(0.24);
            let opening = pose(&rt);
            for (before, after) in closing.into_iter().zip(opening) {
                assert!(
                    (before - after).abs() < 1.0,
                    "{tab}: {closing:?} vs {opening:?}"
                );
            }
            rt.frame(0.40);
            assert_eq!(pose(&rt), spread);
            if tab == "fs-tab-lyrics" {
                tap(&mut rt, "fs-tab-queue");
                rt.frame(0.10);
                assert_eq!(pose(&rt), spread, "tab switch leaves the player in place");
                rt.frame(0.40);
            }
        }

        tap(&mut rt, "fs-tab-queue");
        rt.frame(0.12);
        let midway = pose(&rt);
        tap(&mut rt, "fs-tab-lyrics");
        assert_eq!(
            pose(&rt),
            midway,
            "reversing starts at the visible position"
        );
        rt.frame(0.50);
        assert_eq!(pose(&rt), spread);
        assert!(rt.find("fs-panel-Lyrics").is_some());
        assert!(rt.presented("fs-panel-Queue").is_none());
    }

    #[test]
    fn immersive_sleeve_fades_before_the_panel_without_reframing_art() {
        for (w, h, uncapped_panel) in [
            (1024.0, 768.0, true),
            (1440.0, 900.0, true),
            (1920.0, 1080.0, true),
            (2560.0, 1080.0, false),
        ] {
            for panel in [Panel::Lyrics, Panel::Queue] {
                let mut s = fullscreen_player();
                s.fs_panel = panel;
                let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
                rt.frame(0.0);

                let sleeve = rt.presented("fs-sleeve").expect("fs-sleeve").0;
                let sleeve_right = sleeve[0] + sleeve[2];
                let panel_rect = rt.presented("fs-panel-area").expect("fs-panel-area").0;
                let controls = rt.presented("fs-left").expect("fs-left").0;
                let play = rt.presented("play-pause").expect("play-pause").0;

                let right_fade = rt
                    .instances()
                    .iter()
                    .filter(|i| {
                        (i.clip[0] - sleeve[0]).abs() < 0.5
                            && (i.clip[1] - sleeve[1]).abs() < 0.5
                            && (i.clip[2] - sleeve_right).abs() < 0.5
                            && (i.clip[3] - (sleeve[1] + sleeve[3])).abs() < 0.5
                    })
                    .map(|i| rune::render::unpack_fade(i.fade).0[2])
                    .find(|&fw| fw > 0.0)
                    .expect("fs-sleeve right-edge dissolve instance");

                let fade_start = sleeve_right - right_fade;
                let at = format!("{panel:?} at {w}x{h}");
                let art = rt.presented("fs-art").expect("fs-art").0;
                assert!((fade_start - w * 0.42).abs() < 1.0, "{at}: fade start");
                assert!((sleeve_right - w * 0.53).abs() < 1.0, "{at}: fade end");
                assert!(
                    (art[0] + art[2] - w * 0.54).abs() < 1.0,
                    "{at}: preserve the cover's original right edge"
                );
                assert!(panel_rect[0] > sleeve_right, "{at}: fade clears panel");

                // Controls and lyrics/queue centres remain symmetric at 25% and 75%.
                assert!(
                    ((controls[0] + controls[2] * 0.5) - w * 0.25).abs() < 1.0,
                    "{at}: controls centre"
                );
                assert!(
                    ((play[0] + play[2] * 0.5) - w * 0.25).abs() < 1.0,
                    "{at}: play button centre"
                );
                assert!(
                    ((panel_rect[0] + panel_rect[2] * 0.5) - w * 0.75).abs() < 1.0,
                    "{at}: panel centre"
                );

                if uncapped_panel {
                    assert!(
                        (panel_rect[0] - w * 0.54).abs() < 1.0,
                        "{at}: preserve the panel inset"
                    );
                    assert!(
                        panel_rect[2] > w * 0.41,
                        "{at}: panel width ({}) should reclaim symmetric space (~42%)",
                        panel_rect[2]
                    );
                } else {
                    assert!(
                        sleeve[0] > 0.0,
                        "{at}: ultrawide sleeve stays inset from left"
                    );
                    assert!(
                        (panel_rect[2] - 1024.0).abs() < 0.5,
                        "{at}: ultrawide panel caps cleanly at 1024"
                    );
                }
            }
        }
    }

    #[test]
    fn fullscreen_search_shortcuts_restore_glass_when_the_wash_leaves() {
        use rune::{Key, KeyEvent, Mods};

        for key in [
            KeyEvent {
                key: Key::Text("/".into()),
                mods: Mods::default(),
            },
            KeyEvent {
                key: Key::Command('f'),
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            },
        ] {
            let mut app = fullscreen_player();
            app.fullscreen = false;
            app.sidebar_open = true;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.on_key = Some(crate::keys::on_key);
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            rt.key(KeyEvent {
                key: Key::Text("f".into()),
                mods: Mods::default(),
            });
            for _ in 0..48 {
                rt.frame(1.0 / 60.0);
            }
            assert!(rt.state.fullscreen);
            assert!(wash_present(&rt));

            rt.key(key);
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
                if !wash_present(&rt) {
                    break;
                }
            }
            assert!(!wash_present(&rt), "the closing wash stayed mounted");
            assert!(!rt.state.fullscreen);
            assert_eq!(rt.state.page, Page::Search);
            rt.frame(1.0 / 60.0);
            rt.frame(1.0 / 60.0);
            assert!(
                glass_blur(&rt, "sidebar") > 0.0,
                "the sidebar stayed flat after the wash left"
            );
        }
    }

    #[test]
    fn fullscreen_whole_window_and_timers_are_consistent() {
        use crate::app::Appearance;
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Sidebar {
            Docked,
            Overlaid,
            Closed,
        }
        for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
            for layout in [FullscreenLayout::Immersive, FullscreenLayout::Classic] {
                for light in [false, true] {
                    for sidebar_mode in [Sidebar::Docked, Sidebar::Overlaid, Sidebar::Closed] {
                        let mut app = fullscreen_player();
                        app.sync = true;
                        app.status.state = lyra_core::PlayerState::Playing;
                        app.fullscreen = false;
                        app.playbar_style = style;
                        app.fullscreen_layout = layout;
                        app.appearance = if light {
                            Appearance::Light
                        } else {
                            Appearance::Dark
                        };
                        app.panel = Panel::Lyrics;
                        // Preview Rune's round controls regardless of the host desktop.
                        app.frame_launch.kde = false;
                        app.frame_preview = Some(41.0);
                        let size = match sidebar_mode {
                            Sidebar::Overlaid => (700.0, 800.0),
                            _ => (1440.0, 900.0),
                        };
                        match sidebar_mode {
                            Sidebar::Docked => {
                                app.sidebar_open = true;
                                app.sidebar_overlay = false;
                            }
                            Sidebar::Overlaid => {
                                app.sidebar_open = false;
                                app.sidebar_overlay = true;
                            }
                            Sidebar::Closed => {
                                app.sidebar_open = false;
                                app.sidebar_overlay = false;
                            }
                        }
                        let label = format!("{style:?} {layout:?} light={light} {sidebar_mode:?}");
                        let (w, h) = size;
                        let mut rt = Runtime::new(app, crate::ui::view, size, Env::default());
                        rt.poll = Some(|s, t, tx| s.tick(t, tx));
                        rt.frame(0.0);
                        rt.update(|s, tx| {
                            s.scroll_shade.snap(1.0);
                            tx.live_only();
                        });
                        for _ in 0..6 {
                            rt.frame(1.0 / 60.0);
                        }
                        let expected: Vec<&str> = match sidebar_mode {
                            Sidebar::Docked => vec![
                                "sidebar-head",
                                "sidebar-search-wrap",
                                "sidebar-body",
                                "nav-settings",
                                "sidebar",
                                "player",
                                "top-controls",
                                "inspector",
                            ],
                            Sidebar::Overlaid => vec![
                                "sidebar-head",
                                "sidebar-search-wrap",
                                "sidebar-body",
                                "nav-settings",
                                "sidebar",
                                "sidebar-scrim-fill",
                                "player",
                                "top-controls",
                                #[cfg(target_os = "linux")]
                                "caption-backdrop",
                            ],
                            Sidebar::Closed => vec!["player", "top-controls", "inspector"],
                        };
                        for key in &expected {
                            assert!(
                                rt.presented(key).is_some(),
                                "{label}: {key} missing before open"
                            );
                        }
                        let mut last: Vec<f32> = expected
                            .iter()
                            .map(|key| region_leak(&rt, key, w, h).0)
                            .collect();
                        assert!(last.iter().all(|&v| v > 0.5), "{label}: shell not visible");

                        // First opening, with poll wired so timers really run.
                        tap_key(&mut rt, "np-art-btn");
                        let mut opaque_at = None;
                        let mut unmounted_at = None;
                        for frame in 0..80 {
                            rt.frame(1.0 / 60.0);
                            let wash = sample_regions(
                                &rt,
                                &expected,
                                (w, h),
                                &mut last,
                                &label,
                                "open",
                                frame,
                            );
                            if sidebar_mode == Sidebar::Overlaid && rt.state.fullscreen {
                                for key in [
                                    "sidebar-scrim",
                                    "sidebar-scrim-top",
                                    "sidebar-scrim-left",
                                    "sidebar-scrim-bottom",
                                    "sidebar-scrim-fill",
                                ] {
                                    if let Some(e) = rt
                                        .elements()
                                        .into_iter()
                                        .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                                    {
                                        assert!(
                                            e.inert,
                                            "{label}: {key} not inert under fullscreen"
                                        );
                                    }
                                }
                            }
                            if wash >= 0.999 && opaque_at.is_none() {
                                opaque_at = Some(frame);
                            }
                            if wash >= 0.999 && expected.iter().all(|k| rt.presented(k).is_none()) {
                                unmounted_at = Some(frame);
                                break;
                            }
                        }
                        let opaque_at = opaque_at.expect("wash never became opaque");
                        let unmounted_at = unmounted_at.expect("shell never unmounted");
                        assert!(opaque_at <= 25, "{label}: opaque at {opaque_at}");
                        assert!(
                            unmounted_at <= opaque_at + 2,
                            "{label}: opaque {opaque_at}, unmounted {unmounted_at}"
                        );
                        for frame in 0..80 {
                            rt.frame(1.0 / 60.0);
                            if glass_blur(&rt, "fs-close") > 0.0 {
                                break;
                            }
                            assert!(frame < 79, "{label}: fullscreen glass stayed plain");
                        }
                        assert!(
                            glass_blur(&rt, "fs-close") > 0.0,
                            "{label}: fs-top glass did not blur after landing"
                        );

                        // Closing: sampled until at least 1 s after the click, timers ended.
                        let mut last: Vec<f32> = vec![0.0; expected.len()];
                        tap_key(&mut rt, "fs-close");
                        let mut wash_gone_at = None;
                        let mut blur_back_at = None;
                        for frame in 0..78 {
                            rt.frame(1.0 / 60.0);
                            let wash = wash_coverage(&rt);
                            if wash > 0.01 {
                                sample_regions(
                                    &rt,
                                    &expected,
                                    (w, h),
                                    &mut last,
                                    &label,
                                    "close",
                                    frame,
                                );
                            }
                            if !wash_present(&rt) && wash_gone_at.is_none() {
                                wash_gone_at = Some(frame);
                            }
                            if wash_gone_at.is_some()
                                && blur_back_at.is_none()
                                && glass_blur(&rt, "player") > 0.0
                                && (sidebar_mode == Sidebar::Closed
                                    || glass_blur(&rt, "sidebar") > 0.0)
                            {
                                blur_back_at = Some(frame);
                            }
                        }
                        let wash_gone_at = wash_gone_at.expect("closing wash never went away");
                        let blur_back_at =
                            blur_back_at.expect("glass never blurred after the wash went");
                        assert!(
                            blur_back_at <= wash_gone_at + 2,
                            "{label}: wash gone at {wash_gone_at}, glass blurred at {blur_back_at}"
                        );
                        assert!(!rt.state.fullscreen, "{label}: close did not end");
                        for key in &expected {
                            assert!(
                                rt.presented(key).is_some(),
                                "{label}: {key} missing after close"
                            );
                        }
                        if sidebar_mode != Sidebar::Closed {
                            assert!(
                                glass_blur(&rt, "sidebar") > 0.0,
                                "{label}: sidebar glass stayed plain after close"
                            );
                        }
                        assert!(
                            glass_blur(&rt, "player") > 0.0,
                            "{label}: play bar glass stayed plain after close"
                        );
                        if sidebar_mode != Sidebar::Overlaid {
                            assert!(
                                glass_blur(&rt, "inspector") > 0.0,
                                "{label}: inspector glass stayed plain after close"
                            );
                        }

                        // Reversing halfway never drops or raises a region under the wash.
                        let mut last: Vec<f32> = expected
                            .iter()
                            .map(|key| region_leak(&rt, key, w, h).0)
                            .collect();
                        tap_key(&mut rt, "np-art-btn");
                        for frame in 0..8 {
                            rt.frame(1.0 / 60.0);
                            sample_regions(
                                &rt,
                                &expected,
                                (w, h),
                                &mut last,
                                &label,
                                "reverse open",
                                frame,
                            );
                        }
                        assert!(
                            wash_coverage(&rt) < 0.95,
                            "{label}: reversal began after the wash covered"
                        );
                        tap_key(&mut rt, "fs-close");
                        for frame in 0..78 {
                            rt.frame(1.0 / 60.0);
                            let wash = wash_coverage(&rt);
                            if wash > 0.01 {
                                sample_regions(
                                    &rt,
                                    &expected,
                                    (w, h),
                                    &mut last,
                                    &label,
                                    "reverse close",
                                    frame,
                                );
                            }
                        }
                        assert!(!rt.state.fullscreen, "{label}: reversal did not end");

                        // A second full opening must cover and unmount the shell again.
                        let mut last: Vec<f32> = expected
                            .iter()
                            .map(|key| region_leak(&rt, key, w, h).0)
                            .collect();
                        tap_key(&mut rt, "np-art-btn");
                        let mut second_covered = false;
                        for frame in 0..80 {
                            rt.frame(1.0 / 60.0);
                            let wash = sample_regions(
                                &rt,
                                &expected,
                                (w, h),
                                &mut last,
                                &label,
                                "second open",
                                frame,
                            );
                            if wash >= 0.999 && expected.iter().all(|k| rt.presented(k).is_none()) {
                                second_covered = true;
                                break;
                            }
                        }
                        assert!(second_covered, "{label}: second open stayed mounted");
                        for frame in 0..80 {
                            rt.frame(1.0 / 60.0);
                            if glass_blur(&rt, "fs-close") > 0.0 {
                                break;
                            }
                            assert!(frame < 79, "{label}: second open glass stayed plain");
                        }
                        assert!(glass_blur(&rt, "fs-close") > 0.0);
                    }
                }
            }
        }

        // Finding 1: closing before the opening flight timer expires still blurs the
        // sidebar once it is closed.
        {
            let mut app = fullscreen_player();
            app.sync = true;
            app.status.state = lyra_core::PlayerState::Playing;
            app.fullscreen = false;
            app.sidebar_overlay = true;
            let mut rt = Runtime::new(app, crate::ui::view, (700.0, 800.0), Env::default());
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            for _ in 0..4 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "np-art-btn");
            for _ in 0..4 {
                rt.frame(1.0 / 60.0);
            }
            rt.update(|s, _| s.search_focused = true);
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
            }
            assert!(rt.find("content").is_none(), "finding 1 open did not cover");
            tap_key(&mut rt, "fs-close");
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
            assert!(!rt.state.fullscreen);
            assert!(
                glass_blur(&rt, "sidebar") > 0.0,
                "sidebar glass stayed plain after an early close"
            );
        }

        // Finding 4a: a song without artwork, open, pause, close, open again.
        {
            let mut app = fullscreen_player();
            app.sync = true;
            app.status.state = lyra_core::PlayerState::Playing;
            app.fullscreen = false;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            for _ in 0..6 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "np-art-btn");
            for _ in 0..30 {
                rt.frame(1.0 / 60.0);
            }
            rt.update(|s, _| s.status.state = lyra_core::PlayerState::Paused);
            for _ in 0..4 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "fs-close");
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "np-art-btn");
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            assert!(
                rt.state.fullscreen_covered,
                "paused re-open stayed uncovered"
            );
            assert!(
                rt.find("content").is_none(),
                "paused re-open kept the page mounted"
            );
        }

        // Finding 4a: the square MiniPlayer cached the same backdrop memo.
        {
            let mut app = fullscreen_player();
            app.sync = true;
            app.status.state = lyra_core::PlayerState::Playing;
            app.fullscreen = false;
            app.mini.active = true;
            app.mini.style = crate::ui::mini::MiniStyle::Square;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            for _ in 0..6 {
                rt.frame(1.0 / 60.0);
            }
            rt.update(|s, tx| {
                s.set_miniplayer(false, tx);
                s.open_fullscreen();
            });
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            assert!(
                rt.state.fullscreen_covered,
                "MiniPlayer re-open stayed uncovered"
            );
            assert!(
                rt.find("content").is_none(),
                "MiniPlayer re-open kept the page mounted"
            );
        }

        // Finding 4b: hiding the window during the opening flight cancels the completion.
        {
            let mut app = fullscreen_player();
            app.sync = true;
            app.status.state = lyra_core::PlayerState::Playing;
            app.fullscreen = false;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            for _ in 0..6 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "np-art-btn");
            rt.frame(1.0 / 60.0);
            rt.set_live_visible(false);
            rt.settle_all();
            rt.frame(1.0 / 60.0);
            rt.set_live_visible(true);
            for _ in 0..40 {
                rt.frame(1.0 / 60.0);
            }
            assert!(
                rt.find("content").is_none(),
                "hidden open kept the page mounted"
            );
        }

        // Reduced motion and a reversal before the wash covers still restore shell and glass.
        {
            let mut app = fullscreen_player();
            app.sync = true;
            app.status.state = lyra_core::PlayerState::Playing;
            app.fullscreen = false;
            app.reduce_motion = true;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            for _ in 0..6 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "np-art-btn");
            for _ in 0..45 {
                rt.frame(1.0 / 60.0);
            }
            assert!(
                rt.find("content").is_none(),
                "reduced motion kept the page mounted"
            );
            assert!(
                glass_blur(&rt, "fs-close") > 0.0,
                "reduced glass stayed plain"
            );
            tap_key(&mut rt, "fs-close");
            let mut wash_gone_at = None;
            let mut blur_back_at = None;
            for frame in 0..75 {
                rt.frame(1.0 / 60.0);
                if !wash_present(&rt) && wash_gone_at.is_none() {
                    wash_gone_at = Some(frame);
                }
                if wash_gone_at.is_some()
                    && blur_back_at.is_none()
                    && glass_blur(&rt, "sidebar") > 0.0
                {
                    blur_back_at = Some(frame);
                }
            }
            let wash_gone_at = wash_gone_at.expect("reduced wash never went away");
            let blur_back_at = blur_back_at.expect("reduced glass never blurred");
            assert!(
                blur_back_at <= wash_gone_at + 2,
                "reduced wash gone at {wash_gone_at}, glass blurred at {blur_back_at}"
            );
            assert!(!rt.state.fullscreen, "reduced close did not end");
            assert!(rt.find("content").is_some(), "reduced close lost the page");
            assert!(
                glass_blur(&rt, "sidebar") > 0.0,
                "reduced sidebar glass stayed plain"
            );
        }
        {
            let mut app = fullscreen_player();
            app.sync = true;
            app.status.state = lyra_core::PlayerState::Playing;
            app.fullscreen = false;
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.poll = Some(|s, t, tx| s.tick(t, tx));
            rt.frame(0.0);
            for _ in 0..6 {
                rt.frame(1.0 / 60.0);
            }
            tap_key(&mut rt, "np-art-btn");
            rt.frame(1.0 / 60.0);
            rt.frame(1.0 / 60.0);
            tap_key(&mut rt, "fs-close");
            let mut wash_gone_at = None;
            let mut blur_back_at = None;
            for frame in 0..90 {
                rt.frame(1.0 / 60.0);
                if !wash_present(&rt) && wash_gone_at.is_none() {
                    wash_gone_at = Some(frame);
                }
                if wash_gone_at.is_some()
                    && blur_back_at.is_none()
                    && glass_blur(&rt, "sidebar") > 0.0
                {
                    blur_back_at = Some(frame);
                }
            }
            let wash_gone_at = wash_gone_at.expect("fast reversal wash never went away");
            let blur_back_at = blur_back_at.expect("fast reversal glass never blurred");
            assert!(
                blur_back_at <= wash_gone_at + 2,
                "fast reversal wash gone at {wash_gone_at}, glass blurred at {blur_back_at}"
            );
            assert!(!rt.state.fullscreen, "fast reversal stayed fullscreen");
            assert!(rt.find("content").is_some(), "fast reversal lost the page");
            assert!(
                glass_blur(&rt, "sidebar") > 0.0,
                "fast reversal sidebar stayed plain"
            );
        }
    }

    #[test]
    fn fullscreen_defers_detail_until_open_flight_settles() {
        use crate::art::LARGE;
        let mut app = fullscreen_player();
        app.fullscreen = false;
        let art = lyra_core::Artwork {
            url_template: "mock://art/0/{w}x{h}".into(),
            width: 1000,
            height: 1000,
            ..Default::default()
        };
        app.now.as_mut().unwrap().artwork = Some(art.clone());
        app.want_art(Some(&art), LARGE);
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.016);
        assert_eq!(
            rt.state.art.get(Some(&art)).unwrap().px.size(),
            (LARGE, LARGE)
        );
        rt.click("bar-meta");
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.fullscreen);
        assert_eq!(
            rt.state.art.get(Some(&art)).unwrap().px.size().0,
            LARGE,
            "fullscreen detail must wait for the open flight to settle"
        );
        for frame in 0..50 {
            let t = 0.083 + f64::from(frame) * 0.02;
            rt.update(|s, tx| {
                if !s.tick(t, tx) {
                    tx.live_only();
                }
            });
            rt.frame(0.02);
        }
        assert_eq!(
            rt.state.art.get(Some(&art)).unwrap().px.size().0,
            1000,
            "fullscreen detail should load once settled"
        );
    }

    #[test]
    fn immersive_respects_reduced_motion_on_entry_and_exit() {
        let mut app = fullscreen_player();
        app.fullscreen = false;
        app.reduce_motion = true;
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        let bar = rt.presented("bar-cover").unwrap().0;
        rt.click("bar-meta");
        let opened = rt.presented("fs-art").unwrap().0;
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(opened, rt.presented("fs-art").unwrap().0);
        assert!(opened[2] > bar[2] * 10.0);
        rt.click("fs-close");
        assert_eq!(bar, rt.presented("bar-cover").unwrap().0);
    }

    #[test]
    fn immersive_requests_detail_for_the_physical_size_of_the_sleeve() {
        use crate::art::{LARGE, SMALL};
        for (scale, initial, expected) in
            [(1.0, LARGE, LARGE), (2.0, LARGE, 1000), (2.0, SMALL, 1000)]
        {
            let mut app = fullscreen_player();
            let art = lyra_core::Artwork {
                url_template: "mock://art/0/{w}x{h}".into(),
                width: 1000,
                height: 1000,
                ..Default::default()
            };
            app.now.as_mut().unwrap().artwork = Some(art.clone());
            app.want_art(Some(&art), initial);
            let mut rt = Runtime::new(app, crate::ui::view, (900.0, 520.0), Env::new(true, scale));
            rt.frame(0.0);
            rt.frame(0.016);
            rt.frame(0.016);
            let px = &rt.state.art.get(Some(&art)).unwrap().px;
            assert_eq!(px.size(), (expected, expected));
        }
    }

    #[test]
    fn now_playing_controls_stay_on_screen_clear_of_the_lyrics() {
        for (w, h) in [
            (560.0, 700.0),
            (899.0, 700.0),
            (900.0, 520.0),
            (900.0, 1000.0),
            (1280.0, 1040.0),
            (1440.0, 900.0),
            (3440.0, 1440.0),
        ] {
            for panel in [Panel::None, Panel::Lyrics, Panel::Queue] {
                let mut s = fullscreen_player();
                s.fs_panel = panel;
                let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
                // The pointer is nowhere near them.
                rt.pointer_move(w - 4.0, h - 4.0);
                for _ in 0..90 {
                    rt.frame(1.0 / 60.0);
                }
                let at = format!("{panel:?} in {w}x{h}");
                for key in [
                    "play-pause",
                    "fs-progress",
                    "vol-hit",
                    "fs-tab-lyrics",
                    "fs-more",
                    "fs-close",
                ] {
                    let ([x, y, bw, bh], opacity) = rt.presented(key).expect(key);
                    assert!(opacity > 0.99, "{key} of {at} is visible");
                    assert!(
                        x >= 0.0 && y >= 0.0 && x + bw <= w && y + bh <= h,
                        "{key} of {at} is inside"
                    );
                }
                let Some((view, _)) = rt.presented(&format!("fs-panel-{panel:?}")) else {
                    assert_eq!(panel, Panel::None);
                    continue;
                };
                assert!(view[1] + view[3] <= h + 0.5, "{at}: {view:?}");
                let play = rt.presented("play-pause").unwrap().0;
                let beside = play[0] + play[2] <= view[0];
                assert!(beside || play[1] >= view[1] + view[3], "{at}");
                assert_eq!(beside, fs_halves(w, h), "{at}");
                if beside {
                    let [_, y, width, height] = rt.presented("fs-art").unwrap().0;
                    let controls = rt.presented("fs-left").unwrap().0;
                    assert!(
                        (0.9..=1.12).contains(&(width / height)),
                        "{at}: excessive crop"
                    );
                    assert!(controls[1] < y + height, "{at}: controls below the sleeve");
                    assert!(
                        controls[0] + controls[2] < view[0],
                        "{at}: controls cover the panel"
                    );
                    let middle = play[0] + play[2] * 0.5;
                    assert!(
                        (middle - w * 0.25).abs() < 1.0,
                        "{at}: centred on the cover"
                    );
                }
            }
        }
    }

    #[test]
    fn dismissing_a_narrow_fullscreen_panel_enlarges_the_cover() {
        type Dismiss = fn(&mut Runtime<Lyra>);
        let escape: Dismiss = |rt| {
            rt.key(rune::KeyEvent {
                key: rune::Key::Escape,
                mods: rune::Mods::default(),
            });
        };
        let dismissals: [(Panel, Dismiss); 4] = [
            (Panel::Lyrics, escape),
            (Panel::Lyrics, |rt| rt.click("fs-tab-lyrics")),
            (Panel::Queue, escape),
            (Panel::Queue, |rt| rt.click("fs-tab-queue")),
        ];
        for (w, h) in [(560.0, 520.0), (700.0, 800.0), (560.0, 1000.0)] {
            for layout in [FullscreenLayout::Immersive, FullscreenLayout::Classic] {
                for (panel, dismiss) in dismissals {
                    let mut s = fullscreen_player();
                    s.fullscreen_layout = layout;
                    s.fs_panel = panel;
                    let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
                    rt.on_key = Some(crate::keys::on_key);
                    rt.frame(0.0);
                    let thumbnail = rt.presented("fs-art").unwrap().0;

                    dismiss(&mut rt);
                    rt.frame(0.12);
                    for key in ["fs-progress", "play-pause"] {
                        let ([x, _, width, _], opacity) = rt.presented(key).unwrap();
                        assert!(opacity > 0.99, "{layout:?} lost {key} during dismissal");
                        let centre = x + width * 0.5;
                        assert!(
                            (centre - w * 0.5).abs() < 1.0,
                            "{key} moved to {centre} in {w}"
                        );
                        let count = rt
                            .elements()
                            .iter()
                            .filter(|e| e.key.as_deref() == Some(key))
                            .count();
                        assert_eq!(count, 1, "{layout:?} drew two copies of {key}");
                    }
                    for _ in 0..90 {
                        rt.frame(1.0 / 60.0);
                    }
                    assert!(rt.state.fullscreen);
                    assert_eq!(rt.state.fs_panel, Panel::None);
                    assert!(rt.find(&format!("fs-panel-{panel:?}")).is_none());

                    let [x, y, art_w, art_h] = rt.presented("fs-art").unwrap().0;
                    assert!(art_w >= thumbnail[2] * 2.0, "{layout:?} at {w}x{h}");
                    if h >= 800.0 {
                        assert!(art_w > w * 0.5, "{layout:?} at {w}x{h}");
                    }
                    assert!((art_w - art_h).abs() < 1.0);
                    assert!((x + art_w * 0.5 - w * 0.5).abs() < 1.0);
                    let controls = rt.presented("play-pause").unwrap().0;
                    assert!(controls[1] >= y + art_h);
                    assert!(controls[1] + controls[3] <= h);
                }
            }
        }
    }

    #[test]
    fn fullscreen_lyrics_request_display_awake_until_dismissed() {
        let mut s = fullscreen_player();
        s.sync = false;
        s.fs_panel = Panel::None;
        let mut rt = Runtime::new(
            s,
            |s, cx| {
                let awake = cx.keep_awake();
                crate::ui::view(s, cx).child(
                    el().key(if awake {
                        "display-awake"
                    } else {
                        "display-idle"
                    })
                    .size(1.0, 1.0)
                    .a11y_hidden(),
                )
            },
            (700.0, 800.0),
            Env::default(),
        );
        rt.poll = Some(|s, _, tx| {
            s.sync_desktop(tx);
            false
        });
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        assert!(rt.find("display-idle").is_some());

        rt.click("fs-tab-lyrics");
        rt.frame(0.1);
        assert!(rt.find("display-awake").is_some());

        rt.click("fs-tab-lyrics");
        rt.frame(0.1);
        assert!(rt.find("display-idle").is_some());

        rt.click("fs-tab-lyrics");
        rt.frame(0.1);
        assert!(rt.find("display-awake").is_some());

        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.1);
        assert!(rt.find("display-idle").is_some());
    }

    #[test]
    fn classic_now_playing_restores_square_art_and_separate_controls() {
        for panel in [Panel::None, Panel::Lyrics, Panel::Queue] {
            let mut s = fullscreen_player();
            s.fullscreen_layout = FullscreenLayout::Classic;
            s.fs_panel = panel;
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
            let art = rt.presented("fs-art").unwrap().0;
            let controls = rt.presented("play-pause").unwrap().0;
            assert!((art[2] - art[3]).abs() < 1.0, "{panel:?}: {art:?}");
            let centre = if panel == Panel::None { 720.0 } else { 360.0 };
            assert!((art[0] + art[2] * 0.5 - centre).abs() < 1.0);
            let progress = rt.presented("fs-progress").unwrap().0;
            assert_eq!(progress[2], 468.0);
            assert!((progress[0] + progress[2] * 0.5 - centre).abs() < 1.0);
            assert!(art[2] > 435.0 && art[2] <= progress[2]);
            assert_eq!(controls[2], 56.0);
            assert!((controls[0] + controls[2] * 0.5 - centre).abs() < 1.0);
            assert!(controls[1] >= art[1] + art[3]);
            assert!(controls[1] + controls[3] <= 900.0);
            if panel != Panel::None {
                let view = rt.presented(&format!("fs-panel-{panel:?}")).unwrap().0;
                assert!((view[0] - 739.0).abs() < 1.0);
                assert!(view[2] <= 620.5);
                assert!(view[1] + view[3] <= 900.0);
            }
        }
    }

    #[test]
    fn now_playing_artist_link_opens_the_artist_and_leaves_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));
    }

    #[test]
    fn now_playing_album_link_opens_the_album_and_leaves_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-album-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn now_playing_more_button_opens_the_track_menu() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        let menu = rt.state.menu.as_ref().expect("track menu opened");
        assert_eq!(menu.anchor, "fs-more");
        assert!(matches!(menu.target, MenuTarget::Track { .. }));
    }

    #[test]
    fn now_playing_menu_album_entry_leaves_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-album");
        rt.frame(0.1);
        assert!(rt.state.menu.is_none());
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn now_playing_menu_add_to_playlist_mounts_over_fullscreen() {
        let mut s = fullscreen_player();
        s.boot();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-add");
        rt.frame(0.1);
        assert!(rt.state.add_playlist.is_some());
        assert!(
            rt.find("add-pl").is_some(),
            "Add to Playlist menu shows in full screen"
        );
        assert!(rt.state.fullscreen);
    }

    #[test]
    fn now_playing_new_playlist_leaves_fullscreen_for_its_sheet() {
        let mut s = fullscreen_player();
        s.boot();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-add");
        rt.frame(0.1);
        rt.click("add-pl-new");
        rt.frame(0.1);
        assert!(rt.state.new_playlist.is_some());
        assert!(!rt.state.fullscreen);
        assert!(rt.find("new-playlist-name").is_some());
    }

    #[test]
    fn now_playing_menu_info_sheet_mounts_over_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-info");
        rt.frame(0.1);
        assert!(rt.state.info_sheet.is_some());
        assert!(
            rt.find("info-sheet").is_some(),
            "Get Info shows in full screen"
        );
        assert!(rt.state.fullscreen);
    }

    #[test]
    fn now_playing_subtitle_without_catalog_ids_is_plain_text() {
        let mut s = fullscreen_player();
        let tr = s.now.as_mut().unwrap();
        tr.artist_id = None;
        tr.album_id = None;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-subtitle").is_some());
        assert!(rt.find("fs-artist-link").is_none());
        assert!(rt.find("fs-album-link").is_none());
    }

    #[test]
    fn compact_now_playing_keeps_the_more_button_and_links() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (700.0, 800.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        assert!(rt.state.menu.is_some());
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.2);
        assert!(rt.state.menu.is_none());
        rt.click("fs-artist-link");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));
    }

    #[test]
    fn now_playing_tabs_stay_put_and_the_song_buttons_have_even_margins() {
        let mut s = fullscreen_player();
        s.fs_panel = Panel::Lyrics;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        let rect = |rt: &Runtime<Lyra>, key: &str| rt.presented(key).unwrap().0;
        let tabs = rect(&rt, "fs-tabs");
        let group = rect(&rt, "fs-actions");
        let options = rect(&rt, "fs-lyrics-options");
        let more = rect(&rt, "fs-more");
        assert_eq!(options[2], more[2]);
        let left = options[0] - group[0];
        let right = group[0] + group[2] - more[0] - more[2];
        assert!((left - right).abs() < 0.5, "{left} and {right}");

        rt.click("fs-tab-queue");
        rt.frame(0.5);
        assert!(rt.find("fs-lyrics-options").is_none());
        assert_eq!(rect(&rt, "fs-tabs"), tabs);
    }

    #[test]
    fn now_playing_without_a_song_has_no_more_button() {
        let mut s = fullscreen_player();
        s.now = None;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-tabs").is_some());
        assert!(rt.find("fs-more").is_none());
    }

    #[test]
    fn now_playing_station_keeps_its_subtitle_and_allows_track_station_queueing() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.go(Page::Radio);
        s.play_station("ra.pop");
        assert!(s.queue.station().is_some_and(|st| !st.station.is_stream()));
        s.fullscreen = true;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-artist-link").is_none());
        assert!(rt.find("fs-album-link").is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Station · Pop Station")),
            "the subtitle names the station"
        );

        rt.click("fs-more");
        rt.frame(0.1);
        let disabled = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} is in the menu"))
                .disabled
        };
        // Track stations allow Play Next / Play Last ahead of station tracks (Issue #39).
        assert!(!disabled(&rt, "menu-next"));
        assert!(!disabled(&rt, "menu-last"));
        assert!(!disabled(&rt, "menu-info"));

        // Live stream stations still disable queueing.
        let mut live = Lyra::new(Backend::mock(), Saved::default());
        live.sync = true;
        live.go(Page::Radio);
        live.queue.set_station(
            crate::station::StationSession {
                station: lyra_core::Station {
                    id: "ra.am1".into(),
                    name: "Apple Music 1".into(),
                    is_live: true,
                    format: lyra_core::StationFormat::Stream,
                    ..Default::default()
                },
                generation: 99,
                next_offset: 0,
                has_more: false,
                loading: false,
            },
            Vec::new(),
        );
        assert!(live.queue.is_live_station());
        live.now = Some(lyra_core::Track {
            id: "t-live".into(),
            title: "Live Track".into(),
            artist: "Host".into(),
            ..Default::default()
        });
        live.fullscreen = true;
        let mut rt_live = Runtime::new(live, crate::ui::view, (1440.0, 900.0), Env::default());
        rt_live.frame(0.0);
        rt_live.click("fs-more");
        rt_live.frame(0.1);
        assert!(disabled(&rt_live, "menu-next"));
        assert!(disabled(&rt_live, "menu-last"));
    }

    #[test]
    fn escape_closes_the_menu_before_now_playing() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        assert!(rt.state.menu.is_some());

        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.2);
        assert!(rt.state.menu.is_none());
        assert!(rt.find("menu-items").is_none());
        assert!(rt.state.fullscreen);
        assert_eq!(rt.state.fs_panel, Panel::Lyrics);
    }

    #[test]
    fn sound_popovers_mount_over_fullscreen() {
        let mut s = fullscreen_player();
        s.toggle_output_picker();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(
            rt.find("output-popover").is_some(),
            "Audio Output shows in full screen"
        );
        assert!(rt.state.fullscreen);

        let mut s = fullscreen_player();
        s.open_equalizer();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(
            rt.find("eq-sheet").is_some(),
            "Equalizer shows in full screen"
        );
        assert!(rt.state.fullscreen);
    }

    #[test]
    fn fullscreen_queue_renders_upcoming_refs_and_memoized_chrome() {
        let mut s = fullscreen_player();
        s.fs_panel = Panel::Queue;
        let tracks: Vec<Track> = (0..5)
            .map(|i| Track {
                id: format!("t{i}"),
                title: format!("Song {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                ..Default::default()
            })
            .collect();
        s.play_tracks(tracks, crate::queue::Start::Track(0));
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-backdrop").is_some());
        assert!(rt.find("fs-top").is_some());
        assert!(rt.find("q-t1-0").is_some());
        assert!(rt.find("q-t4-3").is_some());
    }

    fn assert_song_subtitle(rt: &Runtime<Lyra>, key: &str) {
        let path = format!("/{key}/");
        let labels: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting && e.path.contains(&path))
            .filter_map(|e| e.text)
            .collect();
        assert_eq!(labels, ["Jaze", "·", "QNEPT: 0001 (Live Session)"]);
    }

    #[test]
    fn bar_artist_and_album_links_open_pages_without_fullscreen() {
        let mut s = fullscreen_player();
        s.fullscreen = false;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert_song_subtitle(&rt, "bar-subtitle");
        rt.click("bar-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));

        rt.click("bar-album-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn fullscreen_subtitle_uses_middle_dot() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        assert_song_subtitle(&rt, "fs-subtitle");
    }

    #[test]
    fn bar_artist_link_resolves_catalog_track_missing_artist_id() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        // Mock catalog track 170000000000 belongs to artist-0 / album-0, but simulate a
        // library playlist track whose artist_id and album_id were omitted by Apple.
        s.now = Some(Track {
            id: "170000000000".into(),
            title: "Signal".into(),
            artist: "Neon Tides".into(),
            album: "Midnight Arcade".into(),
            artist_id: None,
            album_id: None,
            ..Default::default()
        });
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("bar-artist-link").is_some());
        rt.click("bar-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));
        assert_eq!(
            rt.state.now.as_ref().and_then(|t| t.artist_id.as_deref()),
            Some("artist-0")
        );
    }

    #[test]
    fn bar_favorite_toggles_catalog_and_library_tracks_and_hides_on_narrow_bars() {
        let mut s = fullscreen_player();
        s.fullscreen = false;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let fav_btn = |rt: &Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("bar-favorite") && !e.exiting)
        };
        let idle = fav_btn(&rt).expect("bar-favorite mounted for catalog track");
        assert_eq!(idle.label.as_deref(), Some("Favourite"));

        rt.click("bar-favorite");
        rt.frame(0.1);
        assert!(
            rt.state.is_favorite(rt.state.now.as_ref().unwrap()),
            "clicking bar-favorite should add the favorite"
        );
        let active = fav_btn(&rt).expect("bar-favorite mounted when favourited");
        assert_eq!(active.label.as_deref(), Some("Remove from Favourites"));

        rt.click("bar-favorite");
        rt.frame(0.1);
        assert!(
            !rt.state.is_favorite(rt.state.now.as_ref().unwrap()),
            "clicking the active heart should remove the favorite"
        );
        let idle = fav_btn(&rt).expect("bar-favorite remains mounted");
        assert_eq!(idle.label.as_deref(), Some("Favourite"));

        // Library-only uploads use the library-songs rating resource and keep the control.
        rt.update(|s, _| {
            if let Some(now) = s.now.as_mut() {
                now.id = "i.upload123".into();
            }
            let now = s.now.clone().expect("current track");
            s.hydrate_song_favorites(std::iter::once(&now));
        });
        rt.frame(0.1);
        assert!(fav_btn(&rt).is_some());

        // Restore a catalog track and verify the quick heart hides cleanly at narrow widths.
        rt.update(|s, _| {
            if let Some(now) = s.now.as_mut() {
                now.id = "t1".into();
            }
        });
        let mut narrow = Runtime::new(rt.state, crate::ui::view, (640.0, 600.0), Env::default());
        narrow.frame(0.0);
        assert!(narrow.find("bar-favorite").is_none());
    }

    #[test]
    fn bar_menu_offers_suggest_less_and_click_runs_it() {
        let mut s = fullscreen_player();
        s.fullscreen = false;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("bar-more");
        rt.frame(0.1);
        assert!(rt.find("menu-suggest-less").is_some());
        rt.click("menu-suggest-less");
        rt.frame(0.1);
        let now = rt.state.now.clone().expect("current song");
        assert_eq!(
            rt.state.favorite_state(&now),
            lyra_core::FavoriteState::NotFavorite
        );
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("fewer"))
        );
    }

    #[test]
    fn bar_artwork_has_uniform_concentric_frame_inset() {
        use rune::{Env, Runtime};

        assert_eq!(BAR_R, PANEL_R);
        assert_eq!(BAR_R - BAR_ART_R, BAR_ART_INSET);
        assert_eq!(BAR_ART_SIDE, BAR_H - 2.0 * BAR_ART_INSET);

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.load_album("album-0");
        app.play_album("album-0", crate::queue::Start::Track(1));
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let elems = rt.elements();
        let bar = elems
            .iter()
            .find(|e| e.key.as_deref() == Some("player"))
            .expect("player bar");
        let art = elems
            .iter()
            .find(|e| e.key.as_deref() == Some("np-art-btn"))
            .expect("np-art-btn");

        let left_gap = art.rect[0] - bar.rect[0];
        let top_gap = art.rect[1] - bar.rect[1];
        let bottom_gap = (bar.rect[1] + bar.rect[3]) - (art.rect[1] + art.rect[3]);
        assert!(
            (left_gap - BAR_ART_INSET).abs() < 0.5,
            "left gap {left_gap} != {BAR_ART_INSET}"
        );
        assert!(
            (top_gap - BAR_ART_INSET).abs() < 0.5,
            "top gap {top_gap} != {BAR_ART_INSET}"
        );
        assert!(
            (bottom_gap - BAR_ART_INSET).abs() < 0.5,
            "bottom gap {bottom_gap} != {BAR_ART_INSET}"
        );
        assert!((art.rect[2] - BAR_ART_SIDE).abs() < 0.5);
        assert!((art.rect[3] - BAR_ART_SIDE).abs() < 0.5);

        let mask = floating_bottom_mask(238.0, 0.0, Theme::resolve(true, 1.0, Default::default()));
        let _ = mask;
    }

    #[test]
    fn full_screen_quality_sits_centred_between_the_times() {
        let rect = |rt: &Runtime<Lyra>, key: &str| rt.presented(key).unwrap().0;
        for (w, h) in [
            (1440.0, 900.0),
            (1024.0, 700.0),
            (700.0, 800.0),
            (420.0, 640.0),
        ] {
            let mut s = fullscreen_player();
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(192_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
            let [x, y, bw, bh] = rect(&rt, "fs-quality");
            let [tx, ty, tw, th] = rect(&rt, "fs-times");
            assert!(
                (x + bw / 2.0 - tx - tw / 2.0).abs() < 1.0,
                "centred at {w}x{h}"
            );
            assert!(
                (y + bh / 2.0 - ty - th / 2.0).abs() < 1.0,
                "in line at {w}x{h}"
            );
            let [ex, _, ew, _] = rect(&rt, "fs-elapsed");
            let [rx, ..] = rect(&rt, "fs-remaining");
            assert!(ex + ew < x && x + bw < rx, "clear of the times at {w}x{h}");
            rt.click("fs-quality");
            assert!(rt.state.quality_popover_open);
        }
    }

    #[test]
    fn macos_playbar_renders_cleanly_across_widths_with_clickable_quality_and_no_circle_play() {
        let intersects = |a: [f32; 4], b: [f32; 4]| {
            a[0] + 0.5 < b[0] + b[2]
                && b[0] + 0.5 < a[0] + a[2]
                && a[1] + 0.5 < b[1] + b[3]
                && b[1] + 0.5 < a[1] + a[3]
        };

        for (w, h, expect_quality) in [
            (1440.0, 900.0, true),
            (800.0, 600.0, true),
            (560.0, 520.0, false),
        ] {
            let mut s = fullscreen_player();
            s.fullscreen = false;
            s.playbar_style = PlaybarStyle::MacOs;
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(96_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            s.progress.sync(72_000.0, 215_000.0, false, 0.0);

            let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
            rt.frame(0.0);
            rt.frame(0.2);

            let elems = rt.elements();
            let find_rect = |key: &str| {
                elems
                    .iter()
                    .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                    .unwrap_or_else(|| panic!("{key} missing at {w}x{h}"))
                    .rect
            };

            let bar_r = find_rect("player");
            assert!(
                (bar_r[3] - TAHOE_BAR_H).abs() < 0.5,
                "Tahoe bar height at {w}x{h}: {bar_r:?}"
            );
            assert!(
                ((bar_r[1] + bar_r[3]) - (h - INSET)).abs() < 0.5,
                "Tahoe bar should float INSET above bottom at {w}x{h}: {bar_r:?}"
            );
            if w >= 1440.0 {
                assert!(
                    (bar_r[2] - TAHOE_MAX_W).abs() < 0.5,
                    "Tahoe bar should center at max width {TAHOE_MAX_W} on wide windows: {bar_r:?}"
                );
            }

            let left_r = find_rect("bar-centre");
            let now_r = find_rect("bar-now");
            let right_r = find_rect("bar-right");
            assert!(!intersects(left_r, now_r), "left/now overlap at {w}x{h}");
            assert!(!intersects(now_r, right_r), "now/right overlap at {w}x{h}");
            assert!(
                !intersects(left_r, right_r),
                "left/right overlap at {w}x{h}"
            );

            let art_r = find_rect("np-art-btn");
            assert!((art_r[2] - TAHOE_ART_SIDE).abs() < 0.5);
            assert!((art_r[3] - TAHOE_ART_SIDE).abs() < 0.5);
            assert!((art_r[0] - now_r[0]).abs() < 1.5);

            // Order: transport | cover, meta, [quality], "..." | lyrics, queue, volume.
            // No heart button; times stay hidden at rest; subtitle uses a middle dot.
            assert!(rt.find("bar-favorite").is_none());
            assert_song_subtitle(&rt, "bar-subtitle");
            assert!(rt.presented("bar-elapsed").unwrap().1 < 0.01);
            assert!(rt.presented("bar-remaining").unwrap().1 < 0.01);

            let ordered = [
                "prev",
                "play-pause",
                "next",
                "np-art-btn",
                "bar-meta",
                "bar-more",
                "lyrics-toggle",
                "queue-toggle",
                "output-toggle",
            ];
            for pair in ordered.windows(2) {
                let a = find_rect(pair[0]);
                let b = find_rect(pair[1]);
                assert!(
                    a[0] + a[2] <= b[0] + 0.5,
                    "out of order at {w}x{h}: {} {a:?} before {} {b:?}",
                    pair[0],
                    pair[1]
                );
            }

            for key in [
                "play-pause",
                "prev",
                "next",
                "bar-title",
                "bar-artist-link",
                "bar-album-link",
                "np-progress",
                "bar-elapsed",
                "bar-remaining",
                "bar-more",
                "output-toggle",
                "lyrics-toggle",
                "queue-toggle",
            ] {
                let r = find_rect(key);
                assert!(
                    r[0] >= -0.5
                        && r[0] + r[2] <= w + 0.5
                        && r[1] >= bar_r[1] - 0.5
                        && r[1] + r[3] <= h + 0.5,
                    "{key} out of bounds at {w}x{h}: {r:?} vs bar {bar_r:?}"
                );
            }

            // Bare Play/Pause button has rectangular non-circular geometry (34x32, no circle).
            let play_r = find_rect("play-pause");
            assert!((play_r[2] - 34.0).abs() < 0.5 && (play_r[3] - 32.0).abs() < 0.5);

            // Pairwise overlap check across all interactive/text leaves inside root/player.
            let leaves: Vec<_> = elems
                .iter()
                .filter(|e| {
                    !e.exiting
                        && e.path.starts_with("root/player/")
                        && (matches!(e.role, "button" | "slider" | "status") || e.text.is_some())
                        && e.rect[2] > 0.0
                        && e.rect[3] > 0.0
                })
                .collect();
            for i in 0..leaves.len() {
                for j in (i + 1)..leaves.len() {
                    let (a, b) = (leaves[i], leaves[j]);
                    if b.path.starts_with(&format!("{}/", a.path))
                        || a.path.starts_with(&format!("{}/", b.path))
                    {
                        continue;
                    }
                    assert!(
                        !intersects(a.rect, b.rect),
                        "player child overlap at {w}x{h}: {} {:?} vs {} {:?}",
                        a.path,
                        a.rect,
                        b.path,
                        b.rect
                    );
                }
            }

            if expect_quality {
                assert!(rt.find("bar-quality").is_some(), "bar-quality at {w}x{h}");
                rt.click("bar-quality");
                rt.frame(0.1);
                assert!(rt.state.quality_popover_open);
                assert!(
                    rt.find("quality-popover").is_some(),
                    "quality-popover opened from macOS bar at {w}x{h}"
                );
            } else {
                assert!(rt.find("bar-quality").is_none());
            }
        }

        // Idle macOS playbar renders the quiet centered Apple Music note emblem inside the LCD.
        let mut idle = Lyra::new(Backend::mock(), Saved::default());
        idle.sync = true;
        idle.playbar_style = PlaybarStyle::MacOs;
        let mut rt = Runtime::new(idle, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("macos-lcd-idle").is_some());
    }

    #[test]
    fn track_station_user_queued_rows_offer_menu_and_clear_queue() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.go(Page::Radio);
        s.play_station("ra.pop");
        s.play_next(vec![Track {
            id: "u-next".into(),
            title: "Queued Song".into(),
            artist: "Artist".into(),
            duration_ms: 180_000,
            ..Default::default()
        }]);
        s.panel = Panel::Queue;

        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        // User-queued row 0 has options button and Clear Queue is present.
        assert!(rt.find("queue-more-0").is_some());
        assert!(rt.find("queue-more-1").is_none());
        assert!(rt.find("clear-queue").is_some());

        // Clicking Clear Queue clears only user-queued rows, preserving station tracks.
        rt.click("clear-queue");
        rt.frame(0.1);
        assert_eq!(rt.state.queue.station_user_queued(), 0);
        assert!(rt.state.queue.station_remaining() > 0);
        assert!(rt.find("clear-queue").is_none());
    }

    #[test]
    fn the_volume_icon_mutes_and_brings_the_volume_back() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.volume = 0.6;
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        rt.click("mute");
        rt.frame(0.1);
        assert_eq!(rt.state.volume, 0.0);
        rt.click("mute");
        rt.frame(0.1);
        assert_eq!(rt.state.volume, 0.6);
    }

    #[test]
    fn inspector_switches_directionally_inside_stable_glass_and_honors_reduce_motion() {
        let make = |reduced: bool| {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.reduce_motion = reduced;
            app.play_album("album-0", crate::queue::Start::Play);
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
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

        // Full motion: inspector glides in from the right with initial body mounted whole,
        // Lyrics <-> Queue switches horizontally inside the stable glass while preserving focus,
        // and closing glides the glass back out to the right.
        let mut rt = make(false);
        rt.click("lyrics-toggle");
        rt.frame(0.0);
        rt.frame(0.04);
        let entering_inspector = active(&rt, "inspector");
        let initial_lyrics = active(&rt, "drawer-Lyrics");
        assert!(
            (initial_lyrics.rect[0] - entering_inspector.rect[0]).abs() < 0.5,
            "initial drawer body mounts whole with inspector: {:?} vs {:?}",
            initial_lyrics.rect,
            entering_inspector.rect
        );
        settle(&mut rt);

        let settled_inspector = active(&rt, "inspector").rect;
        let settled_body = active(&rt, "inspector-body").rect;
        let settled_close = active(&rt, "close-drawer").rect;
        assert!(
            entering_inspector.rect[0] > settled_inspector[0] + 1.0,
            "inspector enters from right: {:?} -> {:?}",
            entering_inspector.rect,
            settled_inspector
        );

        // Lyrics -> Queue: Lyrics exits left, Queue enters from right inside stable glass.
        rt.click("queue-toggle");
        rt.frame(0.0);
        rt.frame(0.04);
        assert!(
            (active(&rt, "inspector").rect[0] - settled_inspector[0]).abs() < 0.5,
            "inspector glass stays steady while switching panels"
        );
        assert!(
            (active(&rt, "close-drawer").rect[0] - settled_close[0]).abs() < 0.5,
            "close button stays steady while lyrics-options exits"
        );
        let leaving_lyrics = leaving(&rt, "drawer-Lyrics");
        let entering_queue = active(&rt, "drawer-Queue");
        assert!(leaving_lyrics.rect[0] < settled_body[0] - 1.0);
        assert!(entering_queue.rect[0] > settled_body[0] + 1.0);
        settle(&mut rt);
        assert!(
            rt.elements()
                .iter()
                .all(|e| e.key.as_deref() != Some("drawer-Lyrics"))
        );

        // Queue -> Lyrics: Queue exits right, Lyrics enters from left, and focus on close-drawer holds.
        rt.update(|_, tx| tx.focus("close-drawer", true));
        rt.frame(0.0);
        rt.update(|s, tx| {
            tx.animated();
            s.panel = Panel::Lyrics;
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let leaving_queue = leaving(&rt, "drawer-Queue");
        let entering_lyrics = active(&rt, "drawer-Lyrics");
        assert!(leaving_queue.rect[0] > settled_body[0] + 1.0);
        assert!(entering_lyrics.rect[0] < settled_body[0] - 1.0);
        assert!(active(&rt, "close-drawer").focused);
        settle(&mut rt);

        // Closing glides inspector back out to the right and unmounts cleanly.
        rt.click("close-drawer");
        rt.frame(0.0);
        rt.frame(0.04);
        let exiting_inspector = leaving(&rt, "inspector");
        assert!(exiting_inspector.rect[0] > settled_inspector[0] + 1.0);
        settle(&mut rt);
        assert!(
            rt.elements()
                .iter()
                .all(|e| e.key.as_deref() != Some("inspector"))
        );

        // Reduce Motion: panel switches and drawer exits dissolve in place without horizontal travel.
        let mut rm = make(true);
        rm.click("lyrics-toggle");
        settle(&mut rm);
        let rm_inspector = active(&rm, "inspector").rect;
        let rm_body = active(&rm, "inspector-body").rect;
        rm.click("queue-toggle");
        rm.frame(0.0);
        rm.frame(0.04);
        assert!((leaving(&rm, "drawer-Lyrics").rect[0] - rm_body[0]).abs() < 0.5);
        assert!((active(&rm, "drawer-Queue").rect[0] - rm_body[0]).abs() < 0.5);
        settle(&mut rm);
        rm.click("close-drawer");
        rm.frame(0.0);
        rm.frame(0.04);
        let rm_exit = leaving(&rm, "inspector");
        assert!((rm_exit.rect[0] - rm_inspector[0]).abs() < 0.5);
    }

    #[test]
    fn macos_side_panel_runs_full_height_and_centers_bar_across_widths() {
        let intersects = |a: [f32; 4], b: [f32; 4]| {
            a[0] + 0.5 < b[0] + b[2]
                && b[0] + 0.5 < a[0] + a[2]
                && a[1] + 0.5 < b[1] + b[3]
                && b[1] + 0.5 < a[1] + a[3]
        };
        let settle = |rt: &mut Runtime<Lyra>| {
            for _ in 0..45 {
                rt.frame(0.02);
            }
        };
        let active_rect = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                .map(|e| e.rect)
        };

        let make = |style: PlaybarStyle, w: f32, h: f32, sidebar_open: bool, panel: Panel| {
            let mut s = fullscreen_player();
            s.fullscreen = false;
            s.playbar_style = style;
            s.sidebar_open = sidebar_open;
            s.panel = panel;
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(192_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            s.progress.sync(72_000.0, 215_000.0, false, 0.0);
            let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
            rt.frame(0.0);
            settle(&mut rt);
            rt
        };

        // Full-height widths under PlaybarStyle::MacOs (both Lyrics and Queue, docked & collapsed).
        for panel in [Panel::Lyrics, Panel::Queue] {
            for (w, h, sidebar_open, expect_full_height, expect_quality) in [
                (1920.0, 1040.0, true, true, true),
                (1440.0, 900.0, true, true, true),
                (1440.0, 900.0, false, true, true),
                (1280.0, 800.0, true, true, true),
                (1060.0, 800.0, true, true, false),
                (1000.0, 900.0, true, true, true),
                (1000.0, 900.0, false, true, true),
                (900.0, 700.0, true, true, true),
                (760.0, 900.0, true, true, false),
                (640.0, 700.0, true, false, true),
                (560.0, 520.0, true, false, false),
            ] {
                let mut rt = make(PlaybarStyle::MacOs, w, h, sidebar_open, panel);
                let bar = active_rect(&rt, "player").expect("player");
                let insp = active_rect(&rt, "inspector").expect("inspector");
                let mask = active_rect(&rt, "player-bottom-mask").expect("bottom mask");

                assert!(!intersects(bar, insp), "bar overlaps inspector at {w}x{h}");
                assert!(
                    (insp[1] - INSET).abs() < 0.5,
                    "inspector top at {w}x{h}: {insp:?}"
                );

                if expect_full_height {
                    assert!(
                        ((insp[1] + insp[3]) - (h - INSET)).abs() < 0.5,
                        "inspector should be full height at {w}x{h} (sidebar={sidebar_open}): {insp:?}"
                    );
                    assert!(
                        bar[0] + bar[2] + INSET <= insp[0] + 0.5,
                        "bar should sit clear left of inspector at {w}x{h}: {bar:?} vs {insp:?}"
                    );
                    assert!(
                        mask[0] + mask[2] <= insp[0] + 0.5,
                        "bottom mask should stop before full-height inspector at {w}x{h}: {mask:?} vs {insp:?}"
                    );
                    // Centered between bar_lead (sidebar right if full-height sidebar, else 0) and inspector left.
                    let lead = active_rect(&rt, "sidebar")
                        .filter(|sb| ((sb[1] + sb[3]) - (h - INSET)).abs() < 1.0)
                        .map(|sb| sb[0] + sb[2])
                        .unwrap_or(0.0);
                    let space_mid = (lead + insp[0]) * 0.5;
                    let bar_mid = bar[0] + bar[2] * 0.5;
                    assert!(
                        (bar_mid - space_mid).abs() < 1.0,
                        "bar not centered between {lead} and {} at {w}x{h}: mid={bar_mid} vs {space_mid}",
                        insp[0]
                    );
                } else {
                    assert!(
                        insp[1] + insp[3] <= bar[1] + 0.5,
                        "narrow inspector should stop above bar at {w}x{h}: {insp:?} vs {bar:?}"
                    );
                }

                // Output and panel toggles stay available and anchored at every valid window size.
                assert!(
                    active_rect(&rt, "output-toggle").is_some(),
                    "output-toggle missing at {w}x{h}"
                );
                assert!(active_rect(&rt, "lyrics-toggle").is_some());
                assert!(active_rect(&rt, "queue-toggle").is_some());
                assert_eq!(
                    active_rect(&rt, "bar-quality").is_some(),
                    expect_quality,
                    "bar-quality presence at {w}x{h} (sidebar={sidebar_open})"
                );

                // Popovers open cleanly anchored without overlapping the inspector.
                if expect_quality {
                    rt.click("bar-quality");
                    settle(&mut rt);
                    let pop = active_rect(&rt, "quality-popover").expect("quality popover");
                    assert!(
                        !intersects(pop, insp),
                        "quality popover overlaps inspector at {w}x{h}: {pop:?} vs {insp:?}"
                    );
                    rt.update(|s, _| s.close_quality_popover());
                    settle(&mut rt);
                }
                if sidebar_open {
                    rt.click("output-toggle");
                    settle(&mut rt);
                    let pop = active_rect(&rt, "output-popover").expect("output popover");
                    assert!(
                        !intersects(pop, insp),
                        "output popover overlaps inspector at {w}x{h}: {pop:?} vs {insp:?}"
                    );
                    rt.update(|s, _| s.close_output_picker());
                    settle(&mut rt);
                }
            }
        }

        // Narrow sidebar overlay hides the inspector while open and restores it when closed.
        let mut ov = make(PlaybarStyle::MacOs, 640.0, 700.0, true, Panel::Lyrics);
        ov.update(|s, _| s.sidebar_overlay = true);
        settle(&mut ov);
        assert!(active_rect(&ov, "inspector").is_none());
        assert!(active_rect(&ov, "sidebar").is_some());
        ov.update(|s, _| s.sidebar_overlay = false);
        settle(&mut ov);
        assert!(active_rect(&ov, "inspector").is_some());

        // Floating play bar stays completely unchanged: inspector stops above the bar and
        // the bar keeps its full width.
        let fl_closed = make(PlaybarStyle::Floating, 1440.0, 900.0, true, Panel::None);
        let fl_open = make(PlaybarStyle::Floating, 1440.0, 900.0, true, Panel::Lyrics);
        let fl_bar_closed = active_rect(&fl_closed, "player").unwrap();
        let fl_bar_open = active_rect(&fl_open, "player").unwrap();
        let fl_insp = active_rect(&fl_open, "inspector").unwrap();
        assert!((fl_bar_closed[2] - fl_bar_open[2]).abs() < 0.5);
        assert!(
            ((fl_insp[1] + fl_insp[3]) - (900.0 - bar_clear_bottom(PlaybarStyle::Floating))).abs()
                < 0.5
        );
    }

    #[test]
    fn macos_side_panel_and_playbar_move_together_reverse_midway_and_respect_reduce_motion() {
        let settle = |rt: &mut Runtime<Lyra>| {
            for _ in 0..50 {
                rt.frame(0.02);
            }
        };
        let pres = |rt: &Runtime<Lyra>, key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing presented {key}"))
                .0
        };
        let make = |w: f32, reduced: bool| {
            let mut s = fullscreen_player();
            s.fullscreen = false;
            s.playbar_style = PlaybarStyle::MacOs;
            s.reduce_motion = reduced;
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(192_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            s.progress.sync(72_000.0, 215_000.0, false, 0.0);
            let mut rt = Runtime::new(s, crate::ui::view, (w, 900.0), Env::default());
            rt.frame(0.0);
            settle(&mut rt);
            rt
        };

        // 1. Opening moves panel slide and bar resize/recenter together with zero overlap at every
        //    sample, and all bar buttons stay inside the capsule.
        for w in [1440.0, 1200.0, 1060.0] {
            let mut rt = make(w, false);
            let wide_bar = pres(&rt, "player");
            rt.click("lyrics-toggle");
            rt.frame(0.0);
            let mut prev_bar_right = wide_bar[0] + wide_bar[2];
            let mut prev_insp_x = w + 1.0;
            for _ in 0..6 {
                rt.frame(0.03);
                let bar = pres(&rt, "player");
                let insp = pres(&rt, "inspector");
                let bar_right = bar[0] + bar[2];
                assert!(
                    bar_right <= prev_bar_right + 0.5,
                    "bar right should move left monotonically at {w}: {bar_right} > {prev_bar_right}"
                );
                assert!(
                    insp[0] <= prev_insp_x + 0.5,
                    "inspector should slide in monotonically at {w}: {} > {prev_insp_x}",
                    insp[0]
                );
                assert!(
                    bar_right + INSET - 1.0 <= insp[0],
                    "mid-motion overlap at {w}: bar_right={bar_right}, insp_x={}",
                    insp[0]
                );
                for btn in [
                    "play-pause",
                    "output-toggle",
                    "lyrics-toggle",
                    "queue-toggle",
                ] {
                    let b = pres(&rt, btn);
                    assert!(
                        b[0] >= bar[0] - 1.0 && b[0] + b[2] <= bar_right + 1.0,
                        "{btn} escaped capsule mid-motion at {w}: {b:?} vs {bar:?}"
                    );
                }
                prev_bar_right = bar_right;
                prev_insp_x = insp[0];
            }

            // 2. Reverse midway before settling: both bar and panel reverse smoothly back to closed.
            let mid_bar = pres(&rt, "player");
            assert!(
                (mid_bar[0] + mid_bar[2]) < (wide_bar[0] + wide_bar[2]) - 10.0,
                "expected bar to shift left mid-motion at {w}: {mid_bar:?} vs {wide_bar:?}"
            );
            if w <= 1200.0 {
                assert!(
                    mid_bar[2] < wide_bar[2] - 10.0,
                    "expected bar to narrow beside panel at {w}: {mid_bar:?} vs {wide_bar:?}"
                );
            }
            // Runtime::click settles every spring before dispatch. Hit the moving button instead.
            let [x, y, width, height] = pres(&rt, "lyrics-toggle");
            rt.pointer_down(x + width * 0.5, y + height * 0.5);
            rt.pointer_up(x + width * 0.5, y + height * 0.5);
            rt.frame(0.0);
            assert_eq!(rt.state.panel, Panel::None);
            for _ in 0..6 {
                rt.frame(0.03);
                let bar = pres(&rt, "player");
                if let Some((insp, _)) = rt.presented("inspector") {
                    assert!(
                        bar[0] + bar[2] + INSET - 1.0 <= insp[0],
                        "mid-reversal overlap at {w}: bar={bar:?} vs insp={insp:?}"
                    );
                }
            }
            settle(&mut rt);
            assert!(rt.find("inspector").is_none());
            let restored_bar = pres(&rt, "player");
            assert!(
                (restored_bar[2] - wide_bar[2]).abs() < 1.0
                    && (restored_bar[0] - wide_bar[0]).abs() < 1.0,
                "bar did not restore rest geometry at {w}: {restored_bar:?} vs {wide_bar:?}"
            );
        }

        // 3. Switching PlaybarStyle while the panel is open transitions cleanly between full-height
        //    (MacOs) and above-bar (Floating) without losing the panel.
        let mut rt = make(1440.0, false);
        rt.click("lyrics-toggle");
        settle(&mut rt);
        let macos_insp = pres(&rt, "inspector");
        assert!(((macos_insp[1] + macos_insp[3]) - (900.0 - INSET)).abs() < 0.5);
        rt.update(|s, tx| {
            tx.animated();
            s.set_playbar_style(PlaybarStyle::Floating);
        });
        settle(&mut rt);
        let fl_insp = pres(&rt, "inspector");
        assert!(
            ((fl_insp[1] + fl_insp[3]) - (900.0 - bar_clear_bottom(PlaybarStyle::Floating))).abs()
                < 0.5
        );
        rt.update(|s, tx| {
            tx.animated();
            s.set_playbar_style(PlaybarStyle::MacOs);
        });
        settle(&mut rt);
        let back_insp = pres(&rt, "inspector");
        assert!(((back_insp[1] + back_insp[3]) - (900.0 - INSET)).abs() < 0.5);

        // 4. Swipe gestures on the full-height panel switch Lyrics <-> Queue and dismiss, widening
        //    the bar back to its full width.
        let at = {
            let r = pres(&rt, "inspector");
            (r[0] + r[2] * 0.5, r[1] + r[3] * 0.8)
        };
        let swipe = |rt: &mut Runtime<Lyra>, dx: f32| {
            for (phase, d) in [
                (rune::GesturePhase::Began, 0.0),
                (rune::GesturePhase::Moved, dx),
                (rune::GesturePhase::Ended, 0.0),
            ] {
                rt.wheel_event(
                    rune::WheelEvent::new(d, 0.0)
                        .at(at.0, at.1)
                        .precise(true)
                        .phase(phase),
                );
                rt.frame(0.016);
            }
            settle(rt);
        };
        let travel = crate::app::gestures::mm(20.0);
        swipe(&mut rt, -travel);
        assert_eq!(rt.state.panel, Panel::Queue);
        swipe(&mut rt, travel);
        assert_eq!(rt.state.panel, Panel::Lyrics);
        swipe(&mut rt, travel);
        assert_eq!(rt.state.panel, Panel::None);
        assert!(rt.find("inspector").is_none());
        assert!((pres(&rt, "player")[2] - TAHOE_MAX_W).abs() < 1.0);

        // 5. AutoMix overlap inside the narrowed macOS bar keeps cover and "Mixing" inside bar-now.
        let mut am = make(1000.0, false);
        am.click("lyrics-toggle");
        settle(&mut am);
        am.update(|s, _| {
            let from = s.now.clone().unwrap();
            let mut to = from.clone();
            to.id = "t-next".into();
            to.title = "Afterglow".into();
            let blend = lyra_core::Blend {
                from_id: from.id.clone(),
                to_id: to.id.clone(),
                mode: lyra_core::TransitionMode::AutoMix,
                elapsed: std::time::Duration::from_secs(2),
                length: std::time::Duration::from_secs(6),
                transition_seq: 1,
            };
            s.mix = Some(crate::automix::Mix::new(
                from, to, &blend, false, true, s.clock,
            ));
        });
        am.frame(0.02);
        let now_r = pres(&am, "bar-now");
        let mix_r = pres(&am, "mix-notice");
        assert!(
            mix_r[0] >= now_r[0] - 0.5 && mix_r[0] + mix_r[2] <= now_r[0] + now_r[2] + 0.5,
            "AutoMix notice escaped narrowed macOS bar: {mix_r:?} vs {now_r:?}"
        );

        // 6. Reduce Motion: bar repositions/narrows immediately and panel dissolves in place.
        let mut rm = make(1060.0, true);
        let rm_wide = pres(&rm, "player");
        rm.click("lyrics-toggle");
        rm.frame(0.0);
        rm.frame(0.02);
        let rm_bar = pres(&rm, "player");
        let rm_insp = pres(&rm, "inspector");
        assert!(rm_bar[2] < rm_wide[2] - 100.0);
        assert!(
            ((rm_insp[0] + rm_insp[2]) - (1060.0 - INSET)).abs() < 0.5,
            "reduce motion should dissolve panel in place, not slide: {rm_insp:?}"
        );
        assert!(rm_bar[0] + rm_bar[2] + INSET <= rm_insp[0] + 0.5);
    }

    #[test]
    fn bit_perfect_swipes_on_volume_never_skip_the_track() {
        use crate::app::gestures::mm;
        use rune::GesturePhase::{Began, Ended, Moved};

        for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
            let mut s = Lyra::new(Backend::mock(), Saved::default());
            s.sync = true;
            s.boot();
            s.playbar_style = style;
            s.load_album("album-0");
            s.play_album("album-0", crate::queue::Start::Track(1));
            s.bit_perfect = true;
            assert!(s.queue.can_next());
            let song = s.now.as_ref().unwrap().id.clone();
            let volume = s.volume;
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.frame(0.0);
            rt.settle_all();
            rt.frame(0.016);
            let [x, y, w, h] = rt.presented("vol-hit").unwrap().0;
            for (phase, dx) in [(Began, -mm(1.0)), (Moved, -mm(24.0)), (Ended, 0.0)] {
                rt.wheel_event(
                    rune::WheelEvent::new(dx, 0.0)
                        .at(x + w * 0.5, y + h * 0.5)
                        .precise(true)
                        .phase(phase),
                );
                rt.frame(0.016);
            }
            assert_eq!(rt.state.now.as_ref().unwrap().id, song, "{style:?}");
            assert_eq!(rt.state.volume, volume, "{style:?}");
        }
    }

    #[test]
    fn macos_web_bar_favourite_star_hover_progress_and_volume_controls() {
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

        // 1. Favourite star: absent until favourited, appears at once after choosing Favourite in
        //    "...", stays non-interactive with an accessible label, and "..." offers Favourite at
        //    every width including narrow windows.
        for w in [1440.0, 560.0, 420.0] {
            let mut s = fullscreen_player();
            s.fullscreen = false;
            s.playbar_style = PlaybarStyle::MacOs;
            s.progress.sync(72_000.0, 215_000.0, false, 0.0);
            let mut rt = Runtime::new(s, crate::ui::view, (w, 900.0), Env::default());
            rt.frame(0.0);
            settle(&mut rt);

            assert!(rt.find("bar-favorite").is_none());
            assert!(rt.find("bar-favorite-star").is_none());
            // A refused request rolls the optimistic mark back and reports an error.
            rt.update(|s, _| {
                if let Some(now) = s.now.as_mut() {
                    now.id = lyra_core::mock::FAIL_FAVORITE_SONG.into();
                }
                let now = s.now.clone().expect("current track");
                s.hydrate_song_favorites(std::iter::once(&now));
            });
            rt.click("bar-more");
            settle(&mut rt);
            assert!(
                rt.find("menu-fav").is_some(),
                "Favourite missing from '...' menu at {w}px"
            );
            rt.click("menu-fav");
            settle(&mut rt);
            assert!(!rt.state.is_favorite(rt.state.now.as_ref().unwrap()));
            assert!(rt.find("bar-favorite-star").is_none());
            assert!(rt.state.toast.is_some());

            // Keep the response pending to observe the optimistic frame.
            rt.update(|s, _| {
                if let Some(now) = s.now.as_mut() {
                    now.id = "t1".into();
                }
            });
            rt.click("bar-more");
            settle(&mut rt);
            rt.state.sync = false;
            rt.click("menu-fav");
            rt.frame(0.02);
            assert!(rt.state.is_favorite(rt.state.now.as_ref().unwrap()));
            let star = active(&rt, "bar-favorite-star");
            assert_eq!(star.role, "img");
            assert!(!star.focusable);
            assert_eq!(star.label.as_deref(), Some("Favourited"));
        }

        // 2. Progress bar: thin neutral line under the cover through the options button;
        //    hover, keyboard focus, drag scrubbing and two-finger scrubbing thicken it and reveal
        //    elapsed/remaining times without moving any other control.
        let mut s = fullscreen_player();
        s.status.state = lyra_core::PlayerState::Paused;
        s.fullscreen = false;
        s.playbar_style = PlaybarStyle::MacOs;
        s.quality = Some(StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(192_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        });
        s.progress.sync(72_000.0, 215_000.0, false, 0.0);
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        settle(&mut rt);

        let anchor_rects = |rt: &Runtime<Lyra>| {
            [
                rt.presented("np-art-btn").unwrap().0,
                rt.presented("bar-title").unwrap().0,
                rt.presented("bar-subtitle").unwrap().0,
                rt.presented("bar-quality").unwrap().0,
                rt.presented("bar-more").unwrap().0,
            ]
        };
        let rest_anchors = anchor_rects(&rt);
        let cover = rt.presented("np-art-btn").unwrap().0;
        let more = rt.presented("bar-more").unwrap().0;
        let mid_y = |r: [f32; 4]| r[1] + 0.5 * r[3];
        let bar_mid = mid_y(rt.presented("player").unwrap().0);
        for key in [
            "bar-quality",
            "bar-more",
            "lyrics-toggle",
            "queue-toggle",
            "output-toggle",
        ] {
            assert!(
                (mid_y(rt.presented(key).unwrap().0) - bar_mid).abs() < 0.5,
                "{key} off centre"
            );
        }
        let rail_r = rt.presented("bar-track").unwrap().0;
        assert!((rail_r[0] - cover[0]).abs() < 0.5);
        let overhang = rail_r[0] + rail_r[2] - (more[0] + more[2]);
        assert!((4.0..=6.0).contains(&overhang));
        let bar = rt.presented("player").unwrap().0;
        let rim = bar[1] + bar[3];
        let cover_bottom = cover[1] + cover[3];
        let gap = rail_r[1] - cover_bottom;
        assert!(gap >= 5.0 && (gap - (rim - rail_r[1] - rail_r[3])).abs() < 0.5);
        assert!((rail_r[3] - 2.0).abs() < 0.2);
        assert!(rt.presented("bar-track").unwrap().1 > 0.99);
        assert!(rt.presented("bar-track-active").unwrap().1 < 0.01);
        assert!(rt.presented("bar-elapsed").unwrap().1 < 0.01);
        assert!(rt.presented("bar-remaining").unwrap().1 < 0.01);

        // Pointer hover over progress bar thickens rail and shows times with zero shift.
        let prog_r = rt.presented("np-progress").unwrap().0;
        rt.pointer_move(prog_r[0] + prog_r[2] * 0.5, prog_r[1] + prog_r[3] * 0.7);
        settle(&mut rt);
        assert!(rt.presented("bar-track-active").unwrap().1 > 0.99);
        assert!((rt.presented("bar-track-active").unwrap().0[3] - 4.0).abs() < 0.2);
        assert!(rt.presented("bar-elapsed").unwrap().1 > 0.99);
        assert!(rt.presented("bar-remaining").unwrap().1 > 0.99);
        let thick = rt.presented("bar-track-active").unwrap().0;
        let artist = rt.presented("bar-subtitle").unwrap().0;
        assert!((mid_y(thick) - mid_y(rail_r)).abs() < 0.5);
        assert!(thick[1] - cover_bottom >= 4.0 && rim - thick[1] - thick[3] >= 4.0);
        for key in ["bar-elapsed", "bar-remaining"] {
            let time = rt.presented(key).unwrap().0;
            assert!(
                time[1] > artist[1] + artist[3] && time[1] + time[3] <= rim - 1.0,
                "{key} {time:?} needs clearance from {artist:?} and rim {rim}"
            );
            assert!(time[0] + time[2] < thick[0] || time[0] > thick[0] + thick[2]);
        }
        assert_eq!(anchor_rects(&rt), rest_anchors);

        // Moving pointer away hides times and restores thin line.
        rt.pointer_move(10.0, 10.0);
        settle(&mut rt);
        assert!(rt.presented("bar-elapsed").unwrap().1 < 0.01);
        assert!(rt.presented("bar-track-active").unwrap().1 < 0.01);

        // Hit the two-point line itself, including the part below the actions.
        let x = rail_r[0] + rail_r[2] * 0.9;
        let y = rail_r[1] + rail_r[3] * 0.5;
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle(&mut rt);
        assert!((rt.state.progress.position_ms(rt.state.clock) - 193_500.0).abs() < 1.0);

        // Keyboard focus reveals thickened rail + times and arrow keys seek.
        rt.update(|_, tx| tx.focus("np-progress", true));
        settle(&mut rt);
        assert!(rt.presented("bar-track-active").unwrap().1 > 0.99);
        assert!(rt.presented("bar-elapsed").unwrap().1 > 0.99);
        assert!(rt.presented("bar-remaining").unwrap().1 > 0.99);
        assert_eq!(anchor_rects(&rt), rest_anchors);
        let pos_before = rt.state.progress.position_ms(rt.state.clock);
        rt.key(rune::KeyEvent {
            key: rune::Key::Right,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!(rt.state.progress.position_ms(rt.state.clock) > pos_before + 4_000.0);
        rt.update(|_, tx| tx.blur());
        settle(&mut rt);

        // Dragging on np-progress reveals times during scrub and commits seek on release.
        let down_x = prog_r[0] + prog_r[2] * 0.6;
        let down_y = prog_r[1] + prog_r[3] * 0.7;
        rt.pointer_down(down_x, down_y);
        rt.pointer_move(prog_r[0] + prog_r[2] * 0.75, down_y);
        settle(&mut rt);
        assert!(rt.state.progress.scrub.is_some());
        assert!(rt.presented("bar-track-active").unwrap().1 > 0.99);
        assert!(rt.presented("bar-elapsed").unwrap().1 > 0.99);
        assert_eq!(anchor_rects(&rt), rest_anchors);
        rt.pointer_up(prog_r[0] + prog_r[2] * 0.75, down_y);
        settle(&mut rt);
        assert!(rt.state.progress.position_ms(rt.state.clock) > 140_000.0);

        // 3. Artist and album links stay clickable.
        rt.click("bar-artist-link");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));
        rt.click("bar-album-link");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));

        // Only the slider inside the popover accepts vertical gestures.
        let scroll_up = |rt: &mut Runtime<Lyra>, key: &str| {
            let [x, y, w, h] = rt.presented(key).unwrap().0;
            for (phase, dy) in [
                (rune::GesturePhase::Began, 0.0),
                (rune::GesturePhase::Moved, -crate::app::gestures::mm(24.0)),
                (rune::GesturePhase::Ended, 0.0),
            ] {
                rt.wheel_event(
                    rune::WheelEvent::new(0.0, dy)
                        .at(x + w * 0.5, y + h * 0.5)
                        .precise(true)
                        .phase(phase),
                );
                rt.frame(0.016);
            }
        };
        let initial_volume = rt.state.volume;
        scroll_up(&mut rt, "output-toggle");
        assert_eq!(rt.state.volume, initial_volume);

        // 4. Volume button opens anchored output/volume popover; keyboard shortcuts still work.
        rt.click("output-toggle");
        settle(&mut rt);
        assert!(rt.state.output_picker_open);
        assert!(rt.find("output-popover").is_some());
        assert!(rt.find("out-dev-0").is_some());
        rt.click("out-vol-hit");
        settle(&mut rt);
        assert!((rt.state.volume - 0.5).abs() < 0.01);
        scroll_up(&mut rt, "out-vol-hit");
        let raised = rt.state.volume;
        assert!(raised > 0.8 && raised < 0.95, "volume was {raised}");
        rt.click("out-mute");
        assert_eq!(rt.state.volume, 0.0);
        rt.click("out-mute");
        assert_eq!(rt.state.volume, raised);
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        settle(&mut rt);
        assert!(!rt.state.output_picker_open);
        let vol_before = rt.state.volume;
        rt.key(rune::KeyEvent {
            key: rune::Key::Down,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!(rt.state.volume < vol_before);

        // 5. Radio live stream keeps a clear Live state.
        let mut radio = fullscreen_player();
        radio.fullscreen = false;
        radio.playbar_style = PlaybarStyle::MacOs;
        // Live stations cannot start via play_station. Exercise the renderer with
        // a live session directly, using the mock catalogue's real stream.
        let station = radio.be.catalog.station("ra.am1").unwrap();
        radio.queue.set_station(
            crate::station::StationSession {
                station,
                generation: 1,
                next_offset: 0,
                has_more: false,
                loading: false,
            },
            vec![],
        );
        let mut rt_radio = Runtime::new(radio, crate::ui::view, (1440.0, 900.0), Env::default());
        rt_radio.frame(0.0);
        settle(&mut rt_radio);
        assert!(
            rt_radio.find("bar-live").is_some() || rt_radio.find("station-unplayable").is_some()
        );
    }

    #[test]
    fn playback_controls_arrive_with_the_bar_and_only_a_style_switch_delays_them() {
        const CONTROLS: [&str; 6] = [
            "prev",
            "play-pause",
            "next",
            "shuffle",
            "repeat",
            "bar-quality",
        ];
        let quality = || StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(192_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        };
        let make = |style: PlaybarStyle, reduced: bool, prepare: fn(&mut Lyra)| {
            let mut s = fullscreen_player();
            s.boot();
            s.fullscreen = false;
            s.playbar_style = style;
            s.reduce_motion = reduced;
            s.quality = Some(quality());
            prepare(&mut s);
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
            for _ in 0..80 {
                rt.frame(0.02);
            }
            rt
        };
        let change = |rt: &mut Runtime<Lyra>, change: &dyn Fn(&mut Lyra)| {
            rt.update(|s, tx| {
                tx.animated();
                change(s);
            });
            rt.frame(0.0);
        };
        let shown = |rt: &Runtime<Lyra>, keys: &[&str], case: &str| {
            for key in keys {
                let (_, opacity) = rt.presented(key).expect("bar control");
                assert!(opacity > 0.3, "{case}: {key} held back at {opacity}");
            }
        };

        for (style, other) in [
            (PlaybarStyle::Floating, PlaybarStyle::MacOs),
            (PlaybarStyle::MacOs, PlaybarStyle::Floating),
        ] {
            let mut rt = make(style, false, |s| s.fullscreen = true);
            change(&mut rt, &|s| s.fullscreen = false);
            rt.frame(0.10);
            shown(&rt, &CONTROLS, "closing full screen");

            let mut rt = make(style, false, |s| s.mini.active = true);
            change(&mut rt, &|s| s.mini.active = false);
            rt.frame(0.10);
            shown(&rt, &CONTROLS, "leaving the MiniPlayer");

            // A later switch still hides the controls while they cross. What arrives after
            // the switch does not wait for it again.
            change(&mut rt, &|s| s.set_playbar_style(other));
            rt.frame(0.05);
            // Any other change rebuilds the bar before the controls are due.
            change(&mut rt, &|_| {});
            rt.frame(0.05);
            for key in CONTROLS {
                let (_, opacity) = rt.presented(key).expect("bar control");
                assert!(opacity < 0.01, "{key} crossed the bar at {opacity}");
            }
            for _ in 0..80 {
                rt.frame(0.02);
            }
            change(&mut rt, &|s| s.quality = None);
            for _ in 0..80 {
                rt.frame(0.02);
            }
            change(&mut rt, &|s| s.quality = Some(quality()));
            rt.frame(0.10);
            shown(&rt, &["bar-quality"], "quality known");
            change(&mut rt, &|s| s.fullscreen = true);
            for _ in 0..80 {
                rt.frame(0.02);
            }
            change(&mut rt, &|s| s.fullscreen = false);
            rt.frame(0.10);
            shown(&rt, &CONTROLS, "closing full screen after a switch");

            let mut rt = make(style, true, |_| {});
            change(&mut rt, &|s| s.set_playbar_style(other));
            let landed = make(other, true, |_| {});
            for key in CONTROLS {
                let (got, opacity) = rt.presented(key).expect("bar control");
                let want = landed.presented(key).expect("bar control").0;
                assert!(opacity > 0.95, "Reduce Motion: {key} blank at {opacity}");
                assert!(
                    got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1.0),
                    "Reduce Motion: {key} at {got:?}, not {want:?}"
                );
            }
        }
    }

    #[test]
    fn playbar_style_switch_glides_controls_both_ways_with_panel_and_stays_interactive() {
        let settle = |rt: &mut Runtime<Lyra>| {
            for _ in 0..80 {
                rt.frame(0.02);
            }
        };
        let pres = |rt: &Runtime<Lyra>, key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing presented {key}"))
        };
        let between = |v: f32, a: f32, b: f32| {
            let lo = a.min(b);
            let hi = a.max(b);
            v > lo + 2.0 && v < hi - 2.0
        };
        let make = |style: PlaybarStyle, panel: Panel, reduced: bool| {
            let mut s = fullscreen_player();
            s.boot();
            s.fullscreen = false;
            s.status.state = lyra_core::PlayerState::Paused;
            s.playbar_style = style;
            s.panel = panel;
            s.reduce_motion = reduced;
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(192_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            s.progress.sync(72_000.0, 215_000.0, false, 0.0);
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.frame(0.0);
            settle(&mut rt);
            rt
        };

        let keys = [
            "player",
            "np-art-btn",
            "transport",
            "bar-meta",
            "bar-title",
            "bar-subtitle",
            "np-progress",
            "bar-track",
            "bar-more",
            "lyrics-toggle",
            "queue-toggle",
            "output-toggle",
        ];

        let swapping = [
            "prev",
            "play-pause",
            "next",
            "shuffle",
            "repeat",
            "bar-quality",
        ];

        // 1. Both directions (Floating -> MacOs and MacOs -> Floating), panel closed & open.
        for panel in [Panel::None, Panel::Lyrics] {
            for (from, to) in [
                (PlaybarStyle::Floating, PlaybarStyle::MacOs),
                (PlaybarStyle::MacOs, PlaybarStyle::Floating),
            ] {
                let rt_end = make(to, panel, false);
                let end_rects: Vec<_> = keys.iter().map(|k| pres(&rt_end, k).0).collect();
                let end_insp = (panel != Panel::None).then(|| pres(&rt_end, "inspector").0);

                let mut rt = make(from, panel, false);
                let start_rects: Vec<_> = keys.iter().map(|k| pres(&rt, k).0).collect();
                let start_insp = (panel != Panel::None).then(|| pres(&rt, "inspector").0);

                rt.update(|s, tx| {
                    tx.animated();
                    s.set_playbar_style(to);
                });
                rt.frame(0.0);
                rt.frame(0.09);

                for key in ["bar-favorite", "volume", "bar-sep-vol"] {
                    let alpha = pres(&rt, key).1;
                    assert!(
                        alpha > 0.0 && alpha < 1.0,
                        "{from:?}->{to:?} {key} did not fade: {alpha}"
                    );
                }
                assert!(rt.drawn_above("player").is_empty(), "inspector covered bar");
                for key in swapping {
                    assert!(
                        pres(&rt, key).1 < 0.01,
                        "{key} visible while controls cross"
                    );
                }
                let bar = pres(&rt, "player").0;
                for (idx, key) in keys.iter().enumerate() {
                    let (mid, op) = pres(&rt, key);
                    let a = start_rects[idx];
                    let b = end_rects[idx];
                    assert!(
                        op > 0.95,
                        "{from:?}->{to:?} ({panel:?}) {key} dipped opacity mid-flight: {op}"
                    );
                    if (a[0] - b[0]).abs() > 15.0 {
                        assert!(
                            between(mid[0], a[0], b[0]),
                            "{from:?}->{to:?} ({panel:?}) {key} jumped instead of gliding: start={:.1} mid={:.1} end={:.1}",
                            a[0],
                            mid[0],
                            b[0]
                        );
                    }
                    if *key != "player" {
                        assert!(
                            mid[0] >= bar[0] - 2.0 && mid[0] + mid[2] <= bar[0] + bar[2] + 2.0,
                            "{from:?}->{to:?} ({panel:?}) {key} escaped capsule mid-flight: {mid:?} vs {bar:?}"
                        );
                    }
                }
                // Cover and title stay in lockstep with no blank hole or overlap between them.
                let art = pres(&rt, "np-art-btn").0;
                let meta = pres(&rt, "bar-meta").0;
                let gap = meta[0] - (art[0] + art[2]);
                assert!(
                    (7.0..=15.0).contains(&gap),
                    "{from:?}->{to:?} ({panel:?}) cover/title gap broke mid-flight: {gap:.1}pt (art={art:?}, meta={meta:?})"
                );

                // Side panel bottom glides smoothly when open and active pill rides its button.
                if let (Some(si), Some(ei)) = (start_insp, end_insp) {
                    let mi = pres(&rt, "inspector").0;
                    assert!(
                        between(mi[1] + mi[3], si[1] + si[3], ei[1] + ei[3]),
                        "{from:?}->{to:?} inspector bottom jumped: start={:.1} mid={:.1} end={:.1}",
                        si[1] + si[3],
                        mi[1] + mi[3],
                        ei[1] + ei[3]
                    );
                    let lyr = pres(&rt, "lyrics-toggle").0;
                    let pill = pres(&rt, "lyrics-toggle/pill").0;
                    assert!(
                        (lyr[0] - pill[0]).abs() < 1.5,
                        "{from:?}->{to:?} panel highlight detached from lyrics-toggle: {lyr:?} vs {pill:?}"
                    );
                }

                // Settle and verify zero idle animation at rest.
                settle(&mut rt);
                for key in swapping {
                    assert!(pres(&rt, key).1 > 0.95, "{key} did not reappear");
                }
                for (idx, key) in keys.iter().enumerate() {
                    let landed = pres(&rt, key).0;
                    let want = end_rects[idx];
                    assert!(
                        (landed[0] - want[0]).abs() < 1.0 && (landed[2] - want[2]).abs() < 1.0,
                        "{from:?}->{to:?} {key} did not land cleanly: {landed:?} vs {want:?}"
                    );
                }
                assert!(
                    !rt.frame(1.0 / 60.0),
                    "{from:?}->{to:?} ({panel:?}) kept animating at rest"
                );
            }
        }

        // Reverse without advancing time. Every edge must remain where it was drawn,
        // including the scrubber and the controls that change order.
        for panel in [Panel::None, Panel::Lyrics] {
            for (from, to) in [
                (PlaybarStyle::Floating, PlaybarStyle::MacOs),
                (PlaybarStyle::MacOs, PlaybarStyle::Floating),
            ] {
                let mut rt = make(from, panel, false);
                let start: Vec<_> = keys.iter().map(|k| pres(&rt, k).0).collect();
                rt.update(|s, tx| {
                    tx.animated();
                    s.set_playbar_style(to);
                });
                rt.frame(0.0);
                rt.frame(0.10);
                let before: Vec<_> = keys.iter().map(|k| pres(&rt, k).0).collect();
                rt.update(|s, tx| {
                    tx.animated();
                    s.set_playbar_style(from);
                });
                rt.frame(0.0);
                let check = |rt: &Runtime<Lyra>, expected: Vec<[f32; 4]>| {
                    for (k, old) in keys.iter().zip(expected) {
                        let (new, opacity) = pres(rt, k);
                        assert!(
                            opacity > 0.95 && old.iter().zip(new).all(|(a, b)| (a - b).abs() < 1.0),
                            "{from:?} via {to:?} ({panel:?}) {k} jumped: {old:?} -> {new:?}, opacity {opacity}"
                        );
                    }
                };
                check(&rt, before);
                settle(&mut rt);
                check(&rt, start);
                assert!(!rt.frame(1.0 / 60.0));
            }
        }

        // 3. Playback toggle, seeking and panel buttons keep working mid-flight.
        let mut rt = make(PlaybarStyle::Floating, Panel::None, false);
        rt.update(|s, tx| {
            tx.animated();
            s.set_playbar_style(PlaybarStyle::MacOs);
        });
        rt.frame(0.0);
        rt.frame(0.08);
        let was_playing = rt.state.is_playing();
        let pp = pres(&rt, "play-pause").0;
        rt.pointer_down(pp[0] + pp[2] * 0.5, pp[1] + pp[3] * 0.5);
        rt.pointer_up(pp[0] + pp[2] * 0.5, pp[1] + pp[3] * 0.5);
        rt.frame(0.016);
        assert_ne!(
            rt.state.is_playing(),
            was_playing,
            "play-pause should respond mid-flight"
        );
        let prog = pres(&rt, "np-progress").0;
        rt.pointer_down(prog[0] + prog[2] * 0.7, prog[1] + prog[3] * 0.7);
        rt.pointer_up(prog[0] + prog[2] * 0.7, prog[1] + prog[3] * 0.7);
        rt.frame(0.016);
        assert!(
            (rt.state.progress.position_ms(rt.state.clock) - 150_500.0).abs() < 100.0,
            "scrubber should seek mid-flight, got {}",
            rt.state.progress.position_ms(rt.state.clock)
        );
        let lyr = pres(&rt, "lyrics-toggle").0;
        rt.pointer_down(lyr[0] + lyr[2] * 0.5, lyr[1] + lyr[3] * 0.5);
        rt.pointer_up(lyr[0] + lyr[2] * 0.5, lyr[1] + lyr[3] * 0.5);
        rt.frame(0.016);
        assert_eq!(
            rt.state.panel,
            Panel::Lyrics,
            "lyrics-toggle should work mid-flight"
        );

        // Reduce Motion lands the whole bar on the first frame in either direction.
        for (from, to) in [
            (PlaybarStyle::Floating, PlaybarStyle::MacOs),
            (PlaybarStyle::MacOs, PlaybarStyle::Floating),
        ] {
            let expected = make(to, Panel::None, true);
            let mut rm = make(from, Panel::None, true);
            rm.update(|s, tx| {
                tx.animated();
                s.set_playbar_style(to);
            });
            rm.frame(0.0);
            rm.frame(0.016);
            for key in keys {
                let got = pres(&rm, key).0;
                let want = pres(&expected, key).0;
                assert!(
                    got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1.0),
                    "Reduce Motion {from:?}->{to:?} {key}: {got:?} vs {want:?}"
                );
            }
        }
    }

    fn queue_panel_app(upcoming: usize) -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.autoplay = false;
        let tracks: Vec<Track> = (0..=upcoming)
            .map(|i| Track {
                id: format!("q{i}"),
                title: format!("Queue Track {i}"),
                artist: format!("Artist {}", i % 3),
                album: "Queue Album".into(),
                duration_ms: 180_000 + i as u64 * 1_000,
                ..Default::default()
            })
            .collect();
        app.play_tracks(tracks, crate::queue::Start::Track(0));
        app.status.state = lyra_core::PlayerState::Paused;
        app.panel = Panel::Queue;
        app
    }

    #[test]
    fn queue_panel_memoizes_fifty_rows_and_preserves_clicks_drag_and_menu() {
        set_queue_memo_off(false);
        take_queue_row_builds();
        let app = queue_panel_app(50);
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..120 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }
        assert!(rt.find("q-q1-0").is_some());
        assert!(
            rt.find("q-q50-49").is_some(),
            "all 50 upcoming rows stay mounted"
        );
        let mounted_rows = rt
            .elements()
            .iter()
            .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("q-")))
            .count();
        assert!(
            mounted_rows >= 51,
            "expected current + 50 rows, got {mounted_rows}"
        );

        take_queue_row_builds();
        rt.invalidate();
        rt.frame(0.016);
        assert_eq!(
            take_queue_row_builds(),
            0,
            "an unrelated rebuild must reuse all queue row memos"
        );

        // Dragging past the slop threshold rebuilds only the dragged row and rows whose
        // offset changes.
        let (from_x, from_y) = rt.find("q-q1-0").unwrap();
        let (_, dest_y) = rt.find("q-q3-2").unwrap();
        rt.pointer_move(from_x, from_y);
        rt.pointer_down(from_x, from_y);
        rt.frame(0.05);
        take_queue_row_builds();
        rt.pointer_move(from_x, dest_y);
        rt.frame(0.05);
        let drag = rt.state.queue_drag.as_ref().expect("drag is active");
        assert_eq!((drag.from, drag.to), (0, 2));
        let drag_builds = take_queue_row_builds();
        assert!(
            (1..=8).contains(&drag_builds),
            "only the dragged and shifted rows should rebuild, got {drag_builds}"
        );

        rt.pointer_up(from_x, dest_y);
        rt.frame(0.05);
        assert!(rt.state.queue_drag.is_none());
        assert!(rt.find("q-q2-0").is_some(), "queue row keys follow reorder");
        assert!(rt.find("q-q1-2").is_some());

        // The reordered row's menu still targets the track now at index 0.
        rt.click("queue-more-0");
        rt.frame(0.05);
        match rt.state.menu.as_ref().map(|m| &m.target) {
            Some(MenuTarget::Queue { k, id }) => {
                assert_eq!(*k, 0);
                assert_eq!(id, "q2");
            }
            other => panic!("expected queue menu for the reordered row, got {other:?}"),
        }
        rt.update(|s, _| s.menu = None);
        rt.frame(0.05);

        // Clicking the reordered row jumps to the track now in that slot.
        rt.click("q-q2-0");
        rt.frame(0.05);
        assert_eq!(rt.state.queue.current().map(|t| t.id.as_str()), Some("q2"));
        set_queue_memo_off(false);
    }

    #[test]
    fn queue_row_memo_tracks_theme_and_play_state() {
        set_queue_memo_off(false);
        take_queue_row_builds();
        let app = queue_panel_app(3);
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..120 {
            if !rt.frame(1.0 / 60.0) {
                break;
            }
        }

        take_queue_row_builds();
        rt.update(|s, _| s.accent = crate::theme::Accent::Blue);
        rt.frame(0.016);
        let theme_builds = take_queue_row_builds();
        assert!(
            theme_builds >= 4,
            "theme change must rebuild current and upcoming rows, got {theme_builds}"
        );

        take_queue_row_builds();
        rt.update(|s, _| s.status.state = lyra_core::PlayerState::Playing);
        rt.frame(0.016);
        let play_builds = take_queue_row_builds();
        assert_eq!(
            play_builds, 1,
            "play state should only rebuild the current row"
        );
        set_queue_memo_off(false);
    }

    #[test]
    #[ignore = "headless queue panel 50-row build timing benchmark"]
    fn bench_queue_50_rows_headless_build_timing() {
        use std::time::Instant;

        for memoized in [false, true] {
            set_queue_memo_off(!memoized);
            let app = queue_panel_app(50);
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.frame(0.0);
            for _ in 0..120 {
                if !rt.frame(1.0 / 60.0) {
                    break;
                }
            }
            take_queue_row_builds();
            let frames = 60usize;
            let mut ms = Vec::with_capacity(frames);
            for _ in 0..frames {
                rt.invalidate();
                let t0 = Instant::now();
                rt.frame(1.0 / 60.0);
                ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            let row_builds = take_queue_row_builds();
            ms.sort_by(|a, b| a.total_cmp(b));
            let p50 = ms[ms.len() / 2];
            let p99 = ms[((ms.len() - 1) as f64 * 0.99).round() as usize];
            let mean = ms.iter().sum::<f64>() / ms.len() as f64;
            let mounted_rows = rt
                .elements()
                .iter()
                .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("q-")))
                .count();
            println!(
                "queue-50 memo={memoized} row_builds={row_builds} mounted_rows={mounted_rows} layout_nodes={} text_nodes={} p50_ms={p50:.3} p99_ms={p99:.3} mean_ms={mean:.3}",
                rt.stats.layout_total_nodes, rt.stats.layout_text_visited_nodes
            );
        }
        set_queue_memo_off(false);
    }
}
