//! Shared UI primitives: flat macOS controls, monochrome audio badges, artwork tiles,
//! record-sleeve cards, equaliser bars, glass popovers/modals, search inputs, and empty states.

use std::borrow::Cow;
use std::f32::consts::PI;
use std::fmt::Write as _;
use std::rc::Rc;

use lyra_core::{
    Album, Artist, Artwork, AudioTraits, Item, MotionTarget, Playlist, Station, StreamQuality,
    Track,
};
use rune::tok::TextStyle;
use rune::{
    Align, BackdropBlur, Beat, Color, Cursor, Curve, Easing, El, Icon, IntoTextStr, LoopSpec,
    ScrollSpec, Sequence, Shadow, Side, SurfaceFit, TextEdit, Transition, Tx, Vec2, col, el, icon,
    row, text, text_input,
};

use crate::app::gestures::Surface;
use crate::app::{Lyra, Page, is_openable_album_id};
use crate::i18n;
use crate::icons;
use crate::queue::Start;
pub use crate::theme::color_bits;
use crate::theme::{self, Theme};
use crate::ui::menu::{self, MenuTarget};

pub trait ChildOpt {
    fn child_opt(self, c: Option<El>) -> El;
}

impl ChildOpt for El {
    fn child_opt(self, c: Option<El>) -> El {
        match c {
            Some(c) => self.child(c),
            None => self,
        }
    }
}

pub fn pin_fill(e: El) -> El {
    e.pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
}

/// The contact moves the current surface. On release Rune springs it back or
/// replaces it with the destination. Keep the control still under Reduce Motion.
pub fn pulled(e: El, s: &Lyra, surface: Surface, travel: f32, t: Theme) -> El {
    if t.reduced_motion {
        return e;
    }
    let dx = s.gestures.pull(surface);
    let dx = if surface == Surface::Sidebar && dx > 0.0 {
        0.0
    } else if s.swipe_leads_nowhere(surface, dx > 0.0) {
        dx * 0.16
    } else {
        dx
    };
    e.offset(dx * travel, 0.0).offset_motion(theme::SNAP)
}

pub fn flex_col() -> El {
    col().grow(1.0).shrink().min_w(0.0)
}

pub fn button_box(key: &str, w: f32, h: f32, r: f32, title: &str) -> El {
    el().key(key)
        .size(w, h)
        .radius(r)
        .center()
        .role("button")
        .label(title)
        .focusable(true)
}

pub fn label(s: impl IntoTextStr, font: TextStyle, color: Color) -> El {
    text(s).font(font).color(color)
}

pub fn label_trunc(s: impl IntoTextStr, font: TextStyle, color: Color) -> El {
    text(s).font(font).color(color).w_full().truncate()
}

pub fn label_wrap(s: impl IntoTextStr, font: TextStyle, color: Color) -> El {
    text(s).font(font).color(color).w_full().wrap()
}

// ── Liquid Glass ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tint {
    Panel,
    Bar,
    Button,
}

/// Liquid Glass chrome: saturated backdrop blur under neutral tint, specular rim, inner sheen,
/// and contact + ambient shadows. Under Reduce Transparency, draws an opaque panel.
pub fn glass(e: El, radius: f32, tint: Tint, t: Theme) -> El {
    let g = t.glass;
    let fill = match (g.solid, tint) {
        (true, _) => g.opaque,
        (false, Tint::Panel) => g.panel,
        (false, Tint::Bar) => g.bar,
        (false, Tint::Button) => g.button,
    };
    let lift = if tint == Tint::Button { 0.6 } else { 1.0 };
    let e = e
        .radius(radius)
        .continuous_corners()
        .box_shadow(Shadow::core_animation(0.0, 0.5, 1.0, g.contact))
        .box_shadow(Shadow::core_animation(
            0.0,
            8.0 * lift,
            18.0 * lift,
            g.ambient.alpha(g.ambient.a * lift),
        ))
        .box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 1.0,
            spread: 0.0,
            color: g.sheen,
            inset: true,
        })
        .border_gradient(1.0, g.rim_top, g.rim_bottom)
        .fill(fill);
    if g.solid || t.glass_plain {
        return e;
    }
    let sigma = if tint == Tint::Button { 10.0 } else { 22.0 };
    e.backdrop_blur(
        BackdropBlur::new(sigma)
            .saturate(g.saturate)
            .brightness(g.brighten),
    )
}

/// The dark theme, for what floats over artwork whatever the app's own theme.
pub fn over_art(s: &Lyra, t: Theme) -> Theme {
    let mut d = Theme::resolve(true, 1.0, s.accent);
    (d.hair, d.reduced_motion, d.glass.solid, d.glass_plain) =
        (t.hair, t.reduced_motion, t.glass.solid, t.glass_plain);
    d
}

pub fn glass_btn(key: &str, i: &'static Icon, title: &str, t: Theme) -> El {
    let btn = button_box(key, 34.0, 34.0, 0.0, title)
        .hover_brightness(if t.dark { 1.25 } else { 0.96 })
        .press_scale(0.94)
        .motion(theme::SNAP)
        .child(ic(i, 15.0, t.text));
    glass(btn, 17.0, Tint::Button, t)
}

/// A popover grows out of the corner nearest its button and sinks back into it.
fn popover_transition(side: Side, align: Align) -> Transition {
    const TRAVEL: f32 = 4.0;
    let along = match align {
        Align::Start => 0.0,
        Align::Center => 0.5,
        Align::End => 1.0,
    };
    let (origin, x, y) = match side {
        Side::Bottom => (Vec2::new(along, 0.0), 0.0, -TRAVEL),
        Side::Top => (Vec2::new(along, 1.0), 0.0, TRAVEL),
        Side::Right => (Vec2::new(0.0, along), -TRAVEL, 0.0),
        Side::Left => (Vec2::new(1.0, along), TRAVEL, 0.0),
    };
    Transition::scale_anchor(0.94, origin)
        .combined(Transition::offset(x, y))
        .combined(Transition::opacity())
}

#[allow(clippy::too_many_arguments)]
pub fn anchored_popover(
    inner: El,
    key: &str,
    title: Option<&str>,
    radius: f32,
    anchor: String,
    side: Side,
    align: Align,
    gap: f32,
    extra_frost: Option<(f32, f32)>,
    t: Theme,
    on_dismiss: fn(&mut Lyra),
) -> El {
    let mut inner = inner.key(key).role("menu");
    if let Some(l) = title {
        inner = inner.label(l);
    }
    let mut panel = glass(inner, radius, Tint::Panel, t);
    if let Some((boost, max_a)) = extra_frost
        && !t.glass.solid
    {
        panel = panel.fill(t.glass.bar.alpha((t.glass.bar.a + boost).min(max_a)));
    }
    let (fade_in, fade_out) = theme::quick_fade();
    panel
        .anchored(anchor, side, align, gap)
        .transition(popover_transition(side, align))
        .transition_motion(theme::POPOVER_IN, theme::POPOVER_OUT)
        .transition_opacity_motion(fade_in, fade_out)
        .modal(true, on_dismiss)
        .on_escape(move |s: &mut Lyra, _| on_dismiss(s))
}

pub fn menu_popover(
    inner: El,
    key: &str,
    title: Option<&str>,
    anchor: String,
    t: Theme,
    on_dismiss: fn(&mut Lyra),
) -> El {
    // Menus of the player bar have no room below it, and grow upwards.
    let side = if anchor.starts_with("bar-") {
        Side::Top
    } else {
        Side::Bottom
    };
    // A cover's button is at its left, and the menu opens over the page, not the sidebar.
    let align = if anchor.starts_with("more-card-") || anchor.starts_with("card-") {
        Align::Start
    } else {
        Align::End
    };
    // “Add to Playlist” replaces the action menu at the same anchor. Keep the
    // glass surface while it changes size, without stretching the new labels.
    let surface = format!("menu:{anchor}");
    anchored_popover(
        inner, key, title, 10.0, anchor, side, align, 4.0, None, t, on_dismiss,
    )
    .matched(surface)
    .matched_in_place()
    .matched_crop()
    .matched_motion(theme::TAB_SLIDE)
}

pub fn menu_row(
    key: &str,
    title: &str,
    enabled: bool,
    height: f32,
    trailing: Option<&str>,
    t: Theme,
    on_press: impl Fn(&mut Lyra, &mut Tx) + 'static,
) -> El {
    let mut lbl = text(title)
        .font(theme::BODY)
        .color(if enabled { t.text } else { t.text3 })
        .group_color(Color::WHITE)
        .truncate();
    if trailing.is_some() {
        lbl = lbl.grow(1.0);
    }
    let r = row()
        .key(key)
        .w_full()
        .h(height)
        .px(10.0)
        .radius(6.0)
        .center_y()
        .role("menuitem")
        .label(title)
        .focusable(enabled)
        .disabled(!enabled)
        .child(lbl)
        .child_opt(trailing.map(|m| label(m, theme::BODY, t.text3).group_color(Color::WHITE)));
    if enabled {
        r.hover_group()
            .hover(t.accent)
            .press(t.accent)
            .on_press(on_press)
    } else {
        r
    }
}

// ── Icons, buttons, inputs & dividers ────────────────────────────────────────

pub fn ic(i: &'static Icon, size: f32, c: Color) -> El {
    icon(i, size).color(c)
}

pub fn divider(t: Theme) -> El {
    el().w_full().h(t.hair).fill(t.sep)
}

pub fn divider_subtle(t: Theme) -> El {
    el().w_full().h(t.hair).fill(t.sep_subtle)
}

/// How strongly a control shows that has no effect now.
pub const BYPASSED: f32 = 0.4;

/// `el` as it is while bit-perfect audio leaves out what it sets: dimmed, and out of reach.
pub fn bypassed(el: El, bypassed: bool) -> El {
    if bypassed {
        el.opacity(BYPASSED).inert()
    } else {
        el
    }
}

pub fn padded_divider(px: f32, py: f32, color: Color, t: Theme) -> El {
    el().w_full()
        .px(px)
        .py(py)
        .child(el().w_full().h(t.hair).fill(color))
}

pub fn v_sep(h: f32, color: Color, t: Theme) -> El {
    el().w(t.hair).h(h).fill(color).a11y_hidden()
}

pub fn icon_btn(key: &str, i: &'static Icon, size: f32, color: Color, title: &str, t: Theme) -> El {
    let b = (size + 12.0).max(28.0);
    button_box(key, b, b, 6.0, title)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.94)
        .motion(theme::SNAP)
        .child(ic(i, size, color))
}

pub fn toggle_btn(key: &str, i: &'static Icon, size: f32, on: bool, title: &str, t: Theme) -> El {
    let b = icon_btn(
        key,
        i,
        size,
        if on { t.accent_text } else { t.text2 },
        title,
        t,
    )
    .checked(on);
    if on { b.fill(t.glass.sel) } else { b }
}

#[allow(clippy::too_many_arguments)]
pub fn pill_btn(
    key: &str,
    i: Option<&'static Icon>,
    title: &str,
    px: f32,
    fill: Color,
    ink: Color,
    hover: Color,
    press: Color,
    border: Option<(f32, Color)>,
) -> El {
    let mut r = row()
        .key(key)
        .h(34.0)
        .px(px)
        .gap(7.0)
        .center_y()
        .justify_center()
        .radius(7.0)
        .fill(fill)
        .role("button")
        .label(title)
        .focusable(true)
        .hover(hover)
        .press(press)
        .press_scale(0.97)
        .motion(theme::SNAP);
    if let Some((bw, bc)) = border {
        r = r.border(bw, bc);
    }
    r.child_opt(i.map(|i| ic(i, 14.0, ink)))
        .child(label(title, theme::BODY_STRONG, ink))
}

pub const TOOLBAR_H: f32 = 32.0;
pub const TOOLBAR_R: f32 = 8.0;
pub const TOOLBAR_SEG_INSET: f32 = 2.0;
pub const TOOLBAR_SEG_R: f32 = 6.0;
pub const TOOLBAR_GAP: f32 = 8.0;

pub static FAVORITE_STAR: Icon = Icon {
    name: "favorite-songs",
    view: 24.0,
    body: r#"<path d="M12 2.7c.28 0 .53.16.66.41l2.55 5.18 5.72.83c.62.09.87.86.42 1.3l-4.14 4.03.98 5.7c.1.62-.55 1.09-1.1.8L12 18.25 7.01 20.95c-.55.29-1.2-.18-1.1-.8l.98-5.7-4.14-4.03c-.45-.44-.2-1.21.42-1.3l5.72-.83 2.55-5.18c.13-.25.38-.41.66-.41z" fill="currentColor"/>"#,
};

pub static DUPLICATES_ICON: Icon = Icon {
    name: "duplicates-layers",
    view: 24.0,
    body: concat!(
        r#"<path d="M8.5 8.5H18C19.1 8.5 20 9.4 20 10.5V18C20 19.1 19.1 20 18 20H10.5C9.4 20 8.5 19.1 8.5 18V8.5Z" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#,
        r#"<path d="M15.5 8.5V6C15.5 4.9 14.6 4 13.5 4H6C4.9 4 4 4.9 4 6V13.5C4 14.6 4.9 15.5 6 15.5H8.5" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#,
    ),
};

pub fn accent_btn(key: &str, i: Option<&'static Icon>, title: &str, t: Theme) -> El {
    pill_btn(
        key,
        i,
        title,
        18.0,
        t.accent,
        Color::WHITE,
        Color::WHITE.alpha(0.10),
        Color::BLACK.alpha(0.12),
        None,
    )
}

pub fn secondary_btn(key: &str, i: Option<&'static Icon>, title: &str, t: Theme) -> El {
    pill_btn(
        key,
        i,
        title,
        16.0,
        t.control,
        t.text,
        t.hover,
        t.press,
        Some((t.hair, t.sep)),
    )
}

/// Unified 32 pt toolbar action button (`Find Duplicates`, etc.): calm surface, 8 pt corners.
pub fn toolbar_btn(key: &str, i: Option<&'static Icon>, title: &str, t: Theme) -> El {
    row()
        .key(key)
        .h(TOOLBAR_H)
        .px(11.0)
        .gap(6.0)
        .center_y()
        .justify_center()
        .radius(TOOLBAR_R)
        .continuous_corners()
        .fill(t.surface)
        .border(t.hair, t.sep)
        .role("button")
        .label(title)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.98)
        .motion(theme::SNAP)
        .child_opt(i.map(|i| ic(i, 13.0, t.text2)))
        .child(label(title, theme::SMALL_STRONG, t.text))
}

/// Unified 32 pt toolbar Sort trigger: muted `Sort By:` prefix + emphasized active value + chevron.
pub fn toolbar_sort_btn(key: &str, active_label: &str, desc: bool, t: Theme) -> El {
    let arrow = if desc { "↓" } else { "↑" };
    row()
        .key(key)
        .h(TOOLBAR_H)
        .px(11.0)
        .gap(5.0)
        .center_y()
        .radius(TOOLBAR_R)
        .continuous_corners()
        .fill(t.surface)
        .border(t.hair, t.sep)
        .role("button")
        .label(tr!("sort.by_active", order = active_label))
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.98)
        .motion(theme::SNAP)
        .child(label(tr!("sort.by_prefix"), theme::SMALL, t.text2))
        .child(label(
            format!("{active_label} {arrow}"),
            theme::SMALL_STRONG,
            t.text,
        ))
        .child(ic(&icons::CHEVRON_DOWN, 11.5, t.text3))
}

/// Unified 32 pt toolbar filter input: recessed `surface_alt` well, 8 pt corners, compact clear button.
#[allow(clippy::too_many_arguments)]
pub fn toolbar_filter(
    key: &str,
    input_key: &str,
    clear_key: &str,
    a11y_label: &str,
    placeholder: &str,
    edit: &TextEdit,
    on_edit: impl Fn(&mut Lyra) -> &mut TextEdit + 'static,
    on_clear: impl Fn(&mut Lyra) + 'static,
    t: Theme,
) -> El {
    let input = search_input(
        input_key,
        edit,
        theme::SMALL,
        a11y_label,
        placeholder,
        t.text3,
        t,
        on_edit,
    )
    .on_input_change(|_s: &mut Lyra, _tx: &mut Tx| {});
    let clear = (!edit.text.trim().is_empty()).then(|| {
        button_box(clear_key, 20.0, 20.0, 10.0, tr!("action.clear_filter"))
            .hover(t.hover)
            .press(t.press)
            .motion(theme::SNAP)
            .on_press(on_clear)
            .child(ic(&icons::CLOSE, 10.0, t.text3))
    });
    search_box(
        key,
        TOOLBAR_H,
        10.0,
        7.0,
        TOOLBAR_R,
        t.surface_alt,
        (t.hair, t.sep),
        13.0,
        t.text3,
        input,
        clear,
    )
    .continuous_corners()
}

#[allow(clippy::too_many_arguments)]
pub fn search_input(
    key: &str,
    edit: &TextEdit,
    font: TextStyle,
    a11y_label: &str,
    placeholder: &str,
    placeholder_color: Color,
    t: Theme,
    on_edit: impl Fn(&mut Lyra) -> &mut TextEdit + 'static,
) -> El {
    text_input(edit, font)
        .key(key)
        .label(a11y_label)
        .grow(1.0)
        .shrink()
        .single_line()
        .placeholder(placeholder, placeholder_color)
        .color(t.text)
        .on_edit(on_edit)
}

/// Wraps a single-line [`search_input`] in a stable-keyed container so an optional inline
/// Tab-complete ghost suffix renders subpixel-aligned behind the caret without changing the
/// input's tree path (preserving focus across ghost show/hide).
pub fn ghost_input(input: El, typed: &str, suffix: Option<&str>, font: TextStyle, t: Theme) -> El {
    let ghost = suffix.filter(|s| !s.is_empty()).map(|suffix| {
        let full = format!("{typed}{suffix}");
        let ghost_color = t.text3.alpha(if t.dark { 0.62 } else { 0.58 });
        pin_fill(el().key("search-ghost-clip"))
            .clip_fade_x_edges(0.0, 14.0)
            .a11y_hidden()
            .child(
                text(full.clone())
                    .key("search-ghost")
                    .font(font)
                    .color(Color::TRANSPARENT)
                    .spans(vec![
                        rune::Span::new(typed.len(), full.len()).color(ghost_color),
                    ])
                    .a11y_hidden(),
            )
    });
    el().key("search-input-wrap")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child_opt(ghost)
        .child(input.w_full())
}

/// The frame around a [`search_input`]. The input is only as tall as its text and stops short of
/// the clear button; as a textbox, the frame passes presses around it on to the input.
#[allow(clippy::too_many_arguments)]
pub fn search_box(
    key: &str,
    h: f32,
    px: f32,
    gap: f32,
    radius: f32,
    fill: Color,
    border: (f32, Color),
    icon_size: f32,
    icon_color: Color,
    input: El,
    clear_btn: Option<El>,
) -> El {
    row()
        .key(key)
        .w_full()
        .h(h)
        .px(px)
        .gap(gap)
        .center_y()
        .radius(radius)
        .fill(fill)
        .border(border.0, border.1)
        .role("textbox")
        .child(ic(&icons::SEARCH, icon_size, icon_color))
        .child(input)
        .child_opt(clear_btn)
}

/// Where a toast sits. The toast rises into it and leaves with it.
pub fn toast_slot(slot: El, toast: El) -> El {
    let rise = || Transition::offset(0.0, 10.0).combined(Transition::opacity());
    let (fade_in, fade_out) = theme::quick_fade();
    slot.key("toast-slot")
        .center()
        .transition(Transition::asymmetric(Transition::identity(), rise()))
        .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
        .transition_opacity_motion(fade_in, fade_out)
        .child(
            toast
                .transition(rise())
                .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
                .transition_opacity_motion(fade_in, fade_out),
        )
}

pub fn toast_capsule(
    title: &str,
    kind: crate::app::ToastKind,
    action: Option<crate::app::ToastAction>,
    win_w: f32,
    t: Theme,
) -> El {
    let g = t.glass;
    let (glyph_icon, glyph_color, border, role) = match kind {
        crate::app::ToastKind::Success => (&icons::CHECK, t.green, t.sep, "status"),
        crate::app::ToastKind::Info => (&icons::INFO, t.accent_text, t.sep, "status"),
        crate::app::ToastKind::Error => (&icons::ALERT, t.red, t.red.alpha(0.48), "alert"),
    };
    let max_w = (win_w - 32.0).clamp(180.0, 440.0);
    let (action_label, action_reserve) = match action {
        Some(crate::app::ToastAction::AddRest) => (tr!("action.add_the_rest"), 110.0),
        Some(_) => (tr!("action.undo"), 60.0),
        None => ("", 0.0),
    };
    let text_max_w = (max_w - 28.0 - 14.0 - 8.0 - action_reserve).max(100.0);
    let action_btn = action.map(|act| {
        el().key("toast-action")
            .h(22.0)
            .px(9.0)
            .center()
            .radius(11.0)
            .fill(t.control)
            .border(t.hair, t.sep)
            .hover(t.hover)
            .press(t.press)
            .press_scale(0.95)
            .motion(theme::SNAP)
            .role("button")
            .label(action_label)
            .focusable(true)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut Lyra| match act {
                crate::app::ToastAction::UndoDeleteSmartPlaylist => {
                    s.undo_delete_smart_playlist();
                }
                crate::app::ToastAction::UndoHideDuplicates => {
                    s.undo_hide_duplicates();
                }
                crate::app::ToastAction::AddRest => s.add_rest_of_last_playlist(),
            })
            .child(label(action_label, theme::SMALL_STRONG, t.accent_text))
    });
    let capsule = row()
        .key("toast")
        .min_h(32.0)
        .max_w(max_w)
        .px(14.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .radius(16.0)
        .continuous_corners()
        .border(t.hair, border)
        .fill(if g.solid { g.opaque } else { g.button })
        .role(role)
        .label(title)
        .child(ic(glyph_icon, 13.5, glyph_color))
        .child(
            text(title)
                .font(theme::SMALL_STRONG)
                .color(t.text)
                .max_w(text_max_w)
                .shrink()
                .min_w(0.0)
                .wrap()
                .max_lines(3),
        )
        .child_opt(action_btn);
    if g.solid || t.glass_plain {
        capsule
    } else {
        capsule.backdrop_blur(BackdropBlur::new(16.0).saturate(g.saturate))
    }
}

// ── Quality badges & honest stream readout ───────────────────────────────────

pub fn format_khz(hz: u32) -> String {
    let khz = hz as f64 / 1000.0;
    if khz.fract() == 0.0 {
        format!("{khz:.0} kHz")
    } else {
        format!("{khz:.1} kHz")
    }
}

/// [`StreamQuality::channels_label`] in the user's language.
pub fn channels_label(q: &StreamQuality) -> Option<&'static str> {
    Some(match q.channels_label()? {
        "Mono" => tr!("sound.mono"),
        "Stereo" => tr!("sound.stereo"),
        "Atmos → Stereo" => tr!("sound.atmos_stereo"),
        "7.1.4 → Binaural" => tr!("sound.atmos_binaural"),
        "Binaural" => tr!("sound.binaural"),
        "Dolby Audio → Stereo" => tr!("sound.dolby_audio_stereo"),
        layout => layout,
    })
}

/// Formats a [`StreamQuality`] cleanly as e.g. `"ALAC 24-bit/192 kHz"`, `"AAC 256 kbps"`,
/// `"Dolby Atmos"`, `"Dolby Atmos Spatial"`, or `"Dolby Atmos 5.1"`.
pub fn format_stream_quality(q: &StreamQuality) -> String {
    if q.is_atmos() {
        if q.spatial {
            return tr!("label.atmos_spatial").into();
        }
        return match q.channels {
            Some(6) => tr!("label.atmos_5_1").into(),
            Some(8) => tr!("label.atmos_7_1").into(),
            _ => tr!("label.atmos").into(),
        };
    }
    if q.is_dolby_audio() {
        return match q.channels {
            Some(6) => tr!("label.dolby_audio_5_1").into(),
            _ => tr!("label.dolby_audio").into(),
        };
    }
    let mut out = String::with_capacity(24);
    for ch in q.codec.chars() {
        out.push(ch.to_ascii_uppercase());
    }
    match (q.bit_depth, q.sample_rate, q.bitrate_kbps) {
        (Some(b), Some(r), _) => {
            out.push_str(&tr!("sound.bits_rate", bits = b, rate = format_khz(r)));
        }
        (_, _, Some(k)) => {
            let _ = write!(out, " {k} kbps");
        }
        _ => {}
    }
    out
}

/// Quiet grey stream format readout with a small lossless or Dolby glyph (used in the toolbar LCD
/// and full-screen Now Playing).
pub fn stream_readout(key: &str, q: &StreamQuality, color: Color) -> El {
    let title = format_stream_quality(q);
    let glyph = if q.is_lossless() {
        Some(&icons::WAVE)
    } else if q.is_dolby() {
        Some(&icons::DOLBY)
    } else {
        None
    };
    row()
        .key(key)
        .gap(4.0)
        .center_y()
        .role("status")
        .label(title.as_str())
        .child_opt(glyph.map(|i| ic(i, 11.0, color)))
        .child(label(title, theme::NUM_TINY, color))
}

pub fn monochrome_badge(key: &str, icon_: &'static Icon, title: &str, t: Theme) -> El {
    row()
        .key(key)
        .h(20.0)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .radius(4.0)
        .border(t.hair, t.badge_border)
        .role("status")
        .label(title)
        .child(ic(icon_, 10.5, t.text2))
        .child(label(title, theme::TINY, t.text2))
}

const BETA_TEXT: TextStyle = TextStyle::new(9.5, 650.0).tracking(0.4);

fn beta_pill(key: &str, fill: Color, border: Color, ink: Color, t: Theme) -> El {
    el().key(key)
        .h(16.0)
        .px(5.0)
        .center()
        .radius(4.0)
        .fill(fill)
        .border(t.hair, border)
        .role("status")
        .label(tr!("label.beta"))
        .child(label(tr!("label.beta_badge"), BETA_TEXT, ink))
}

/// Neutral surface Beta badge (`>= 5.4:1` contrast across Standard Dark/Light and all built-in palettes).
pub fn beta_badge(key: &str, t: Theme) -> El {
    beta_pill(key, t.control, t.badge_border, t.text, t)
}

pub fn trait_badges(key: &str, traits: AudioTraits, t: Theme) -> El {
    let lossless = if traits.hi_res_lossless {
        Some(("hires", tr!("label.hi_res_lossless")))
    } else if traits.lossless {
        Some(("lossless", tr!("label.lossless")))
    } else {
        None
    };
    row()
        .key(key)
        .gap(6.0)
        .center_y()
        .child_opt(
            lossless.map(|(k, l)| monochrome_badge(&format!("{key}-{k}"), &icons::WAVE, l, t)),
        )
        .child_opt(traits.atmos.then(|| {
            monochrome_badge(
                &format!("{key}-atmos"),
                &icons::DOLBY,
                tr!("label.atmos"),
                t,
            )
        }))
        .child_opt(traits.dolby_audio.then(|| {
            monochrome_badge(
                &format!("{key}-dolby-audio"),
                &icons::DOLBY,
                tr!("label.dolby_audio"),
                t,
            )
        }))
}

fn explicit_badge_sized(side: f32, radius: f32, font_size: f32, fill: Color, ink: Color) -> El {
    el().size(side, side)
        .radius(radius)
        .center()
        .fill(fill)
        .label(tr!("label.explicit"))
        .child(label("E", TextStyle::new(font_size, 750.0), ink))
}

fn explicit_badge(fill: Color, ink: Color) -> El {
    explicit_badge_sized(14.0, 3.0, 9.0, fill, ink)
}

pub fn explicit_mark(t: Theme) -> El {
    explicit_badge(t.control, t.text2)
}

pub fn explicit_mark_hero(t: Theme) -> El {
    explicit_badge_sized(17.0, 4.0, 10.5, t.control, t.text2)
}

pub fn explicit_mark_light() -> El {
    explicit_badge(Color::WHITE.alpha(0.18), Color::WHITE.alpha(0.75))
}

pub fn title_with_explicit(
    title: &str,
    font: TextStyle,
    color: Color,
    gap: f32,
    explicit: bool,
    light_badge: bool,
    t: Theme,
) -> El {
    title_row(None, title, font, color, gap, explicit, light_badge, t)
}

/// [`Self::title_with_explicit`] for now-playing titles that can marquee only when they
/// overflow their measured viewport while playback and the visibility/motion gates allow it.
#[allow(clippy::too_many_arguments)]
pub fn title_with_explicit_marquee(
    s: &Lyra,
    slot: crate::ui::marquee::Slot,
    title: &str,
    font: TextStyle,
    color: Color,
    gap: f32,
    explicit: bool,
    light_badge: bool,
    t: Theme,
) -> El {
    title_row(
        Some((s, slot)),
        title,
        font,
        color,
        gap,
        explicit,
        light_badge,
        t,
    )
}

#[allow(clippy::too_many_arguments)]
fn title_row(
    marquee: Option<(&Lyra, crate::ui::marquee::Slot)>,
    title: &str,
    font: TextStyle,
    color: Color,
    gap: f32,
    explicit: bool,
    light_badge: bool,
    t: Theme,
) -> El {
    let title_el = match marquee {
        Some((s, slot)) => crate::ui::marquee::title(s, title, font, color, slot, t.reduced_motion),
        None => label(title, font, color).shrink().min_w(0.0).truncate(),
    };
    row()
        .w_full()
        .min_w(0.0)
        .gap(gap)
        .center_y()
        .child(title_el)
        .child_opt(explicit.then(|| {
            if light_badge {
                explicit_mark_light()
            } else {
                explicit_mark(t)
            }
        }))
}

// ── Equaliser ────────────────────────────────────────────────────────────────

static EQ_A: [Beat; 3] = [
    Beat::new(0.0).translate(0.0, 8.0),
    Beat::new(0.42).translate(0.0, 1.0),
    Beat::new(0.84).translate(0.0, 8.0),
];
static EQ_B: [Beat; 3] = [
    Beat::new(0.0).translate(0.0, 3.0),
    Beat::new(0.31).translate(0.0, 9.0),
    Beat::new(0.62).translate(0.0, 3.0),
];
static EQ_C: [Beat; 3] = [
    Beat::new(0.0).translate(0.0, 6.0),
    Beat::new(0.55).translate(0.0, 0.0),
    Beat::new(1.10).translate(0.0, 6.0),
];

/// Three compact animated level bars for the active track row; still when paused.
pub fn equalizer(key: &str, playing: bool, c: Color) -> El {
    const BARS: [(&str, &[Beat], f32); 3] =
        [("b0", &EQ_A, 5.0), ("b1", &EQ_B, 2.0), ("b2", &EQ_C, 6.0)];
    let mut r = row()
        .key(key)
        .size(13.0, 12.0)
        .gap(2.0)
        .items_end()
        .clip_rounded(1.0)
        .a11y_hidden();
    for (k, beats, rest) in BARS {
        let bar = el().key(k).w(2.6).h(12.0).radius(1.3).fill(c);
        r = r.child(if playing {
            // The bars are tiny: half the frames look the same and leave the window still between.
            bar.looping(LoopSpec::sequence(Sequence::new(beats).repeating()).fps(30.0))
        } else {
            bar.offset(0.0, rest)
        });
    }
    r
}

// ── Artwork ──────────────────────────────────────────────────────────────────

pub(super) fn artwork_loader(art: &Artwork, px: u32) -> El {
    let art = art.clone();
    pin_fill(el().key(format!("load-{px}-{}", art.url_template))).on_visible(
        move |s: &mut Lyra, visible, _| {
            if visible {
                s.want_art(Some(&art), px);
            }
        },
    )
}

pub fn artwork_surface(
    s: &Lyra,
    art: Option<&Artwork>,
    w: f32,
    h: f32,
    radius: f32,
    bordered: bool,
    t: Theme,
) -> El {
    let base = el()
        .size(w, h)
        .radius(radius)
        .clip_rounded(radius)
        .role("img");
    let content = if let Some(a) = s.art.get(art) {
        base.pixels_fit(&a.px, SurfaceFit::Fill)
    } else {
        let bg = theme::placeholder_bg(art, t);
        let note_color = if bg.luminance() > 0.35 {
            Color::BLACK.alpha(if bordered { 0.30 } else { 0.28 })
        } else {
            Color::WHITE.alpha(if bordered { 0.32 } else { 0.30 })
        };
        let note_size = if bordered {
            (w.min(h) * 0.34).clamp(12.0, 56.0)
        } else {
            (w.min(h) * 0.30).clamp(18.0, 64.0)
        };
        let loader = art
            .filter(|a| !a.url_template.is_empty())
            .map(|art| artwork_loader(art, crate::art::art_side(w.max(h))));
        base.fill(bg)
            .center()
            .child_opt(loader)
            .child(ic(&icons::NOTE, note_size, note_color))
    };
    if bordered {
        content.child(artwork_border(radius, t))
    } else {
        content
    }
}

/// [`artwork_surface`] for a place that shows one song after another. The new cover takes its
/// place at once and the old one fades off it, so nothing behind shows through.
#[allow(clippy::too_many_arguments)]
pub fn crossfade_artwork_surface(
    s: &Lyra,
    art: Option<&Artwork>,
    w: f32,
    h: f32,
    radius: f32,
    bordered: bool,
    surface: &str,
    t: Theme,
) -> El {
    let cover = art.zip(s.art.get(art)).map(|(art, a)| {
        pin_fill(el().key(format!("cover-{}", art.url_template)))
            .radius(radius)
            .clip_rounded(radius)
            .pixels_fit(&a.px, SurfaceFit::Fill)
            .a11y_hidden()
            .transition(Transition::opacity())
            .transition_motion(
                Curve::tween(0.24, Easing::EASE_OUT),
                Curve::tween(0.30, Easing::EASE_IN_OUT),
            )
    });
    artwork_surface(s, art, w, h, radius, false, t)
        .child_opt(cover)
        .child_opt(s.now.as_ref().filter(|_| w.min(h) >= 128.0).and_then(|tr| {
            motion_cover(
                s,
                art,
                &MotionTarget::Song(tr.id.clone()),
                surface,
                radius,
                t,
            )
        }))
        .child_opt(bordered.then(|| artwork_border(radius, t).key("rim")))
}

/// Tracks one mounted cover surface while it intersects the viewport, keeping
/// partially clipped artwork moving until its last rendered pixel leaves.
fn surface_film_layer(
    layer: El,
    key: &str,
    token: crate::motion::SurfaceToken,
    target: MotionTarget,
) -> El {
    let (show_key, hide_key, remove_key) = (key.to_owned(), key.to_owned(), key.to_owned());
    let (show_token, hide_token, remove_token) = (token.clone(), token.clone(), token);
    let show_target = target.clone();
    layer
        .on_intersection(
            rune::IntersectionSpec::new(),
            move |s: &mut Lyra, entry, tx| {
                if entry.is_intersecting {
                    s.show_film_surface(&show_key, &show_token, show_target.clone());
                } else {
                    s.hide_film_surface(&hide_key, &hide_token, tx);
                }
                tx.live_only();
            },
        )
        .on_unmount(move |s: &mut Lyra, tx| {
            s.remove_film_surface(&remove_key, &remove_token, tx);
            tx.live_only();
        })
}

/// Overlay a resource's loop on its still artwork.
pub fn motion_cover(
    s: &Lyra,
    art: Option<&Artwork>,
    target: &MotionTarget,
    surface: &str,
    radius: f32,
    t: Theme,
) -> Option<El> {
    let key = &art?.url_template;
    if t.reduced_motion || key.is_empty() || !s.can_animate(target) {
        return None;
    }
    let layer = |name| pin_fill(el().key(format!("{name}-{key}"))).a11y_hidden();
    let token = crate::motion::SurfaceToken::new(surface);
    match s.films.get(key) {
        #[cfg(not(all(target_os = "linux", feature = "real")))]
        Some(Some(crate::motion::FilmRef::Player(player))) => Some(surface_film_layer(
            layer("film")
                .radius(radius)
                .clip_rounded(radius)
                .video(player, SurfaceFit::Fill)
                .transition(Transition::opacity()),
            key,
            token,
            target.clone(),
        )),
        #[cfg(any(all(target_os = "linux", feature = "real"), test))]
        Some(Some(crate::motion::FilmRef::Pixels(pixels))) => Some(surface_film_layer(
            layer("film")
                .radius(radius)
                .clip_rounded(radius)
                .pixels_fit(pixels, SurfaceFit::Fill)
                .transition(Transition::opacity()),
            key,
            token,
            target.clone(),
        )),
        Some(None) if !s.films.is_loading(key) => None,
        Some(None) | None => Some(surface_film_layer(
            layer("want-film"),
            key,
            token,
            target.clone(),
        )),
    }
}

/// The selection behind the active segment of a segmented control, to add before its label. It
/// slides over from the segment that had it. Paint the active segment before its siblings
/// so the pill also stays behind their labels. `id` must be unique in the window.
pub fn sliding_pill(id: &str, radius: f32) -> El {
    pin_fill(el().key("pill"))
        .radius(radius)
        .continuous_corners()
        .matched(id)
        .matched_in_place()
        .matched_motion(theme::TAB_SLIDE)
        .a11y_hidden()
}

/// The hairline drawn over a cover's edge.
pub fn artwork_border(radius: f32, t: Theme) -> El {
    pin_fill(el())
        .radius(radius)
        .border(t.hair, t.art_border)
        .a11y_hidden()
}

pub fn artwork(s: &Lyra, art: Option<&Artwork>, w: f32, h: f32, radius: f32, t: Theme) -> El {
    artwork_surface(s, art, w, h, radius, true, t)
}

/// Whether `p` should display the signature Favorite Songs gradient star cover when artwork is absent.
pub fn is_favorite_playlist_art(p: &Playlist) -> bool {
    crate::app::is_favorite_songs(p)
}

/// Signature Apple Music-style Favorite Songs cover art: warm-to-deep accent gradient,
/// centered crisp white star, and matching `t.art_border` rim.
pub fn favorite_songs_artwork(w: f32, h: f32, radius: f32, bordered: bool, t: Theme) -> El {
    let [l, c, hue] = theme::to_oklch(t.accent);
    let top = theme::oklch_gamut((l + 0.08).min(0.74), (c * 1.02).min(0.24), hue + 8.0);
    let mid = t.accent;
    let bot = theme::oklch_gamut((l - 0.17).max(0.30), (c * 0.92).min(0.22), hue - 10.0);
    let star_size = (w.min(h) * 0.44).clamp(11.0, 96.0);
    let base = el()
        .size(w, h)
        .radius(radius)
        .clip_rounded(radius)
        .role("img")
        .label("Favorite Songs")
        .linear_gradient(PI * 0.78, [(0.0, top), (0.48, mid), (1.0, bot)])
        .center()
        .child(ic(&FAVORITE_STAR, star_size, Color::WHITE.alpha(0.96)));
    if bordered {
        base.child(
            pin_fill(el())
                .radius(radius)
                .border(t.hair, t.art_border)
                .a11y_hidden(),
        )
    } else {
        base
    }
}

/// Playlist cover artwork, falling back to the signature Favorite Songs gradient card when
/// `p` is Apple's Favorite Songs playlist without custom artwork.
pub fn playlist_artwork(s: &Lyra, p: &Playlist, w: f32, h: f32, radius: f32, t: Theme) -> El {
    if is_favorite_playlist_art(p)
        && p.artwork.as_ref().is_none_or(|a| a.url_template.is_empty())
        && s.art.get(p.artwork.as_ref()).is_none()
    {
        favorite_songs_artwork(w, h, radius, true, t)
    } else {
        artwork(s, p.artwork.as_ref(), w, h, radius, t)
    }
}

pub fn thumb(s: &Lyra, track: &Track, side: f32, t: Theme) -> El {
    artwork(s, track.artwork.as_ref(), side, side, 4.0, t)
}

// ── Cards ────────────────────────────────────────────────────────────────────

pub fn matched_id(scope: &str, id: &str) -> String {
    format!("art:{scope}:{id}")
}

#[derive(Clone, Copy)]
pub enum ItemRef<'a> {
    Album(&'a Album),
    Playlist(&'a Playlist),
    Artist(&'a Artist),
    Station(&'a Station),
    Track(&'a Track),
}

impl<'a> From<&'a Item> for ItemRef<'a> {
    fn from(item: &'a Item) -> Self {
        match item {
            Item::Album(a) => Self::Album(a),
            Item::Playlist(p) => Self::Playlist(p),
            Item::Artist(a) => Self::Artist(a),
            Item::Station(s) => Self::Station(s),
            Item::Track(t) => Self::Track(t),
        }
    }
}

impl<'a> ItemRef<'a> {
    pub fn id(self) -> &'a str {
        match self {
            Self::Album(a) => &a.id,
            Self::Playlist(p) => &p.id,
            Self::Artist(a) => &a.id,
            Self::Station(s) => &s.id,
            Self::Track(t) => &t.id,
        }
    }

    pub fn title(self) -> &'a str {
        match self {
            Self::Album(a) => &a.title,
            Self::Playlist(p) => &p.title,
            Self::Artist(a) => &a.name,
            Self::Station(s) => &s.name,
            Self::Track(t) => &t.title,
        }
    }

    pub fn subtitle(self) -> &'a str {
        match self {
            Self::Album(a) => &a.artist,
            Self::Playlist(p) => &p.curator,
            Self::Artist(a) => a.genre.as_deref().unwrap_or(tr!("label.artist")),
            Self::Station(s) => s.tagline.as_deref().unwrap_or(if s.is_live {
                tr!("label.live_radio")
            } else {
                tr!("label.station")
            }),
            Self::Track(t) => &t.artist,
        }
    }

    pub fn artwork(self) -> Option<&'a Artwork> {
        match self {
            Self::Album(a) => a.artwork.as_ref(),
            Self::Playlist(p) => p.artwork.as_ref(),
            Self::Artist(a) => a.artwork.as_ref(),
            Self::Station(s) => s.artwork.as_ref(),
            Self::Track(t) => t.artwork.as_ref(),
        }
    }

    pub fn disabled(self) -> bool {
        matches!(self, Self::Track(track) if !track.playable() && !track.is_music_video)
    }

    /// The title as assistive technology hears it, with an album's explicit rating.
    pub fn accessible_label(self) -> Cow<'a, str> {
        match self {
            Self::Album(album) => Cow::Owned(album_card_label(album)),
            Self::Track(track) if track.is_music_video => {
                Cow::Owned(tr!("action.watch_video", title = track.title))
            }
            _ => Cow::Borrowed(self.title()),
        }
    }

    pub fn action(self, element: El, on_press: impl Fn(&mut Lyra) + 'static) -> El {
        let element = element.role("button").label(self.accessible_label());
        if self.disabled() {
            element.disabled(true).opacity(0.5)
        } else {
            element.focusable(true).on_press(on_press)
        }
    }

    pub fn is_album(self) -> bool {
        matches!(self, Self::Album(_))
    }
}

enum CardAction {
    Album(String),
    Playlist(String),
    Artist(Box<Artist>),
    Station(Box<Station>),
    Track(Box<Track>),
}

impl CardAction {
    fn from_ref(item: ItemRef<'_>) -> Self {
        match item {
            ItemRef::Album(a) => Self::Album(a.id.clone()),
            ItemRef::Playlist(p) => Self::Playlist(p.id.clone()),
            ItemRef::Artist(a) => Self::Artist(Box::new((*a).clone())),
            ItemRef::Station(st) => Self::Station(Box::new(st.clone())),
            ItemRef::Track(t) => Self::Track(Box::new(t.clone())),
        }
    }

    fn run(&self, s: &mut Lyra, matched: String) {
        match self {
            Self::Album(id) => {
                let id = id.trim();
                if is_openable_album_id(id) {
                    s.go_from(Page::Album(id.to_string()), matched);
                }
            }
            Self::Playlist(id) => {
                let id = id.trim();
                if !id.is_empty() {
                    s.go_from(Page::Playlist(id.to_string()), matched);
                }
            }
            Self::Artist(artist) => s.open_item(&Item::Artist((**artist).clone()), matched),
            Self::Station(st) => s.open_station((**st).clone()),
            Self::Track(t) if t.is_music_video => s.open_video(t),
            Self::Track(t) => s.play_tracks(vec![(**t).clone()], Start::Track(0)),
        }
    }

    /// What the card's menu is for. Stations have none.
    fn menu(&self) -> Option<MenuTarget> {
        Some(match self {
            Self::Album(id) => MenuTarget::Album(id.clone()),
            Self::Playlist(id) => MenuTarget::Playlist(id.clone()),
            Self::Artist(artist) => MenuTarget::Artist(artist.id.clone()),
            Self::Track(track) => MenuTarget::Track {
                track: track.clone(),
                playlist: None,
            },
            Self::Station(_) => return None,
        })
    }

    fn play(&self, s: &mut Lyra) {
        match self {
            Self::Album(id) => s.play_album(id, Start::Play),
            Self::Playlist(id) => s.play_playlist(id, Start::Play),
            Self::Artist(artist) => s.open_item(&Item::Artist((**artist).clone()), String::new()),
            Self::Station(st) => s.open_station((**st).clone()),
            Self::Track(t) if t.is_music_video => s.open_video(t),
            Self::Track(t) => s.play_tracks(vec![(**t).clone()], Start::Track(0)),
        }
    }
}

pub fn card_hover_play(blurred: bool) -> El {
    card_hover_btn("play", blurred)
        .pin(None, None, Some(8.0), Some(8.0))
        .child(ic(&icons::PLAY, 13.0, Color::WHITE).offset(1.0, 0.0))
}

/// A round button over a cover, shown while the pointer is on the card.
fn card_hover_btn(key: &str, blurred: bool) -> El {
    let button = el()
        .key(key)
        .size(32.0, 32.0)
        .radius(16.0)
        .center()
        .fill(Color::BLACK.alpha(0.62))
        .group_opacity(0.0, 1.0);
    if blurred {
        button
            .backdrop_blur(8.0)
            .hover(Color::BLACK.alpha(0.78))
            .hover_scale(1.08)
            .press_scale(0.94)
            .motion(theme::SNAP)
    } else {
        button
    }
}

/// Distinguish album versions in focus/assistive technology as well as visually.
pub fn album_card_label(album: &Album) -> String {
    if album.explicit {
        format!("{} · {}", album.title, tr!("label.explicit"))
    } else {
        album.title.clone()
    }
}

pub fn card_meta(title: &str, subtitle: &str, w: f32, sub_color: Color, t: Theme) -> El {
    card_meta_with_explicit(title, subtitle, w, sub_color, false, t)
}

/// Keep the album rating in the lower right of its card, outside the
/// truncated subtitle, so two otherwise identical versions are distinct.
pub fn card_meta_with_explicit(
    title: &str,
    subtitle: &str,
    w: f32,
    sub_color: Color,
    explicit: bool,
    t: Theme,
) -> El {
    let subtitle = label(subtitle, theme::CARD_SUB, sub_color).truncate();
    col()
        .key("card-meta")
        .w(w)
        .gap(2.0)
        .items_start()
        .child(label(title, theme::CARD_TITLE, t.text).w(w).truncate())
        .child(if explicit {
            row()
                .w(w)
                .gap(4.0)
                .center_y()
                .child(subtitle.key("card-subtitle").grow(1.0).shrink().min_w(0.0))
                .child(explicit_mark(t).key("card-explicit"))
        } else {
            subtitle.w(w)
        })
}

/// Attaches a shared-element flight identity unless suppressed for this navigation commit
/// (for example when the departing or entering detail page's hero is scrolled out of view).
pub fn apply_flight_match(e: El, s: &Lyra, mid: String) -> El {
    if mid.is_empty() || s.is_match_suppressed(&mid) {
        e
    } else {
        let motion = match &s.artwork_flights {
            Some(ids) if !ids.contains(&mid) => rune::Anim::INSTANT,
            _ => theme::FLIGHT.into(),
        };
        e.matched(mid).matched_motion(motion)
    }
}

// Search shelves and their first grid row share artwork IDs. Use the
// artwork's clipped, drawn visibility when picking the source of a filter flight.
fn search_filter_artwork(s: &Lyra, art: El, mid: String) -> El {
    let seq = s.page_seq();
    let filter = s.search_filter;
    let on_screen = rune::IntersectionSpec::new()
        .root("scroll")
        .root_margin([-super::TOP, 0.0, -(super::BAR_H + 2.0 * super::INSET), 0.0])
        .threshold(0.99);
    let unmount_id = mid.clone();
    art.on_intersection(on_screen, move |s: &mut Lyra, entry, tx| {
        if s.page_seq() == seq && s.search_filter == filter {
            if entry.intersection_ratio >= 0.99 {
                s.visible_search_artwork.insert(mid.clone());
            } else {
                s.visible_search_artwork.remove(&mid);
            }
        }
        tx.live_only();
    })
    .on_unmount(move |s: &mut Lyra, tx| {
        if s.page_seq() == seq && s.search_filter == filter {
            s.visible_search_artwork.remove(&unmount_id);
        }
        tx.live_only();
    })
}

pub fn item_card_ref(
    s: &Lyra,
    item: ItemRef<'_>,
    scope: &str,
    w: f32,
    key_override: Option<&str>,
    t: Theme,
) -> El {
    item_card_ref_guarded(s, item, scope, w, key_override, true, t)
}

/// Like [`item_card_ref`], but omits shared-element flight matching when `allow_match` is false
/// (for repeated or empty item IDs within a shelf or grid).
pub fn item_card_ref_guarded(
    s: &Lyra,
    item: ItemRef<'_>,
    scope: &str,
    w: f32,
    key_override: Option<&str>,
    allow_match: bool,
    t: Theme,
) -> El {
    let id = item.id();
    let mid = if allow_match && !id.trim().is_empty() {
        matched_id(scope, id)
    } else {
        String::new()
    };
    let round = matches!(item, ItemRef::Artist(_));
    let radius = if round { w / 2.0 } else { 8.0 };
    let art = if s.is_return_match_staged(&mid) {
        let seq = s.page_seq();
        el().key("art-staged").size(w, w).radius(radius).on_mount(
            move |s: &mut Lyra, tx: &mut rune::Tx| {
                if let Some(target_y) = s.finish_flight_stage(seq) {
                    tx.animated();
                    tx.scroll_to_instant_f64(Lyra::scroll_anchor_key(seq), 0.0, target_y);
                } else {
                    tx.live_only();
                }
            },
        )
    } else {
        let base = match item {
            ItemRef::Playlist(p) => playlist_artwork(s, p, w, w, radius, t),
            // Back starts at the wide hero. Keep the face in that crop
            // until the frame returns to its square proportions.
            ItemRef::Artist(a) => artwork(s, a.artwork.as_ref(), w, w, radius, t)
                .surface_anchor(rune::Align::Center, rune::Align::Start),
            _ => artwork(s, item.artwork(), w, w, radius, t),
        }
        .key("art");
        let art = apply_flight_match(base, s, mid.clone());
        if !mid.is_empty()
            && s.page == crate::app::Page::Search
            && matches!(
                scope,
                "res-albums" | "res-artists" | "res-playlists" | "res-stations"
            )
        {
            search_filter_artwork(s, art, mid.clone())
        } else {
            art
        }
    };
    let action = Rc::new(CardAction::from_ref(item));
    let is_video = matches!(item, ItemRef::Track(track) if track.is_music_video);
    let play = (!round && !item.disabled() && !is_video).then(|| {
        let play_action = Rc::clone(&action);
        card_hover_play(!t.glass.solid)
            .role("button")
            .label(tr!("action.play_item", title = item.accessible_label()))
            .on_press(move |s: &mut Lyra| play_action.play(s))
    });
    let key = key_override
        .map(str::to_string)
        .unwrap_or_else(|| format!("card-{scope}-{id}"));
    let menu = action.menu().map(Rc::new);
    // A round cover has no corner for the button. Its menu opens with a right-click alone.
    let more = menu.clone().filter(|_| !round).map(|target| {
        let look = card_hover_btn("more", !t.glass.solid).pin(Some(8.0), None, None, Some(8.0));
        let anchor = format!("more-{key}");
        look.key(anchor.clone())
            .role("button")
            .label(tr!("action.options_for", title = item.accessible_label()))
            .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                menu::open(s, tx, (*target).clone(), anchor.clone());
            })
            .child(ic(&icons::MORE, 16.0, Color::WHITE))
    });
    let art_box = el()
        .key("art-box")
        .size(w, w)
        .radius(radius)
        .shadow(3.0, 12.0, t.shadow_soft)
        .hover_scale(1.02)
        .motion(theme::SNAP)
        .child(art)
        .child_opt(play)
        .child_opt(more);
    let anchor = if round {
        key.clone()
    } else {
        format!("more-{key}")
    };
    let mut c = col()
        .key(key)
        .w(w)
        .gap(7.0)
        .hover_group()
        .child(art_box)
        .child(card_meta_with_explicit(
            item.title(),
            item.subtitle(),
            w,
            t.text2,
            matches!(item, ItemRef::Album(a) if a.explicit),
            t,
        ));
    if round {
        c = c.items_center();
    }
    if let Some(target) = menu {
        c = c.on_secondary_press(move |s: &mut Lyra, _, tx: &mut rune::Tx| {
            menu::open(s, tx, (*target).clone(), anchor.clone());
        });
    }
    item.action(c, move |s| action.run(s, mid.clone()))
}

// ── Layout helpers ───────────────────────────────────────────────────────────

/// Responsive square-card grid sizing: returns `(columns, card_width, horizontal_gap)`.
pub fn grid_metrics(w: f32, wide_gap: f32, max_card: f32) -> (usize, f32, f32) {
    let gap = if w < 440.0 { 12.0 } else { wide_gap };
    let target = if w < 520.0 { 148.0 } else { max_card - 36.0 };
    let min_cols = if w < 290.0 { 1.0 } else { 2.0 };
    let cols = ((w + gap) / (target + gap)).floor().max(min_cols);
    let card = ((w - gap * (cols - 1.0)) / cols)
        .floor()
        .clamp(max_card - 90.0, max_card);
    (cols as usize, card, gap)
}

pub fn page_header(title: &str, subtitle: Option<&str>, t: Theme) -> El {
    row()
        .w_full()
        .items_end()
        .gap(12.0)
        .child(label(title, theme::PAGE_TITLE, t.text))
        .child_opt(subtitle.map(|sub| label(sub, theme::SMALL, t.text3).pb(4.0)))
}

pub fn section_title(title: &str, t: Theme) -> El {
    label(title, theme::SECTION, t.text)
}

pub fn scroll_col(key: &str, fade: f32) -> El {
    let c = col()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if fade > 0.0 {
        c.scroll_edge_fade(fade)
    } else {
        c
    }
}

pub fn horizontal_strip(key: &str, strip: El, fade: f32) -> El {
    let viewport = key.to_owned();
    el().key(key)
        .w_full()
        .scroll_x()
        .on_wheel_any(move |e, tx| {
            // Hand this contact to the shelf before the page sees a history
            // swipe (including X11 touchpads, which arrive without `e.precise`).
            // Leave notched wheels, touch, and momentum untouched so leftover
            // momentum from a panel-closing swipe is swallowed by the page's
            // gesture handler while the shelf's own momentum still scrolls it.
            // Rune still chains vertical scrolling to the enclosing page.
            if !e.touch && !e.notch && !e.momentum {
                tx.forward_wheel_to(&viewport);
            }
            false
        })
        .scroll_edge_fade(fade)
        .child(strip)
}

pub fn rise(e: El, i: usize) -> El {
    // Later rows arrive with the seventh, so a long page is never still arriving.
    const LAST_STEP: usize = 6;
    e.transition(Transition::offset(0.0, 10.0).combined(Transition::opacity()))
        .transition_motion(theme::GLIDE, rune::Spring::new(0.18, 0.0))
        .enter_delay(0.02 + 0.03 * i.min(LAST_STEP) as f32)
}

pub fn surface_card(key: &str, t: Theme) -> El {
    col()
        .key(key)
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .radius(10.0)
        .fill(t.surface)
        .border(t.hair, t.sep)
}

pub fn empty_state(key: &str, i: &'static Icon, title: &str, body: &str, t: Theme) -> El {
    col()
        .key(key)
        .w_full()
        .py(64.0)
        .gap(10.0)
        .items_center()
        .child(ic(i, 30.0, t.text3))
        .child(label(title, theme::H3, t.text))
        .child(label(body, theme::BODY, t.text2).max_w(420.0).wrap())
}

pub fn dark_empty_state(icon_: Option<&'static Icon>, title: &str, body: &str) -> El {
    col()
        .gap(8.0)
        .items_center()
        .child_opt(icon_.map(|i| ic(i, 28.0, Color::WHITE.alpha(0.45))))
        .child(label(title, theme::H3, Color::WHITE.alpha(0.85)))
        .child(label(body, theme::BODY, Color::WHITE.alpha(0.55)))
}

/// What went wrong, in words that help. An answer from Apple means that the connection works.
fn failure_detail(msg: &str) -> String {
    let clean = msg.trim().trim_end_matches('.');
    match clean.strip_prefix("network: ") {
        Some(status) if status.starts_with("HTTP ") => {
            tr!("page.apple_problem", status = status)
        }
        Some(_) => tr!("page.apple_unreachable").into(),
        None => {
            let text = i18n::error_text(msg.trim());
            if text.ends_with(['.', '。']) {
                text.into_owned()
            } else {
                tr!("error.sentence", message = text)
            }
        }
    }
}

pub fn failed_state(
    key: &str,
    icon_: &'static Icon,
    title: &str,
    msg: &str,
    with_retry: bool,
    t: Theme,
) -> El {
    let detail = failure_detail(msg);
    empty_state(key, icon_, title, &detail, t).child_opt(with_retry.then(|| {
        secondary_btn(
            &format!("{key}-retry"),
            None,
            tr!("action.try_again_button"),
            t,
        )
        .on_press(|s: &mut Lyra| s.retry_load())
    }))
}

pub fn skeleton(key: &str, w: f32, h: f32, r: f32, t: Theme) -> El {
    let shimmer = pin_fill(el())
        .linear_gradient(
            PI / 2.0,
            [
                (0.3, Color::WHITE.alpha(0.0)),
                (0.5, Color::WHITE.alpha(if t.dark { 0.05 } else { 0.45 })),
                (0.7, Color::WHITE.alpha(0.0)),
            ],
        )
        .looping(LoopSpec::slide(1.6, [-1.0, 0.0], [1.0, 0.0]));
    el().key(key)
        .size(w, h)
        .radius(r)
        .clip_rounded(r)
        .fill(t.control)
        .child(shimmer)
}

pub fn loading_cards(key: &str, t: Theme) -> El {
    let mut tiles = row().w_full().flex_wrap().gaps(18.0, 18.0);
    for k in ["sk-1", "sk-2", "sk-3", "sk-4"] {
        tiles = tiles.child(skeleton(k, 160.0, 160.0, 7.0, t));
    }
    col()
        .key(key)
        .w_full()
        .gap(18.0)
        .pt(16.0)
        .child(skeleton("sk-title", 200.0, 24.0, 6.0, t))
        .child(tiles)
}

pub fn loading_strip(key: &str, t: Theme) -> El {
    let mut tiles = row().w_full().gap(12.0);
    for k in ["sk-1", "sk-2", "sk-3"] {
        tiles = tiles.child(skeleton(k, 160.0, 88.0, 8.0, t));
    }
    col()
        .key(key)
        .w_full()
        .gap(18.0)
        .pt(8.0)
        .child(skeleton("sk-title", 180.0, 22.0, 6.0, t))
        .child(tiles)
}

#[allow(clippy::too_many_arguments)]
pub fn modal_sheet(
    inner: El,
    overlay_key: &str,
    scrim_key: &str,
    sheet_key: &str,
    title: &str,
    win_h: f32,
    t: Theme,
    on_dismiss: fn(&mut Lyra),
) -> El {
    let sheet = modal_panel(inner, sheet_key, title, win_h, t, on_dismiss);
    modal_layers(overlay_key, scrim_key, [sheet], t)
}

/// The sheet of a [`modal_sheet`].
pub fn modal_panel(
    inner: El,
    sheet_key: &str,
    title: &str,
    win_h: f32,
    t: Theme,
    on_dismiss: fn(&mut Lyra),
) -> El {
    let max_h = (win_h - 48.0).max(200.0);
    let mut sheet = glass(
        inner
            .key(sheet_key)
            .max_h(max_h)
            .clip_rounded(16.0)
            .role("dialog")
            .label(title),
        16.0,
        Tint::Panel,
        t,
    );
    if !t.glass.solid {
        sheet = sheet.fill(t.glass.bar.alpha((t.glass.bar.a + 0.08).min(0.96)));
    }
    let (fade_in, fade_out) = theme::quick_fade();
    sheet
        .transition(
            Transition::scale(0.96)
                .combined(Transition::offset(0.0, 10.0))
                .combined(Transition::opacity()),
        )
        .transition_motion(theme::SHEET_IN, theme::GLIDE_EXIT)
        .transition_opacity_motion(fade_in, fade_out)
        .modal(true, on_dismiss)
        .on_escape(move |s: &mut Lyra, _| on_dismiss(s))
}

/// Dims the window and centres `layers` over it, the last one in front.
pub fn modal_layers(
    overlay_key: &str,
    scrim_key: &str,
    layers: impl IntoIterator<Item = El>,
    t: Theme,
) -> El {
    let (fade_in, fade_out) = theme::quick_fade();
    let scrim = pin_fill(el().key(scrim_key))
        .fill(Color::BLACK.alpha(if t.dark { 0.46 } else { 0.22 }))
        .a11y_hidden();
    // The scrim and the sheet enter on their own. Both are removed with the overlay, so it is the
    // overlay that fades out.
    pin_fill(el().key(overlay_key))
        .transition(Transition::asymmetric(
            Transition::identity(),
            Transition::opacity(),
        ))
        .transition_opacity_motion(fade_in, fade_out)
        .child(scrim)
        .children(
            layers
                .into_iter()
                .map(|layer| pin_fill(el()).center().child(layer)),
        )
}

/// Zero-allocation formatter for virtual row keys into a stack buffer.
pub fn emit_indexed_key(prefix: &str, id: &str, index: usize, emit: &mut dyn FnMut(&str)) {
    struct StackBuf {
        buf: [u8; 96],
        len: usize,
    }
    impl std::fmt::Write for StackBuf {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let b = s.as_bytes();
            if self.len + b.len() > self.buf.len() {
                return Err(std::fmt::Error);
            }
            self.buf[self.len..self.len + b.len()].copy_from_slice(b);
            self.len += b.len();
            Ok(())
        }
    }
    let mut stack = StackBuf {
        buf: [0; 96],
        len: 0,
    };
    if write!(stack, "{prefix}{id}-{index}").is_ok()
        && let Ok(s) = std::str::from_utf8(&stack.buf[..stack.len])
    {
        emit(s);
        return;
    }
    emit(&format!("{prefix}{id}-{index}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn animated_cover_mounts_follow_navigation_focus_and_replacement() {
        use rune::{Cx, Env, Runtime};

        fn view(s: &Lyra, _: &mut Cx<Lyra>) -> El {
            // Exercise the layer's real visibility and unmount hooks without a decoder.
            let cover = |key: &str, surface: &str| {
                el().key(key).size(48.0, 48.0).child(surface_film_layer(
                    pin_fill(el().key(format!("film-{key}"))),
                    "shared-cover",
                    crate::motion::SurfaceToken::new(surface),
                    MotionTarget::Song("123".into()),
                ))
            };
            row()
                .child_opt(s.sidebar_open.then(|| {
                    col()
                        .key("album-scroll")
                        .size(80.0, 80.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(cover("album", "hero-album-a"))
                        .child(el().size(48.0, 300.0))
                }))
                .child_opt(s.fullscreen.then(|| cover("now-playing", "player-bar")))
        }

        fn step(rt: &mut Runtime<Lyra>) {
            // The next frame dispatches the preceding frame's intersections.
            rt.frame(1.0 / 60.0);
            rt.frame(1.0 / 60.0);
        }

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sidebar_open = false;
        let cover = app.films.insert_ready("shared-cover");
        let mut rt = Runtime::new(app, view, (200.0, 100.0), Env::default());
        rt.frame(0.0);
        assert!(!cover.playing());

        rt.update(|s, tx| crate::on_focus(s, false, tx));
        rt.update(|s, _| s.sidebar_open = true);
        step(&mut rt);
        assert!(!cover.playing(), "mount while unfocused");

        rt.update(|s, tx| crate::on_focus(s, true, tx));
        step(&mut rt);
        assert!(cover.playing(), "first visible route after focus");

        rt.update(|_, tx| tx.scroll_to_y("album-scroll", 36.0));
        step(&mut rt);
        assert!(cover.playing(), "partially visible artwork keeps moving");
        rt.update(|_, tx| tx.scroll_to_y("album-scroll", 100.0));
        step(&mut rt);
        assert!(!cover.playing(), "scrolled out but still mounted");
        rt.update(|s, tx| crate::on_focus(s, false, tx));
        rt.update(|s, tx| crate::on_focus(s, true, tx));
        step(&mut rt);
        assert!(!cover.playing(), "focus cannot restart an offscreen cover");
        rt.update(|_, tx| tx.scroll_to_y("album-scroll", 0.0));
        step(&mut rt);
        assert!(cover.playing(), "back in view");

        rt.update(|s, _| s.fullscreen = true);
        step(&mut rt);
        rt.update(|_, tx| tx.scroll_to_y("album-scroll", 100.0));
        step(&mut rt);
        assert!(cover.playing(), "Now Playing shares the loop");
        rt.update(|s, _| s.sidebar_open = false);
        step(&mut rt);
        assert!(cover.playing(), "the second route still mounts the cover");

        rt.update(|s, tx| crate::on_focus(s, false, tx));
        step(&mut rt);
        assert!(!cover.playing(), "focus loss pauses a mounted cover");
        rt.update(|s, tx| crate::on_focus(s, true, tx));
        step(&mut rt);
        assert!(cover.playing());

        rt.update(|s, _| s.fullscreen = false);
        step(&mut rt);
        assert!(!cover.playing(), "last route left, even during the exit");
        rt.update(|s, tx| crate::on_focus(s, true, tx));
        step(&mut rt);
        assert!(!cover.playing(), "focus leaves cached artwork idle");

        rt.update(|s, _| s.fullscreen = true);
        step(&mut rt);
        assert!(cover.playing(), "reentry resumes the same player");

        let mut replacement = None;
        rt.update(|s, _| {
            s.films.reset();
            replacement = Some(s.films.insert_ready("shared-cover"));
            assert!(!cover.playing(), "reset pauses the old player immediately");
        });
        let replacement = replacement.unwrap();
        assert!(!replacement.playing());
        // Re-mount the layer as the real view does when a reset changes it from
        // a rendered film to a request and back to the replacement's film.
        rt.update(|s, _| s.fullscreen = false);
        step(&mut rt);
        assert!(!replacement.playing());
        rt.update(|s, _| s.fullscreen = true);
        step(&mut rt);
        assert!(
            replacement.playing(),
            "same-key replacement mounts its own player"
        );
        assert!(!cover.playing());

        rt.update(|s, _| s.fullscreen = false);
        step(&mut rt);
        assert!(!replacement.playing(), "replacement unmounts normally");
        assert!(!cover.playing());
    }

    #[test]
    fn album_cards_distinguish_explicit_versions_even_with_long_subtitles() {
        use rune::{Cx, Env, Runtime};

        fn cards(s: &Lyra, _: &mut Cx<Lyra>) -> El {
            let t = Theme::resolve(true, 1.0, s.accent);
            let clean = Album {
                id: "clean".into(),
                title: "An Album With a Very Long Identical Title".into(),
                artist: "An artist name too long for the entire card".into(),
                ..Album::default()
            };
            let explicit = Album {
                id: "explicit".into(),
                explicit: true,
                ..clean.clone()
            };
            row()
                .gap(12.0)
                .child(item_card_ref(
                    s,
                    ItemRef::Album(&clean),
                    "other-versions",
                    96.0,
                    None,
                    t,
                ))
                .child(item_card_ref(
                    s,
                    ItemRef::Album(&explicit),
                    "other-versions",
                    96.0,
                    None,
                    t,
                ))
        }

        let app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        let mut rt = Runtime::new(app, cards, (560.0, 520.0), Env::default());
        rt.frame(0.0);
        let elements = rt.elements();
        let card = |key: &str| {
            elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
                .rect
        };
        let badges: Vec<_> = elements
            .iter()
            .filter(|e| e.key.as_deref() == Some("card-explicit"))
            .collect();
        assert_eq!(
            badges.len(),
            1,
            "only Apple's explicitly rated album has a badge"
        );
        let badge = badges[0];
        assert_eq!(badge.label.as_deref(), Some(tr!("label.explicit")));
        let accessible_name = |key: &str| {
            elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
                .accessible_name
                .as_deref()
        };
        let title = "An Album With a Very Long Identical Title";
        assert_eq!(accessible_name("card-other-versions-clean"), Some(title));
        let rated_title = format!("{title} · {}", tr!("label.explicit"));
        assert_eq!(
            accessible_name("card-other-versions-explicit"),
            Some(rated_title.as_str())
        );
        let names = |keys: &[&str]| -> Vec<_> {
            elements
                .iter()
                .filter(|e| e.key.as_deref().is_some_and(|key| keys.contains(&key)))
                .map(|e| e.accessible_name.as_deref().unwrap_or_default())
                .collect()
        };
        assert_eq!(
            names(&["play"]),
            [title, &rated_title].map(|title| tr!("action.play_item", title = title))
        );
        assert_eq!(
            names(&[
                "more-card-other-versions-clean",
                "more-card-other-versions-explicit"
            ]),
            [title, &rated_title].map(|title| tr!("action.options_for", title = title))
        );
        let meta: Vec<_> = elements
            .iter()
            .filter(|e| e.key.as_deref() == Some("card-meta"))
            .map(|e| e.rect)
            .collect();
        assert_eq!(meta.len(), 2);
        assert!(
            (meta[0][3] - meta[1][3]).abs() < 0.1,
            "the badge must not make a card taller: {meta:?}"
        );
        let clean = card("card-other-versions-clean");
        let explicit = card("card-other-versions-explicit");
        let subtitle = card("card-subtitle");
        assert!(subtitle[2] > 0.0);
        assert!(subtitle[0] + subtitle[2] <= badge.rect[0] + 1.0);
        assert!(badge.rect[0] >= clean[0] + clean[2]);
        assert!((badge.rect[0] + badge.rect[2] - explicit[0] - explicit[2]).abs() < 1.0);
        assert!(
            badge.rect[1] >= explicit[1] + explicit[2],
            "badge below artwork"
        );
        assert!(badge.rect[1] + badge.rect[3] <= explicit[1] + explicit[3] + 1.0);
    }

    #[test]
    fn only_a_lost_connection_is_blamed_on_the_connection() {
        assert!(failure_detail("network: timed out").contains("Check your connection"));
        assert_eq!(
            failure_detail("network: HTTP 503"),
            "Apple Music has a problem (HTTP 503). Try again later."
        );
        assert_eq!(failure_detail("not signed in"), "not signed in.");
    }

    #[test]
    fn format_stream_quality_handles_lossless_aac_and_atmos() {
        assert_eq!(
            format_stream_quality(&StreamQuality {
                codec: "alac".into(),
                sample_rate: Some(192_000),
                bit_depth: Some(24),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            }),
            "ALAC 24-bit/192 kHz"
        );
        assert_eq!(
            format_stream_quality(&StreamQuality {
                codec: "aac".into(),
                sample_rate: Some(44_100),
                bit_depth: None,
                bitrate_kbps: Some(256),
                channels: Some(2),
                spatial: false,
            }),
            "AAC 256 kbps"
        );
        assert_eq!(
            format_stream_quality(&StreamQuality {
                codec: "atmos".into(),
                sample_rate: Some(48_000),
                bit_depth: None,
                bitrate_kbps: Some(768),
                channels: Some(2),
                spatial: false,
            }),
            "Dolby Atmos"
        );
        assert_eq!(
            format_stream_quality(&StreamQuality {
                codec: "atmos".into(),
                sample_rate: Some(48_000),
                bit_depth: None,
                bitrate_kbps: Some(768),
                channels: Some(2),
                spatial: true,
            }),
            "Dolby Atmos Spatial"
        );
        assert_eq!(
            format_stream_quality(&StreamQuality {
                codec: "atmos".into(),
                sample_rate: Some(48_000),
                bit_depth: None,
                bitrate_kbps: Some(768),
                channels: Some(6),
                spatial: false,
            }),
            "Dolby Atmos 5.1"
        );
        assert_eq!(
            format_stream_quality(&StreamQuality {
                codec: "ec-3".into(),
                sample_rate: Some(48_000),
                bit_depth: None,
                bitrate_kbps: Some(768),
                channels: Some(8),
                spatial: false,
            }),
            "Dolby Atmos 7.1"
        );
        for (channels, title, layout) in [
            (6, "Dolby Audio 5.1", "5.1"),
            (2, "Dolby Audio", "Dolby Audio → Stereo"),
        ] {
            let quality = StreamQuality {
                codec: "dolby-audio".into(),
                sample_rate: Some(48_000),
                bit_depth: None,
                bitrate_kbps: Some(448),
                channels: Some(channels),
                spatial: false,
            };
            assert_eq!(format_stream_quality(&quality), title);
            assert_eq!(channels_label(&quality), Some(layout));
        }
    }

    #[test]
    fn horizontal_strip_ignores_panel_close_momentum_keeps_own_momentum_x11_touchpad_and_mouse_wheels()
     {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, GesturePhase, Runtime, WheelEvent};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Browse);
        app.go(Page::Home);
        app.sidebar_overlay = true;
        // Narrow overlay window: the sidebar floats directly over `shelf-recent`'s strip
        // without reflowing `content` when it closes.
        let mut rt = Runtime::new(app, crate::ui::view, (640.0, 800.0), Env::default());
        for _ in 0..45 {
            rt.frame(0.02);
        }

        let strip_path = rt
            .elements()
            .into_iter()
            .find(|e| {
                !e.exiting
                    && e.key.as_deref() == Some("strip-scroll")
                    && e.path.contains("shelf-recent")
            })
            .expect("shelf-recent strip-scroll")
            .path;
        let strip_rect = rt.presented(&strip_path).expect("strip rect").0;
        let sb_rect = rt.presented("sidebar").expect("sidebar overlay").0;
        // Pick a point inside both the overlay sidebar and the horizontal shelf underneath it.
        let at = (
            (sb_rect[0] + sb_rect[2] * 0.6)
                .clamp(strip_rect[0] + 20.0, strip_rect[0] + strip_rect[2] - 20.0),
            strip_rect[1] + 60.0,
        );
        let initial_x = rt.scroll_offset_f64(&strip_path).expect("strip offset").0;
        assert!(
            initial_x.abs() < 1.0,
            "shelf should start at 0, got {initial_x}"
        );

        // 1. Swipe left on the sidebar overlay to close it, then deliver trailing leftward (-dx)
        //    momentum at the same point (now directly over the shelf): shelf must NOT scroll.
        let close_dx = -crate::app::gestures::mm(22.0);
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Began),
        );
        rt.frame(0.016);
        rt.wheel_event(
            WheelEvent::new(close_dx, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Moved),
        );
        rt.frame(0.016);
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Ended),
        );
        rt.frame(0.016);
        assert!(
            !rt.state.sidebar_overlay,
            "leftward swipe must close the sidebar overlay"
        );

        for (dx, phase) in [
            (-90.0, GesturePhase::Began),
            (-60.0, GesturePhase::Moved),
            (-30.0, GesturePhase::Moved),
            (0.0, GesturePhase::Ended),
        ] {
            rt.wheel_event(
                WheelEvent::new(dx, 0.0)
                    .at(at.0, at.1)
                    .precise(true)
                    .momentum(true)
                    .phase(phase),
            );
            rt.frame(0.016);
        }
        let after_panel_momentum = rt.scroll_offset_f64(&strip_path).expect("strip offset").0;
        assert!(
            (after_panel_momentum - initial_x).abs() < 1.0,
            "leftover momentum after closing panel must not scroll shelf: before={initial_x}, after={after_panel_momentum}"
        );

        // Let the panel-close momentum window expire before starting a fresh shelf gesture.
        for _ in 0..20 {
            rt.frame(0.02);
        }

        // 2. The shelf's OWN momentum must still scroll it.
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Began),
        );
        rt.wheel_event(
            WheelEvent::new(-30.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Moved),
        );
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Ended),
        );
        rt.frame(0.016);
        let at_lift = rt.scroll_offset_f64(&strip_path).expect("at lift").0;
        for (dx, phase) in [
            (-80.0, GesturePhase::Began),
            (-50.0, GesturePhase::Moved),
            (0.0, GesturePhase::Ended),
        ] {
            rt.wheel_event(
                WheelEvent::new(dx, 0.0)
                    .at(at.0, at.1)
                    .precise(true)
                    .momentum(true)
                    .phase(phase),
            );
            rt.frame(0.016);
        }
        let after_own_momentum = rt
            .scroll_offset_f64(&strip_path)
            .expect("after own momentum")
            .0;
        assert!(
            after_own_momentum > at_lift + 50.0,
            "shelf's own momentum must still scroll it: lift={at_lift}, after={after_own_momentum}"
        );

        // 3. X11 touchpad (precise=false, notch=false, fractional off-grid ticks_x) swiping right
        //    over the shelf must scroll the shelf back toward 0, NOT trigger History Back.
        let before_x11 = after_own_momentum;
        let x11_dx = crate::app::gestures::mm(20.0);
        let mut x11_ev = WheelEvent::new(x11_dx, 0.0)
            .at(at.0, at.1)
            .precise(false)
            .notch(false);
        x11_ev.ticks_x = Some(0.173);
        rt.wheel_event(x11_ev);
        for _ in 0..20 {
            rt.frame(0.02);
        }
        let after_x11 = rt.scroll_offset_f64(&strip_path).expect("after x11").0;
        assert_eq!(
            rt.state.page,
            Page::Home,
            "X11 touchpad swipe over shelf must not trigger History Back"
        );
        assert!(
            after_x11 < before_x11 - 20.0,
            "X11 touchpad swipe over shelf must scroll the shelf: before={before_x11}, after={after_x11}"
        );

        // 4. Tilt (notched horizontal) mouse wheel over the shelf scrolls the shelf horizontally
        //    just as at HEAD without changing the page.
        let before_tilt = rt.scroll_offset_f64(&strip_path).expect("before tilt").0;
        rt.wheel_event(
            WheelEvent::new(-120.0, 0.0)
                .at(at.0, at.1)
                .precise(false)
                .notch(true),
        );
        for _ in 0..20 {
            rt.frame(0.02);
        }
        let after_tilt = rt.scroll_offset_f64(&strip_path).expect("after tilt").0;
        assert_eq!(rt.state.page, Page::Home);
        assert!(
            after_tilt > before_tilt + 30.0,
            "tilt horizontal mouse wheel over shelf must scroll shelf: before={before_tilt}, after={after_tilt}"
        );

        // 5. Ordinary notched vertical mouse wheel over the shelf must scroll the page vertically.
        let page_y0 = rt.scroll_offset_f64("scroll").expect("page scroll").1;
        rt.wheel_event(
            WheelEvent::new(0.0, -120.0)
                .at(at.0, at.1)
                .precise(false)
                .notch(true),
        );
        for _ in 0..20 {
            rt.frame(0.02);
        }
        let page_y1 = rt.scroll_offset_f64("scroll").expect("page scroll").1;
        assert!(
            page_y1 > page_y0 + 30.0,
            "notched vertical mouse wheel over shelf must scroll page vertically: {page_y0} -> {page_y1}"
        );
        // Unnotched vertical wheel also chains to the page vertically.
        rt.wheel_event(
            WheelEvent::new(0.0, -120.0)
                .at(at.0, at.1)
                .precise(false)
                .notch(false),
        );
        for _ in 0..20 {
            rt.frame(0.02);
        }
        let page_y2 = rt.scroll_offset_f64("scroll").expect("page scroll").1;
        assert!(
            page_y2 > page_y1 + 30.0,
            "vertical wheel over shelf must chain to page scroll: {page_y1} -> {page_y2}"
        );
    }

    #[test]
    fn pulled_resists_player_and_inspector_when_swipe_leads_nowhere_and_holds_sidebar_right_at_zero()
     {
        use crate::app::{Panel, Saved};
        use crate::backend::Backend;
        use rune::{Env, GesturePhase, Runtime, WheelEvent};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.panel = Panel::Queue;
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        for _ in 0..45 {
            rt.frame(0.02);
        }

        // Queue is the rightmost inspector panel: pulling left leads nowhere, so travel resists at 0.16x.
        let insp = rt.presented("inspector").expect("inspector").0;
        let drawer_rest_x = rt.presented("drawer-scroll").expect("drawer-scroll").0[0];
        let at = (insp[0] + insp[2] * 0.5, insp[1] + 200.0);
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Began),
        );
        rt.frame(0.016);
        rt.wheel_event(
            WheelEvent::new(-crate::app::gestures::mm(10.0), 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Moved),
        );
        for _ in 0..20 {
            rt.frame(0.02);
        }
        let resisted_x = rt
            .presented("drawer-scroll")
            .expect("resisted drawer-scroll")
            .0[0];
        let pull = rt.state.gestures.pull(Surface::Inspector);
        assert!(pull < -0.3, "expected leftward inspector pull, got {pull}");
        let expected_travel = pull * 0.16 * 32.0;
        assert!(
            ((resisted_x - drawer_rest_x) - expected_travel).abs() < 1.5,
            "inspector pull leading nowhere must resist at 0.16x: rest={drawer_rest_x}, got={resisted_x}, expected_dx={expected_travel}, pull={pull}"
        );
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Ended)
                .cancelled(true),
        );
        for _ in 0..30 {
            rt.frame(0.02);
        }

        // Sidebar pulled right stays strictly at 0.0 offset.
        let sb = rt.presented("sidebar").expect("sidebar").0;
        let sb_rest_x = sb[0];
        let sb_at = (sb[0] + sb[2] * 0.5, sb[1] + 220.0);
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(sb_at.0, sb_at.1)
                .precise(true)
                .phase(GesturePhase::Began),
        );
        rt.frame(0.016);
        rt.wheel_event(
            WheelEvent::new(crate::app::gestures::mm(10.0), 0.0)
                .at(sb_at.0, sb_at.1)
                .precise(true)
                .phase(GesturePhase::Moved),
        );
        for _ in 0..10 {
            rt.frame(0.02);
        }
        let sb_right_x = rt.presented("sidebar").expect("sidebar right pull").0[0];
        assert!(
            (sb_right_x - sb_rest_x).abs() < 0.5,
            "sidebar pulled right must stay at 0 offset: rest={sb_rest_x}, got={sb_right_x}"
        );
    }
}
