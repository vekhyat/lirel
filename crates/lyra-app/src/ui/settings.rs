//! Settings page: Apple Music account, audio quality, playback, appearance, and desktop integration.

use lyra_core::{QualityPref, SpatialMode};
use rune::{Anim, Color, El, Shadow, Transition, col, el, row, secret_input, text, text_input};

use super::pages::page_header;
use crate::app::{
    AccountUi, Appearance, DrmUi, FullscreenLayout, Load, Lyra, MAX_ZOOM_PERCENT, MIN_ZOOM_PERCENT,
    PlaybarStyle, SidebarLogo, UpdateUi,
};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::font_menu::{self, FontMenu};
use crate::ui::kit::{self, ChildOpt, accent_btn, flex_col, rise, secondary_btn};

const CARD_PAD_X: f32 = 18.0;

/// Light reveal for conditional detail panels: brief fade delay while siblings glide open,
/// instant removal so rising siblings or swapped trays never pass over fading ghost text.
pub(super) fn detail_reveal(e: El) -> El {
    let (fade_in, _) = theme::page_fade();
    e.transition(Transition::asymmetric(
        Transition::offset(0.0, -4.0).combined(Transition::opacity()),
        Transition::none(),
    ))
    .transition_motion(theme::POPOVER_IN, Anim::INSTANT)
    .transition_opacity_motion(fade_in, Anim::INSTANT)
}

pub(super) fn settings_card(key: &str, t: Theme) -> El {
    let border_c = if t.dark {
        t.sep
    } else {
        Color::BLACK.alpha(0.12)
    };
    let lift_c = if t.dark {
        Color::BLACK.alpha(0.18)
    } else {
        Color::BLACK.alpha(0.05)
    };
    col()
        .key(key)
        .w_full()
        .px(CARD_PAD_X)
        .py(16.0)
        .gap(14.0)
        .radius(12.0)
        .continuous_corners()
        .fill(t.surface)
        .border(1.0, border_c)
        .box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, lift_c))
}

/// `own_frame`: Rune drew its own frame for this window (`ui::view`).
pub(super) fn page(s: &Lyra, w: f32, own_frame: bool, t: Theme) -> El {
    let inner_w = w.min(780.0);
    col().key("settings-frame").w_full().items_center().child(
        col()
            .key("settings")
            .w_full()
            .max_w(780.0)
            .gap(16.0)
            .pb(24.0)
            .motion(theme::SNAP)
            .child(page_header(tr!("settings.title"), None, t))
            .child(rise(super::support::card(t), 0))
            .child(rise(account_card(s, inner_w, t), 0))
            .child(
                settings_card("listening-history", t)
                    .child(toggle_row(
                        "listening-history-switch",
                        tr!("settings.history"),
                        tr!("settings.history_note"),
                        s.listening_history,
                        t,
                        Lyra::toggle_listening_history,
                    ))
                    .child(kit::divider_subtle(t))
                    .child(toggle_row_badge(
                        "offline-mode-switch",
                        tr!("downloads.offline_mode"),
                        Some(kit::beta_badge("offline-beta", t)),
                        tr!("settings.offline_note"),
                        s.offline_mode,
                        t,
                        Lyra::toggle_offline_mode,
                    )),
            )
            .child(rise(quality_card(s, t), 1))
            .child(rise(super::sound::playback_card(s, t), 2))
            .child(rise(appearance_card(s, t), 3))
            .child(rise(fonts_card(s, t), 4))
            .child(rise(desktop_card(s, own_frame, t), 5))
            .child(rise(search_card(s, t), 6))
            .child(rise(super::scrobble::card(s, inner_w, t), 7))
            .child(rise(update_card(s, t), 8)),
    )
}

fn card_sections(
    key: &str,
    title: &str,
    body: &str,
    items: impl IntoIterator<Item = El>,
    t: Theme,
) -> El {
    let mut card = settings_card(key, t).child(card_head(title, body, t));
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            card = card.child(kit::divider_subtle(t));
        }
        card = card.child(item);
    }
    card
}

fn setting_row(lbl: &str, control: El, t: Theme) -> El {
    row()
        .w_full()
        .min_h(36.0)
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(kit::label(lbl, theme::BODY, t.text).grow(1.0))
        .child(control)
}

pub(super) fn status_line(dot: Color, msg: impl Into<String>, t: Theme) -> El {
    row()
        .gap(12.0)
        .center_y()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
        .child(
            kit::label(msg.into(), theme::BODY, t.text2)
                .grow(1.0)
                .shrink()
                .wrap(),
        )
}

pub(super) fn status_row(dot: Color, msg: impl Into<String>, action: Option<El>, t: Theme) -> El {
    row()
        .w_full()
        .flex_wrap()
        .gap(12.0)
        .center_y()
        .role("status")
        .child(status_line(dot, msg, t))
        .child_opt(action)
}

fn update_card(s: &Lyra, t: Theme) -> El {
    let version = crate::update::CURRENT;
    let check = || {
        secondary_btn("update-check", None, tr!("update.check"), t)
            .on_press(|s: &mut Lyra| s.check_for_updates())
    };
    let open_btn = |key: &str, lbl: &str, accent: bool, page: String| {
        let btn = if accent {
            accent_btn(key, None, lbl, t)
        } else {
            secondary_btn(key, None, lbl, t)
        };
        btn.on_press(move |_: &mut Lyra, tx: &mut rune::Tx| {
            let _ = crate::share::safe_open_url(tx, &page);
        })
    };
    let status = row()
        .key("update-status")
        .role("status")
        .w_full()
        .min_h(36.0)
        .flex_wrap()
        .gap(10.0)
        .center_y();
    let status = match &s.update.ui {
        UpdateUi::Idle => status
            .child(status_line(t.text3, tr!("update.idle"), t))
            .child(check()),
        UpdateUi::Checking => status.child(status_line(t.amber, tr!("update.checking"), t)),
        UpdateUi::UpToDate => status
            .child(status_line(t.green, tr!("update.current"), t))
            .child(check()),
        UpdateUi::Available(r) => {
            let row = status
                .child(status_line(
                    t.accent,
                    tr!("update.available", version = r.version),
                    t,
                ))
                .child(open_btn(
                    "update-notes",
                    tr!("update.notes"),
                    false,
                    r.page.clone(),
                ));
            if s.update.install.can_update() {
                row.child(
                    accent_btn("update-install", None, tr!("update.install"), t)
                        .on_press(|s: &mut Lyra| s.install_update()),
                )
            } else {
                row.child(open_btn(
                    "update-download",
                    tr!("action.download"),
                    true,
                    r.page.clone(),
                ))
            }
        }
        UpdateUi::Installing(r, progress) => {
            let msg = match progress.fraction() {
                Some(f) if f >= 1.0 => tr!("update.installing", version = r.version),
                Some(f) => tr!(
                    "update.downloading_percent",
                    version = r.version,
                    percent = format!("{:.0}", f * 100.0)
                ),
                None => tr!("update.downloading", version = r.version),
            };
            status.child(status_line(t.amber, msg, t))
        }
        UpdateUi::Ready(r) => status
            .child(status_line(
                t.green,
                tr!("update.ready", version = r.version),
                t,
            ))
            .child(
                accent_btn("update-restart", None, tr!("update.restart"), t)
                    .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.restart_for_update(tx)),
            ),
        UpdateUi::Failed(msg) => status.child(status_line(t.red, msg.as_str(), t)).child(
            secondary_btn("update-retry", None, tr!("action.try_again"), t)
                .on_press(|s: &mut Lyra| s.check_for_updates()),
        ),
    };
    let manual_note = (matches!(s.update.ui, UpdateUi::Available(_))
        && !s.update.install.can_update())
    .then(|| kit::label_wrap(tr!("update.manual"), theme::SMALL, t.text3));
    settings_card("update", t)
        .child(card_head(
            tr!("update.title"),
            &tr!("update.running", version = version),
            t,
        ))
        .child(status)
        .child_opt(manual_note)
        .child(kit::divider_subtle(t))
        .child(toggle_row(
            "update-auto-switch",
            tr!("update.auto"),
            tr!("update.auto_note"),
            s.auto_update_check,
            t,
            Lyra::toggle_auto_update_check,
        ))
}

pub(super) fn card_head(title: &str, body: &str, t: Theme) -> El {
    card_head_badge(title, None, body, t)
}

pub(super) fn card_head_badge(title: &str, badge: Option<El>, body: &str, t: Theme) -> El {
    let title_row = match badge {
        Some(b) => row()
            .gap(8.0)
            .center_y()
            .child(kit::label(title, theme::H3, t.text))
            .child(b),
        None => kit::label(title, theme::H3, t.text),
    };
    col()
        .gap(4.0)
        .w_full()
        .child(title_row)
        .child(kit::label_wrap(body, theme::SMALL, t.text2))
}

/// `options` are values, ids and labels. An id is part of the element's key and stays the same in
/// every language.
fn segmented_choice<T: Copy + Eq + Send + Sync + 'static, const N: usize>(
    key: &str,
    value: T,
    options: [(T, &'static str, &'static str); N],
    width: f32,
    t: Theme,
    select: fn(&mut Lyra, T, &mut rune::Tx),
) -> El {
    let (seg_h, pad) = (32.0, 2.0);
    let each = (width - pad * 2.0) / N as f32;
    let idx = options
        .iter()
        .position(|(a, _, _)| *a == value)
        .unwrap_or(N - 1);
    let mut segs = row().key(format!("{key}-segs"));
    for (i, (a, id, lbl)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("{key}-{id}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    select(s, a, tx);
                    s.save_soon();
                })
                .child(kit::label(
                    lbl,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if on { t.text } else { t.text2 },
                )),
        );
    }
    el().key(format!("{key}-segmented"))
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key(format!("{key}-indicator"))
                .size(each, seg_h - pad * 2.0)
                .absolute(pad + idx as f32 * each, pad)
                .radius(6.0)
                .fill(t.seg_active)
                .shadow(0.5, 2.0, t.shadow_soft)
                .motion(theme::SNAP)
                .a11y_hidden(),
        )
        .child(segs)
}

fn segmented_two<T: Copy + Eq + Send + Sync + 'static>(
    key: &str,
    value: T,
    options: [(T, &'static str, &'static str); 2],
    width: f32,
    t: Theme,
    select: fn(&mut Lyra, T),
) -> El {
    let (seg_h, pad) = (32.0, 2.0);
    let each = (width - pad * 2.0) / 2.0;
    let idx = options
        .iter()
        .position(|(a, _, _)| *a == value)
        .unwrap_or(0);
    let mut segs = row().key(format!("{key}-segs"));
    for (i, (a, suffix, lbl)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("{key}-{suffix}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra| select(s, a))
                .child(kit::label(
                    lbl,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if on { t.text } else { t.text2 },
                )),
        );
    }
    el().key(format!("{key}-segmented"))
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key(format!("{key}-indicator"))
                .size(each, seg_h - pad * 2.0)
                .absolute(pad + idx as f32 * each, pad)
                .radius(6.0)
                .fill(t.seg_active)
                .shadow(0.5, 2.0, t.shadow_soft)
                .motion(theme::SNAP)
                .a11y_hidden(),
        )
        .child(segs)
}

fn compact_secondary_btn(key: &str, title: &str, t: Theme) -> El {
    row()
        .key(key)
        .h(32.0)
        .px(12.0)
        .center_y()
        .justify_center()
        .radius(8.0)
        .fill(t.control)
        .border(1.0, t.sep)
        .role("button")
        .label(title)
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.97)
        .motion(theme::SNAP)
        .child(kit::label(title, theme::SMALL_STRONG, t.text))
}

fn zoom_button(key: &str, glyph: &str, label: &str, enabled: bool, t: Theme) -> El {
    kit::button_box(key, 30.0, 32.0, 8.0, label)
        .fill(t.control)
        .border(1.0, t.sep)
        .hover(if enabled { t.hover } else { Color::TRANSPARENT })
        .press(if enabled { t.press } else { Color::TRANSPARENT })
        .press_scale(0.97)
        .motion(theme::SNAP)
        .disabled(!enabled)
        .opacity(if enabled { 1.0 } else { 0.45 })
        .child(kit::label(glyph, theme::BODY_STRONG, t.text))
}

fn zoom_row(s: &Lyra, t: Theme) -> El {
    let control = row()
        .key("zoom-control")
        .gap(6.0)
        .center_y()
        .child(
            zoom_button(
                "zoom-out",
                "−",
                tr!("settings.zoom_out"),
                s.zoom_percent > MIN_ZOOM_PERCENT,
                t,
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.zoom_out(tx)),
        )
        .child(el().key("zoom-value").w(52.0).center().child(kit::label(
            tr!("settings.zoom_value", percent = s.zoom_percent),
            theme::NUM,
            t.text,
        )))
        .child(
            zoom_button(
                "zoom-in",
                "+",
                tr!("settings.zoom_in"),
                s.zoom_percent < MAX_ZOOM_PERCENT,
                t,
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.zoom_in(tx)),
        )
        .child(
            compact_secondary_btn("zoom-reset", tr!("action.reset"), t)
                .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.reset_zoom(tx)),
        );
    col()
        .key("zoom-row")
        .w_full()
        .gap(4.0)
        .child(setting_row(tr!("settings.zoom"), control, t))
        .child(kit::label_wrap(
            tr!("settings.zoom_note"),
            theme::SMALL,
            t.text3,
        ))
}

fn palette_preview_dot(bg: Color, surface: Color, accent: Color, t: Theme) -> El {
    row()
        .size(20.0, 20.0)
        .radius(10.0)
        .clip_rounded(10.0)
        .border(1.0, t.sep)
        .a11y_hidden()
        .child(el().size(8.0, 20.0).fill(bg))
        .child(el().size(6.0, 20.0).fill(surface))
        .child(el().size(6.0, 20.0).fill(accent))
}

#[allow(clippy::too_many_arguments)]
fn palette_chip(
    key: String,
    name: &str,
    tone: Option<&str>,
    bg: Color,
    surface: Color,
    accent: Color,
    active: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra, &mut rune::Tx) + Send + Sync + 'static,
) -> El {
    row()
        .key(key)
        .h(34.0)
        .px(11.0)
        .gap(7.0)
        .center_y()
        .radius(17.0)
        .fill(if active {
            t.accent.alpha(0.16)
        } else if t.dark {
            t.surface_alt
        } else {
            t.bg
        })
        .border(
            if active { 1.5 } else { 1.0 },
            if active { t.accent_text } else { t.sep },
        )
        .hover(if active { Color::TRANSPARENT } else { t.hover })
        .press(t.press)
        .press_scale(0.98)
        .motion(theme::SNAP)
        .role("radio")
        .label(name)
        .checked(active)
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .on_press(on_press)
        .child(palette_preview_dot(bg, surface, accent, t))
        .child(kit::label(
            name,
            if active {
                theme::SMALL_STRONG
            } else {
                theme::SMALL
            },
            if active { t.text } else { t.text2 },
        ))
        .child_opt(tone.map(|tag| {
            el().px(5.0)
                .py(1.0)
                .radius(4.0)
                .fill(t.hover)
                .child(kit::label(tag, theme::TINY, t.text3))
        }))
        .child_opt(active.then(|| kit::ic(&icons::CHECK, 11.5, t.accent_text)))
}

fn theme_palette_section(s: &Lyra, t: Theme) -> El {
    let default_active = s.active_custom_theme().is_none();
    let header = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(
            flex_col()
                .gap(2.0)
                .child(kit::label(tr!("settings.theme"), theme::BODY, t.text))
                .child(kit::label_wrap(
                    tr!("settings.theme_note", folder = settings_folder!("themes")),
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(
                    compact_secondary_btn("theme-new-template", tr!("settings.theme_new"), t)
                        .on_press(|s: &mut Lyra| s.create_sample_theme()),
                )
                .child(
                    compact_secondary_btn("theme-reload", tr!("settings.theme_reload"), t)
                        .on_press(|s: &mut Lyra| s.reload_custom_themes()),
                ),
        );

    let mut chips = row()
        .key("theme-palette-grid")
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .role("radiogroup")
        .label(tr!("settings.theme"))
        .child(palette_chip(
            "theme-palette-default".into(),
            tr!("settings.theme_standard"),
            None,
            Color::srgb(0x1E1E1E),
            Color::srgb(0xF5F5F7),
            t.accent,
            default_active,
            t,
            |s, tx| s.select_custom_theme(None, tx),
        ));

    for palette in &s.available_themes {
        let on = s.custom_theme.as_deref() == Some(palette.id.as_str());
        let id = palette.id.clone();
        let accent_preview = Color::srgb(palette.default_accent.unwrap_or(palette.text));
        let tone = if palette.dark {
            (!palette.name.to_ascii_lowercase().contains("dark"))
                .then_some(tr!("settings.theme_dark"))
        } else {
            (!palette.name.to_ascii_lowercase().contains("light"))
                .then_some(tr!("settings.theme_light"))
        };
        chips = chips.child(palette_chip(
            format!("theme-palette-{}", palette.id),
            &palette.name,
            tone,
            Color::srgb(palette.bg),
            Color::srgb(palette.surface),
            accent_preview,
            on,
            t,
            move |s, tx| s.select_custom_theme(Some(id.clone()), tx),
        ));
    }

    col()
        .key("theme-palette-section")
        .w_full()
        .gap(10.0)
        .child(header)
        .child(chips)
}

fn accent_color_section(s: &Lyra, t: Theme) -> El {
    let mut colors = row().gap(6.0).flex_wrap().center_y();
    for (color, id) in theme::Accent::OPTIONS {
        let on = s.accent == color;
        let dot = el()
            .size(22.0, 22.0)
            .radius(11.0)
            .center()
            .fill(color.colors_on(t.dark, t.bg, t.surface).0)
            .child_opt(on.then(|| kit::ic(&icons::CHECK, 13.0, Color::WHITE)));
        colors = colors.child(
            el().key(format!("accent-{id}"))
                .size(32.0, 32.0)
                .center()
                .radius(16.0)
                .role("radio")
                .label(tr!("settings.accent_name", color = color.label()))
                .checked(on)
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .hover(t.hover)
                .border(
                    1.5,
                    if on {
                        t.accent_text
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .child(dot)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    s.select_preset_accent(color, tx);
                }),
        );
    }

    let custom_active = matches!(s.accent, theme::Accent::Custom(_));
    let preview_rgb = theme::parse_accent_hex(&s.accent_hex_input.text).or(match s.accent {
        theme::Accent::Custom(rgb) => Some(rgb),
        _ => None,
    });
    let swatch_fill = preview_rgb
        .map(|rgb| {
            theme::Accent::custom(rgb)
                .colors_on(t.dark, t.bg, t.surface)
                .0
        })
        .unwrap_or(t.control);
    let mut swatch_dot = el()
        .size(22.0, 22.0)
        .radius(11.0)
        .center()
        .fill(swatch_fill)
        .child_opt(custom_active.then(|| kit::ic(&icons::CHECK, 13.0, Color::WHITE)));
    if preview_rgb.is_none() {
        swatch_dot = swatch_dot.border(1.0, t.sep);
    }
    let swatch = el()
        .key("accent-custom-swatch")
        .size(32.0, 32.0)
        .center()
        .radius(16.0)
        .role("radio")
        .label(tr!("settings.accent_custom"))
        .checked(custom_active)
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .hover(t.hover)
        .border(
            1.5,
            if custom_active {
                t.accent_text
            } else {
                Color::TRANSPARENT
            },
        )
        .child(swatch_dot)
        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
            if !s.accent_hex_input.text.trim().is_empty() {
                s.apply_custom_accent_hex(tx);
            }
        });

    let has_error = s.accent_hex_error.is_some();
    let hex_field = row()
        .key("accent-hex-box")
        .w(116.0)
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(8.0)
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(
            1.0,
            if has_error {
                t.red
            } else if t.dark {
                t.sep
            } else {
                Color::BLACK.alpha(0.14)
            },
        )
        .child(
            text_input(&s.accent_hex_input, theme::NUM)
                .key("accent-hex-input")
                .label(tr!("settings.accent_hex"))
                .single_line()
                .placeholder("#RRGGBB", t.text3)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .on_edit(|s: &mut Lyra| &mut s.accent_hex_input)
                .on_input_change(|s: &mut Lyra, _| s.accent_hex_error = None)
                .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_accent_hex(tx)),
        );

    let suggested_accent = s.active_custom_theme().and_then(|p| {
        let rgb = p.default_accent?;
        (s.accent != theme::Accent::custom(rgb)).then_some((p.name.as_str(), rgb))
    });

    let accent_header = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(
            flex_col()
                .gap(2.0)
                .child(kit::label(tr!("settings.accent"), theme::BODY, t.text))
                .child(kit::label_wrap(
                    tr!("settings.accent_note"),
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child_opt(suggested_accent.map(|(theme_name, rgb)| {
            row()
                .key("accent-match-theme")
                .h(28.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .radius(14.0)
                .fill(t.control)
                .border(t.hair, t.sep)
                .hover(t.hover)
                .press(t.press)
                .motion(theme::SNAP)
                .role("button")
                .label(tr!("settings.accent_match_label", theme = theme_name))
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .on_press(Lyra::apply_theme_default_accent)
                .child(
                    el().size(10.0, 10.0)
                        .radius(5.0)
                        .fill(Color::srgb(rgb))
                        .a11y_hidden(),
                )
                .child(kit::label(
                    tr!("settings.accent_match", theme = theme_name),
                    theme::SMALL_STRONG,
                    t.text,
                ))
        }));

    let controls_row = row()
        .key("accent-custom-row")
        .w_full()
        .min_h(32.0)
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(colors)
        .child(el().px(2.0).center().child(kit::v_sep(18.0, t.sep, t)))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(swatch)
                .child(hex_field)
                .child(
                    compact_secondary_btn("accent-hex-apply", tr!("action.apply"), t)
                        .px(12.0)
                        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_accent_hex(tx)),
                ),
        );

    col()
        .key("accent-section")
        .w_full()
        .gap(10.0)
        .child(accent_header)
        .child(controls_row)
        .child_opt(
            s.accent_hex_error
                .as_deref()
                .map(|msg| kit::label_wrap(msg, theme::SMALL, t.red).key("accent-hex-error")),
        )
}

const FONT_MENU_W: f32 = 204.0;

fn font_heading(title: &str, body: &str, t: Theme) -> El {
    flex_col()
        .gap(2.0)
        .child(kit::label(title, theme::BODY, t.text))
        .child(kit::label_wrap(body, theme::SMALL, t.text3))
}

fn interface_font_section(s: &Lyra, t: Theme) -> El {
    row()
        .key("interface-font-section")
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(font_heading(
            tr!("font.interface"),
            tr!("settings.interface_font_note"),
            t,
        ))
        .child(font_menu::button(s, FontMenu::Interface, FONT_MENU_W, t))
}

fn lyrics_font_section(s: &Lyra, t: Theme) -> El {
    use theme::{LyricsSize, LyricsWeight};
    let size = segmented_choice(
        "lyrics-size",
        s.lyrics_size,
        LyricsSize::OPTIONS.map(|size| (size, size.id(), size.label())),
        264.0,
        t,
        Lyra::set_lyrics_size,
    );
    let weight = segmented_choice(
        "lyrics-weight",
        s.lyrics_weight,
        [
            (LyricsWeight::Light, "Light", tr!("settings.weight_light")),
            (LyricsWeight::Default, "Default", tr!("label.default")),
            (LyricsWeight::Bold, "Bold", tr!("settings.weight_bold")),
        ],
        264.0,
        t,
        Lyra::set_lyrics_weight,
    );
    let preview_meta = if s.lyrics_font.custom_name().is_some() {
        tr!("settings.font_custom", font = s.lyrics_font.label())
    } else {
        s.lyrics_font.description().to_string()
    };
    let preview = row()
        .key("lyrics-font-preview")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .continuous_corners()
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(t.hair, t.sep_subtle)
        .child(kit::ic(&icons::LYRICS, 15.0, t.accent_text))
        .child(
            text(tr!("settings.font_preview"))
                .font(s.lyrics_type().preview_style())
                .color(t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            kit::label(preview_meta, theme::TINY, t.text3)
                .max_w(160.0)
                .truncate(),
        );

    col()
        .key("lyrics-font-section")
        .w_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(10.0)
                .center_y()
                .child(font_heading(
                    tr!("font.lyrics"),
                    tr!("settings.lyrics_font_note"),
                    t,
                ))
                .child(font_menu::button(s, FontMenu::Lyrics, FONT_MENU_W, t)),
        )
        .child(setting_row(tr!("settings.lyrics_size"), size, t))
        .child(setting_row(tr!("settings.lyrics_weight"), weight, t))
        .child(preview)
}

fn custom_font_section(s: &Lyra, t: Theme) -> El {
    let header = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(font_heading(
            tr!("settings.own_font"),
            &tr!("settings.own_font_note", folder = settings_folder!("fonts")),
            t,
        ))
        .child(
            compact_secondary_btn("custom-font-reload", tr!("settings.reload_fonts"), t)
                .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.load_custom_fonts(tx, true)),
        );
    let field = row()
        .key("custom-font-box")
        .grow(1.0)
        .min_w(200.0)
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(8.0)
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(
            1.0,
            if s.custom_font_error.is_some() {
                t.red
            } else if t.dark {
                t.sep
            } else {
                Color::BLACK.alpha(0.14)
            },
        )
        .child(
            text_input(&s.custom_font_input, theme::SMALL)
                .key("custom-font-input")
                .label(tr!("settings.font_name"))
                .single_line()
                .placeholder(tr!("settings.font_name_placeholder"), t.text3)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .on_edit(|s: &mut Lyra| &mut s.custom_font_input)
                .on_input_change(|s: &mut Lyra, _| s.custom_font_error = None)
                .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_lyrics_font(tx)),
        );
    col()
        .key("custom-font-section")
        .w_full()
        .gap(10.0)
        .child(header)
        .child(
            row()
                .key("custom-font-row")
                .w_full()
                .flex_wrap()
                .gap(8.0)
                .center_y()
                .child(field)
                .child(
                    compact_secondary_btn(
                        "interface-font-custom-apply",
                        tr!("settings.font_for_interface"),
                        t,
                    )
                    .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_interface_font(tx)),
                )
                .child(
                    compact_secondary_btn(
                        "lyrics-font-custom-apply",
                        tr!("settings.font_for_lyrics"),
                        t,
                    )
                    .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_lyrics_font(tx)),
                ),
        )
        .child_opt(
            s.custom_font_error
                .as_deref()
                .map(|msg| kit::label_wrap(msg, theme::SMALL, t.red).key("custom-font-error")),
        )
}

fn fonts_card(s: &Lyra, t: Theme) -> El {
    card_sections(
        "fonts",
        tr!("settings.fonts"),
        tr!("settings.fonts_note"),
        [
            interface_font_section(s, t),
            lyrics_font_section(s, t),
            custom_font_section(s, t),
        ],
        t,
    )
}

fn appearance_card(s: &Lyra, t: Theme) -> El {
    let active_custom = s.active_custom_theme();
    let mode_opts = [
        (Appearance::System, tr!("settings.appearance.system")),
        (Appearance::Light, tr!("settings.appearance.light")),
        (Appearance::Dark, tr!("settings.appearance.dark")),
    ];
    // Visually highlight System/Light/Dark ONLY when the Standard theme is active so the
    // user never sees two contradictory themes selected at once.
    let theme_row = active_custom.is_none().then(|| {
        let mut mode_seg = row()
            .w(216.0)
            .h(32.0)
            .padding(3.0)
            .gap(2.0)
            .radius(9.0)
            .fill(if t.dark { t.surface_alt } else { t.control })
            .border(t.hair, t.sep)
            .role("radiogroup")
            .label(tr!("settings.appearance.mode_group"));
        for (val, label) in mode_opts {
            let on = s.appearance == val;
            let cell = el()
                .key(format!("theme-{val:?}"))
                .paint_order(-i16::from(on))
                .grow(1.0)
                .h_full()
                .radius(6.5)
                .center()
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .motion(theme::SNAP)
                .role("radio")
                .label(label)
                .checked(on)
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| s.select_appearance(val, tx))
                .child_opt(on.then(|| {
                    kit::sliding_pill("appearance-selection", 6.5)
                        .fill(if t.dark { t.surface } else { t.bg })
                        .shadow(1.0, 3.0, t.shadow_soft)
                }))
                .child(
                    kit::label(
                        label,
                        if on {
                            theme::SMALL_STRONG
                        } else {
                            theme::SMALL
                        },
                        if on { t.text } else { t.text2 },
                    )
                    .key("label"),
                );
            mode_seg = mode_seg.child(cell);
        }
        let theme_note = kit::label_wrap(
            match s.appearance {
                Appearance::System => tr!("settings.appearance.system_note"),
                Appearance::Light => tr!("settings.appearance.light_note"),
                Appearance::Dark => tr!("settings.appearance.dark_note"),
            },
            theme::SMALL,
            t.text3,
        )
        .key("theme-default-note");
        col()
            .key("appearance-mode-row")
            .w_full()
            .gap(4.0)
            .child(setting_row(tr!("settings.appearance.mode"), mode_seg, t))
            .child(el().w_full().min_h(18.0).center_y().child(theme_note))
    });
    let playbar_style = segmented_two(
        "playbar-style",
        s.playbar_style,
        [
            (PlaybarStyle::Floating, "Floating", "Lirel"),
            (PlaybarStyle::MacOs, "MacOs", "Apple Music"),
        ],
        216.0,
        t,
        Lyra::set_playbar_style,
    );
    let playbar_row = col()
        .w_full()
        .gap(4.0)
        .child(setting_row(tr!("settings.playbar"), playbar_style, t))
        .child(kit::label_wrap(
            tr!("settings.playbar_note"),
            theme::SMALL,
            t.text3,
        ));
    let fullscreen_layout = segmented_choice(
        "fullscreen-layout",
        s.fullscreen_layout,
        [
            (
                FullscreenLayout::Immersive,
                "Immersive",
                tr!("settings.fullscreen_immersive"),
            ),
            (
                FullscreenLayout::Classic,
                "Classic",
                tr!("settings.fullscreen_classic"),
            ),
        ],
        216.0,
        t,
        Lyra::set_fullscreen_layout,
    );
    let fullscreen_row = col()
        .w_full()
        .gap(4.0)
        .child(setting_row(
            tr!("settings.fullscreen"),
            fullscreen_layout,
            t,
        ))
        .child(kit::label_wrap(
            tr!("settings.fullscreen_note"),
            theme::SMALL,
            t.text3,
        ));
    let logos = segmented_choice(
        "sidebar-logo",
        s.sidebar_logo,
        [
            (SidebarLogo::AppleMusic, "Apple Music", "Apple Music"),
            (SidebarLogo::Lyra, "Lirel", "Lirel"),
            (SidebarLogo::None, "None", tr!("settings.logo_none")),
        ],
        264.0,
        t,
        |s, logo, _| s.sidebar_logo = logo,
    );
    let films = segmented_choice(
        "animated-artwork-resolution",
        s.animated_artwork_px,
        [
            (0, "Off", tr!("label.off")),
            (486, "486p", "486p"),
            (768, "768p", "768p"),
            (1080, "1080p", "1080p"),
        ],
        264.0,
        t,
        |s, px, _| {
            s.animated_artwork_px = px;
            s.films.reset();
            #[cfg(all(target_os = "linux", feature = "real"))]
            s.ensure_cover_codecs();
        },
    );
    let hint = if s.films.decoder_missing() {
        if cfg!(target_os = "linux") {
            tr!("settings.covers_gstreamer")
        } else {
            tr!("settings.covers_h264")
        }
    } else if s.media_cache_gib == 0 {
        tr!("settings.covers_cache")
    } else if t.reduced_motion {
        tr!("settings.covers_still")
    } else {
        tr!("settings.covers_note")
    };
    let cover_help = kit::label_wrap(hint, theme::SMALL, t.text3);
    #[cfg(all(target_os = "linux", feature = "real"))]
    let cover_help = if s.animated_artwork_px != 0 {
        use crate::motion::CodecSetup;

        match &s.cover_codec_setup {
            CodecSetup::Idle => cover_help,
            CodecSetup::Preparing => {
                kit::label_wrap(tr!("settings.covers_preparing"), theme::SMALL, t.text3)
            }
            CodecSetup::Restart => col()
                .gap(6.0)
                .child(kit::label_wrap(
                    tr!("settings.covers_restart_note"),
                    theme::SMALL,
                    t.text3,
                ))
                .child(
                    compact_secondary_btn("covers-restart", tr!("update.restart"), t)
                        .on_press(Lyra::restart_for_cover_codecs),
                ),
            CodecSetup::UseSystem => col()
                .gap(6.0)
                .child(kit::label_wrap(
                    tr!("settings.covers_bundle_failed"),
                    theme::SMALL,
                    t.text3,
                ))
                .child(
                    compact_secondary_btn(
                        "covers-use-system",
                        tr!("settings.covers_use_system"),
                        t,
                    )
                    .on_press(Lyra::restart_for_cover_codecs),
                ),
            CodecSetup::Failed(msg) => col()
                .gap(6.0)
                .child(kit::label_wrap(msg, theme::SMALL, t.text3))
                .child(
                    compact_secondary_btn("covers-retry", tr!("settings.covers_retry"), t)
                        .on_press(Lyra::ensure_cover_codecs),
                ),
        }
    } else {
        cover_help
    };
    let mut sections = vec![theme_palette_section(s, t)];
    if let Some(mode_row) = theme_row {
        sections.push(mode_row);
    }
    sections.extend([
        accent_color_section(s, t),
        zoom_row(s, t),
        playbar_row,
        fullscreen_row,
        setting_row(tr!("settings.logo"), logos, t),
        col()
            .w_full()
            .gap(4.0)
            .child(setting_row(tr!("settings.covers"), films, t))
            .child(cover_help),
        toggle_row(
            "rm-switch",
            tr!("settings.reduce_motion"),
            tr!("settings.reduce_motion_note"),
            s.reduce_motion,
            t,
            |s| {
                s.reduce_motion = !s.reduce_motion;
                s.films.reset();
                s.save_soon();
            },
        ),
        #[cfg(target_os = "linux")]
        toggle_row(
            "ambient-frame-limit",
            tr!("settings.idle_fps"),
            tr!("settings.idle_fps_note"),
            s.limit_ambient_fps,
            t,
            |s| {
                s.limit_ambient_fps = !s.limit_ambient_fps;
                s.save_soon();
            },
        ),
        toggle_row(
            "rt-switch",
            tr!("settings.reduce_transparency"),
            tr!("settings.reduce_transparency_note"),
            s.reduce_transparency,
            t,
            |s| {
                s.reduce_transparency = !s.reduce_transparency;
                s.save_soon();
            },
        ),
    ]);
    card_sections(
        "appearance",
        tr!("settings.appearance.title"),
        tr!("settings.appearance.note"),
        sections,
        t,
    )
}

fn desktop_card(s: &Lyra, own_frame: bool, t: Theme) -> El {
    let mut items = vec![
        toggle_row(
            "notify-switch",
            tr!("settings.notify"),
            tr!("settings.notify_note"),
            s.notifications,
            t,
            |s| {
                s.notifications = !s.notifications;
                s.save_soon();
            },
        ),
        toggle_row(
            "discord-presence",
            tr!("settings.discord"),
            tr!("settings.discord_note"),
            s.discord_presence,
            t,
            Lyra::toggle_discord,
        ),
        toggle_row(
            "mini-ontop-switch",
            tr!("settings.mini_top"),
            tr!("settings.mini_top_note"),
            s.mini.on_top,
            t,
            Lyra::toggle_mini_on_top,
        ),
    ];
    if s.frame_choice(own_frame) {
        let on = s.wants_own_frame();
        let subtitle = if on == s.frame_launch.own_frame {
            tr!("settings.frame_note")
        } else {
            tr!("settings.frame_restart")
        };
        items.push(toggle_row_badge(
            "own-frame-switch",
            tr!("settings.frame"),
            Some(kit::beta_badge("window-frame-beta", t)),
            subtitle,
            on,
            t,
            Lyra::toggle_own_frame,
        ));
    }
    card_sections(
        "desktop",
        tr!("settings.desktop"),
        tr!("settings.desktop_note"),
        items,
        t,
    )
}

fn search_card(s: &Lyra, t: Theme) -> El {
    card_sections(
        "search-settings",
        tr!("action.search"),
        tr!("settings.search_note"),
        [toggle_row(
            "search-suggestions-popup-switch",
            tr!("settings.suggestions"),
            tr!("settings.suggestions_note"),
            s.search_suggestions_popup,
            t,
            Lyra::toggle_search_suggestions_popup,
        )],
        t,
    )
}

pub(super) fn toggle_row(
    key: &str,
    title: &str,
    subtitle: &str,
    on: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + Send + Sync + 'static,
) -> El {
    toggle_row_badge(key, title, None, subtitle, on, t, on_press)
}

pub(super) fn toggle_row_badge(
    key: &str,
    title: &str,
    badge: Option<El>,
    subtitle: &str,
    on: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + Send + Sync + 'static,
) -> El {
    let title_el = match badge {
        Some(b) => row()
            .gap(6.0)
            .center_y()
            .flex_wrap()
            .child(kit::label(title, theme::BODY, t.text))
            .child(b),
        None => kit::label(title, theme::BODY, t.text),
    };
    row()
        .w_full()
        .center_y()
        .gap(14.0)
        .child(flex_col().gap(2.0).child(title_el).child(kit::label_wrap(
            subtitle,
            theme::SMALL,
            t.text3,
        )))
        .child(switch(key, title, on, t).on_press(on_press))
}

fn quality_card(s: &Lyra, t: Theme) -> El {
    let options = [
        (
            QualityPref::High,
            tr!("settings.quality_high"),
            "AAC 256 kbps",
            tr!("settings.quality_high_note"),
        ),
        (
            QualityPref::Lossless,
            tr!("label.lossless"),
            tr!("settings.quality_lossless_spec"),
            tr!("settings.quality_lossless_note"),
        ),
        (
            QualityPref::HiResLossless,
            tr!("label.hi_res_lossless"),
            tr!("settings.quality_hi_res_spec"),
            tr!("settings.quality_hi_res_note"),
        ),
    ];
    let mut list = col()
        .gap(0.0)
        .w_full()
        .role("radiogroup")
        .label(tr!("label.audio_quality"));
    for (idx, (q, title, spec, desc)) in options.into_iter().enumerate() {
        let on = s.pref == q;
        let row_el = row()
            .key(format!("q-{q:?}"))
            .paint_order(-i16::from(on))
            .w_full()
            .min_h(48.0)
            .px(10.0)
            .py(8.0)
            .gap(12.0)
            .center_y()
            .radius(8.0)
            .hover(t.hover)
            .motion(theme::SNAP)
            .role("radio")
            .label(title)
            .checked(on)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.set_quality(q))
            .child_opt(on.then(|| {
                kit::sliding_pill("quality-selection", 8.0).fill(t.accent.alpha(if t.dark {
                    0.08
                } else {
                    0.06
                }))
            }))
            .child(
                el().key("dot")
                    .size(17.0, 17.0)
                    .radius(8.5)
                    .center()
                    .border(
                        if on { 5.0 } else { 1.5 },
                        if on { t.accent } else { t.text3 },
                    )
                    .motion(theme::SNAP),
            )
            .child(
                flex_col()
                    .key("copy")
                    .gap(1.0)
                    .child(kit::label_wrap(title, theme::BODY_STRONG, t.text))
                    .child(kit::label_wrap(desc, theme::SMALL, t.text3)),
            )
            .child(kit::label(spec, theme::NUM, if on { t.text } else { t.text2 }).key("spec"));
        list = list.child(row_el);
        if idx < 2 {
            list = list.child(el().w_full().px(10.0).child(kit::divider_subtle(t)));
        }
    }
    let exact = s.bit_perfect_enabled();
    let mut atmos_section = col()
        .key("settings-atmos")
        .w_full()
        .gap(14.0)
        .motion(theme::SNAP)
        .child(
            kit::bypassed(
                toggle_row(
                    "dolby-atmos-switch",
                    tr!("label.atmos"),
                    tr!("settings.atmos_note"),
                    s.dolby_atmos,
                    t,
                    Lyra::toggle_dolby_atmos,
                ),
                exact,
            )
            .key("atmos-head"),
        );
    // Bit-perfect audio is always stereo.
    if s.dolby_atmos && !exact {
        let spatial = segmented_choice(
            "spatial-audio",
            s.spatial_audio,
            [
                (SpatialMode::Auto, "Auto", tr!("settings.auto")),
                (SpatialMode::On, "On", tr!("label.on")),
                (SpatialMode::Off, "Off", tr!("label.off")),
            ],
            180.0,
            t,
            |s, mode, _| s.set_spatial_audio(mode),
        );
        atmos_section = atmos_section.child(detail_reveal(
            col()
                .key("atmos-spatial-details")
                .w_full()
                .gap(14.0)
                .child(kit::divider_subtle(t).key("atmos-spatial-sep"))
                .child(
                    toggle_row(
                        "atmos-spatial-switch",
                        tr!("settings.atmos_only"),
                        tr!("settings.atmos_only_note"),
                        s.atmos_spatial_only,
                        t,
                        Lyra::toggle_atmos_spatial_only,
                    )
                    .key("atmos-spatial-row"),
                )
                .child(kit::divider_subtle(t).key("spatial-audio-sep"))
                .child(
                    row()
                        .key("spatial-audio-row")
                        .w_full()
                        .center_y()
                        .gap(14.0)
                        .child(
                            flex_col()
                                .gap(2.0)
                                .child(
                                    row()
                                        .gap(6.0)
                                        .center_y()
                                        .flex_wrap()
                                        .child(kit::label(
                                            tr!("settings.spatial"),
                                            theme::BODY,
                                            t.text,
                                        ))
                                        .child(kit::beta_badge("spatial-beta", t)),
                                )
                                .child(kit::label_wrap(
                                    tr!("settings.spatial_note"),
                                    theme::SMALL,
                                    t.text3,
                                )),
                        )
                        .child(spatial),
                ),
        ));
    }
    let c = settings_card("quality", t)
        .motion(theme::SNAP)
        .child(card_head(
            tr!("label.audio_quality"),
            tr!("settings.quality_note"),
            t,
        ))
        .child(list)
        .child(kit::divider_subtle(t))
        .child(atmos_section);
    c.child_opt(s.quality.as_ref().map(|q| {
        row()
            .key("q-now-row")
            .gap(8.0)
            .center_y()
            .pt(2.0)
            .child(kit::label(
                tr!("settings.now_streaming"),
                theme::SMALL,
                t.text3,
            ))
            .child(kit::stream_readout("q-now", q, t.text2))
    }))
}

fn account_card(s: &Lyra, w: f32, t: Theme) -> El {
    let mut c = settings_card("account", t).child(card_head(
        tr!("account.title"),
        if s.be.mock {
            tr!("account.demo_note")
        } else {
            tr!("account.note")
        },
        t,
    ));
    let sign_out = || {
        secondary_btn("acct-out", None, tr!("account.sign_out"), t)
            .on_press(|s: &mut Lyra| s.sign_out())
    };
    let signed_in = match &s.settings.account {
        AccountUi::SignedIn { storefront } => Some(storefront.to_uppercase()),
        _ => None,
    };
    if !s.be.mock && s.settings.runtime_missing {
        return c.child(setup_block(s, t));
    }
    if s.on_code_step() {
        return c.child(sign_in_code(s, w, t));
    }
    if let Some(sf) = &signed_in {
        let (dot, msg) = if s.be.mock {
            (t.green, tr!("account.demo_active").to_string())
        } else if s.lossless_active() || s.settings.drm == DrmUi::Done {
            (t.green, tr!("account.signed_in", storefront = sf))
        } else if s.drm_restoring() || matches!(s.settings.lossless, Load::Idle | Load::Loading) {
            (t.amber, tr!("account.connecting", storefront = sf))
        } else if !s.native_sign_in_available() {
            (t.text3, tr!("account.no_playback", storefront = sf))
        } else {
            let msg = s.settings.expired_notice().map_or_else(
                || tr!("account.sign_in_again", storefront = sf),
                str::to_owned,
            );
            return c
                .child(status_row(t.amber, msg, Some(sign_out()), t))
                .child(sign_in_form(s, tr!("account.sign_in"), w, t));
        };
        if let Some(profile) = account_profile_block(s, t) {
            c = c.child(profile);
        }
        return c.child(status_row(dot, msg, Some(sign_out()), t));
    }
    match &s.settings.account {
        AccountUi::Linking => {
            return c.child(status_row(t.amber, tr!("account.loading_library"), None, t));
        }
        AccountUi::LinkFailed { message } if s.settings.expired_notice().is_none() => {
            let retry = secondary_btn("acct-retry", None, tr!("action.try_again"), t)
                .on_press(|s: &mut Lyra| s.link_drm_account());
            return c
                .child(status_row(t.amber, message.as_str(), None, t))
                .child(
                    row()
                        .gap(10.0)
                        .w_full()
                        .child(el().grow(1.0))
                        .child(sign_out())
                        .child(retry),
                );
        }
        _ => {}
    }
    if !s.be.mock && (!s.settings.restored || s.drm_restoring()) {
        return c.child(status_row(t.amber, tr!("account.restoring"), None, t));
    }
    if !s.native_sign_in_available() {
        let (dot, msg) = match &s.settings.lossless {
            Load::Ready(l) => (t.text3, tr!("account.unavailable", detail = l.detail)),
            Load::Failed(e) => (t.red, e.clone()),
            _ => (t.text3, tr!("account.checking").to_string()),
        };
        return c.child(status_row(dot, msg, None, t));
    }
    if let Some(notice) = s.settings.expired_notice() {
        c = c.child(status_row(t.amber, notice, Some(sign_out()), t));
    } else if let Some(notice) = &s.settings.session_notice {
        c = c.child(status_row(t.amber, notice.as_str(), None, t));
    }
    c.child(sign_in_form(s, tr!("account.sign_in"), w, t))
}

fn account_profile_block(s: &Lyra, t: Theme) -> Option<El> {
    let signed_in =
        s.settings.creds.signed_in() || matches!(s.settings.account, AccountUi::SignedIn { .. });
    if !signed_in {
        return None;
    }
    match &s.account_profile {
        Load::Ready(profile) => Some(account_profile_details(s, profile, t)),
        Load::Failed(_) => Some(
            row()
                .key("account-profile-fallback")
                .w_full()
                .flex_wrap()
                .gap(10.0)
                .center_y()
                .child(
                    kit::label(tr!("account.profile_unavailable"), theme::BODY, t.text2)
                        .grow(1.0)
                        .shrink()
                        .wrap(),
                )
                .child(
                    secondary_btn(
                        "account-profile-retry",
                        None,
                        tr!("action.try_again_button"),
                        t,
                    )
                    .on_press(|s: &mut Lyra| s.load_account_profile()),
                ),
        ),
        Load::Loading => Some(
            row()
                .key("account-profile-loading")
                .w_full()
                .gap(12.0)
                .center_y()
                .child(el().size(20.0, 20.0).radius(10.0).fill(t.control))
                .child(kit::label(
                    tr!("account.profile_loading"),
                    theme::BODY,
                    t.text3,
                )),
        ),
        Load::Idle => None,
    }
}

fn account_initial(profile: &lyra_core::AccountProfile) -> String {
    profile
        .display_name
        .as_deref()
        .and_then(|name| name.trim().chars().next())
        .map(|ch| ch.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "♪".to_string())
}

fn account_avatar_el(s: &Lyra, profile: &lyra_core::AccountProfile, t: Theme) -> El {
    let side = 48.0;
    let initial = account_initial(profile);
    let base = el()
        .key("account-avatar")
        .size(side, side)
        .radius(side / 2.0)
        .clip_rounded(side / 2.0)
        .role("img")
        .label(tr!("account.profile_photo"));
    if let Some(art) = profile.avatar.as_ref() {
        if let Some(picture) = s.account_avatar_picture(art) {
            return base.child(
                el().size(side, side)
                    .clip_rounded(side / 2.0)
                    .pixels_fit(&picture.px, rune::SurfaceFit::Fill),
            );
        }
        let art = art.clone();
        return base
            .fill(t.control)
            .center()
            .on_visible(move |s: &mut Lyra, visible, _| {
                if visible {
                    s.request_account_avatar(&art, crate::art::SMALL);
                }
            })
            .child(text(initial).font(theme::H3).color(t.text2));
    }
    base.fill(t.control)
        .center()
        .child(text(initial).font(theme::H3).color(t.text2))
}

fn account_profile_details(s: &Lyra, profile: &lyra_core::AccountProfile, t: Theme) -> El {
    let mut details = col().grow(1.0).shrink().min_w(0.0).gap(3.0);
    if let Some(name) = profile.display_name.as_deref() {
        details =
            details.child(kit::label_trunc(name, theme::H3, t.text).key("account-display-name"));
    } else {
        details = details.child(
            kit::label_trunc(tr!("account.display_name_missing"), theme::BODY, t.text3)
                .key("account-display-name"),
        );
    }
    if let Some(handle) = profile.handle.as_deref() {
        details = details.child(
            text(format!("@{handle}"))
                .key("account-handle")
                .font(theme::SMALL)
                .color(t.text2)
                .truncate(),
        );
    }
    let (subscription, color) = match profile.subscription {
        lyra_core::AccountSubscription::Active => (tr!("account.subscription_active"), t.green),
        lyra_core::AccountSubscription::Inactive => (tr!("account.subscription_inactive"), t.amber),
        lyra_core::AccountSubscription::Unknown => (tr!("account.subscription_unknown"), t.text3),
    };
    details = details.child(
        text(subscription)
            .key("account-subscription")
            .font(theme::SMALL)
            .color(color),
    );
    if let Some(storefront) = profile.storefront.as_deref() {
        details = details.child(
            text(tr!(
                "account.subscription_storefront",
                storefront = storefront.to_uppercase()
            ))
            .key("account-subscription-storefront")
            .font(theme::TINY)
            .color(t.text3),
        );
    }
    row()
        .key("account-profile")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(account_avatar_el(s, profile, t))
        .child(details)
}

fn setup_block(s: &Lyra, t: Theme) -> El {
    let err = match &s.settings.drm {
        DrmUi::Failed(msg) => Some(kit::label_wrap(msg, theme::SMALL, t.red)),
        _ => None,
    };
    let action = if s.settings.installing {
        let pct = s
            .settings
            .install
            .as_deref()
            .and_then(|p| p.fraction())
            .map_or(0.0, |f| f * 100.0);
        kit::label(
            tr!("account.downloading", percent = format!("{:.0}", pct)),
            theme::BODY,
            t.text2,
        )
    } else {
        accent_btn(
            "runtime-install",
            None,
            tr!("account.download_libraries"),
            t,
        )
        .on_press(|s: &mut Lyra| s.install_runtime())
    };
    col()
        .key("runtime-setup")
        .gap(12.0)
        .w_full()
        .child(kit::label_wrap(
            tr!("account.needs_libraries"),
            theme::BODY,
            t.text2,
        ))
        .child_opt(err)
        .child(row().w_full().child(el().grow(1.0)).child(action))
}

pub(super) fn maybe_press(btn: El, busy: bool, on_press: fn(&mut Lyra)) -> El {
    if busy {
        btn.opacity(0.6)
    } else {
        btn.on_press(on_press)
    }
}

fn sign_in_code(s: &Lyra, w: f32, t: Theme) -> El {
    let busy = s.settings.drm == DrmUi::Busy;
    let sending = busy && s.settings.code_resend;
    let verify = accent_btn(
        "drm-verify",
        Some(&icons::CHECK),
        if busy && !sending {
            tr!("setup.verifying")
        } else {
            tr!("account.verify")
        },
        t,
    );
    let resend = secondary_btn(
        "drm-resend",
        None,
        if sending {
            tr!("account.sending")
        } else {
            tr!("account.send_code")
        },
        t,
    );
    col()
        .key("signin-code")
        .gap(12.0)
        .w_full()
        .child(kit::label_wrap(
            tr!("account.enter_code"),
            theme::BODY,
            t.text2,
        ))
        .child(
            (if w < 420.0 { col() } else { row() })
                .gap(10.0)
                .items_end()
                .w_full()
                .child(field(
                    "f-code",
                    tr!("account.code"),
                    text_input(
                        &s.settings.code,
                        theme::H3.tracking(5.0).features("'tnum' 1"),
                    )
                    .key("code-input")
                    .single_line()
                    .placeholder("000000", t.text3)
                    .color(t.text)
                    .on_edit(|s: &mut Lyra| &mut s.settings.code)
                    .on_input_change(|s: &mut Lyra, _| s.on_code_edited())
                    .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.drm_submit_code()),
                    t,
                ))
                .child(maybe_press(verify, busy, Lyra::drm_submit_code)),
        )
        .child(kit::label_wrap(
            tr!("account.code_help"),
            theme::SMALL,
            t.text3,
        ))
        .child_opt(
            s.settings
                .code_error
                .as_deref()
                .map(|err| kit::label_wrap(err, theme::SMALL, t.red)),
        )
        .child(
            row()
                .gap(10.0)
                .center_y()
                .w_full()
                .child(
                    secondary_btn("drm-cancel", None, tr!("action.cancel"), t)
                        .on_press(Lyra::drm_cancel_code),
                )
                .child(el().grow(1.0))
                .child(maybe_press(resend, busy, Lyra::drm_resend_code)),
        )
}

fn sign_in_form(s: &Lyra, cta: &str, w: f32, t: Theme) -> El {
    if s.on_code_step() {
        return sign_in_code(s, w, t);
    }
    let busy = s.settings.drm == DrmUi::Busy;
    let btn = accent_btn(
        "drm-in",
        Some(&icons::LOCK),
        if busy { tr!("account.signing_in") } else { cta },
        t,
    );
    let foot = row()
        .gap(12.0)
        .center_y()
        .w_full()
        .child(match &s.settings.drm {
            DrmUi::Failed(e) => kit::label_wrap(e, theme::SMALL, t.red).grow(1.0).shrink(),
            _ => el().grow(1.0),
        })
        .child(maybe_press(btn, busy, Lyra::sign_in));
    col()
        .key("signin-form")
        .gap(12.0)
        .w_full()
        .child(
            (if w < 500.0 { col() } else { row() })
                .gap(12.0)
                .w_full()
                .child(field(
                    "f-id",
                    tr!("account.apple_id"),
                    text_input(&s.settings.apple_id, theme::BODY)
                        .key("appleid-input")
                        .single_line()
                        .placeholder("name@example.com", t.text3)
                        .color(t.text)
                        .on_edit(|s: &mut Lyra| &mut s.settings.apple_id),
                    t,
                ))
                .child(field(
                    "f-pw",
                    tr!("account.password"),
                    secret_input(&s.settings.password, theme::BODY)
                        .key("password-input")
                        .placeholder(tr!("account.password"), t.text3)
                        .color(t.text)
                        .on_secret_edit(|s: &mut Lyra| &mut s.settings.password)
                        .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.sign_in()),
                    t,
                )),
        )
        .child(foot)
}

pub(super) fn field(key: &str, lbl: &str, input: El, t: Theme) -> El {
    flex_col()
        .key(key)
        .gap(5.0)
        .w_full()
        .child(kit::label(lbl, theme::SMALL_STRONG, t.text2))
        .child(
            row()
                .h(34.0)
                .px(11.0)
                .center_y()
                .radius(8.0)
                .w_full()
                .min_w(0.0)
                .fill(if t.dark { t.surface_alt } else { t.bg })
                .border(
                    1.0,
                    if t.dark {
                        t.sep
                    } else {
                        Color::BLACK.alpha(0.14)
                    },
                )
                .child(input.label(lbl).grow(1.0).shrink()),
        )
}

pub fn switch(key: &str, lbl: &str, on: bool, t: Theme) -> El {
    let (w, h, k) = (38.0, 22.0, 18.0);
    let inset = (h - k) / 2.0;
    el().key(key)
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { t.accent } else { t.control })
        .motion(theme::SNAP)
        .role("switch")
        .label(lbl)
        .checked(on)
        .focusable(true)
        .child(
            el().key("knob")
                .absolute(if on { w - k - inset } else { inset }, inset)
                .size(k, k)
                .radius(k / 2.0)
                .fill(Color::WHITE)
                .shadow(1.0, 3.0, Color::BLACK.alpha(0.28))
                .motion(theme::SNAP),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Page, Saved};
    use crate::backend::Backend;
    use rune::{Env, Runtime, TextEdit};

    #[test]
    fn discord_sharing_needs_only_one_switch() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 3200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(!rt.state.discord_presence);
        rt.click("discord-presence");
        rt.frame(0.3);
        assert!(rt.state.discord_presence);
        rt.click("discord-presence");
        assert!(!rt.state.discord_presence);
    }

    #[test]
    fn appearance_uses_the_startup_language_without_a_picker() {
        let labels = |locale| {
            crate::i18n::apply(Some(locale));
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.go(Page::Settings);
            let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 3200.0), Env::default());
            rt.frame(0.0);
            rt.frame(0.5);
            assert!(rt.find("language-section").is_none());
            let elements = rt.elements();
            ["nav-home", "nav-settings", "theme-Dark"].map(|key| {
                elements
                    .iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .and_then(|e| e.label.clone())
                    .unwrap_or_else(|| panic!("no label for {key}"))
            })
        };
        let english = labels("en");
        assert_eq!(english, ["Home", "Settings", "Dark"]);
        for (label, english) in labels("zh-Hans").into_iter().zip(english) {
            assert_ne!(label, english);
        }
    }

    #[test]
    fn compact_sidebar_keeps_search_and_toggle_on_the_top_row() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2600.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        let (_, before) = rt.find("sidebar-search-box").unwrap();
        for logo in ["Lirel", "Apple Music"] {
            rt.click(&format!("sidebar-logo-{logo}"));
            rt.frame(0.3);
            assert!(rt.find("sidebar-wordmark").is_some());
            assert_eq!(rt.find("sidebar-search-box").unwrap().1, before);
        }
        rt.click("sidebar-logo-None");
        rt.frame(0.3);
        assert!(rt.find("sidebar-wordmark").is_none());
        let (x, y) = rt.find("sidebar-search-box").unwrap();
        let (bx, by) = rt.find("toggle-sidebar").unwrap();
        assert!(y < before && x < bx && (y - by).abs() < 1.0);
        rt.click("search-input");
        rt.frame(0.3);
        assert_eq!(rt.state.page, Page::Search);
        rt.state.query = TextEdit::new("song");
        rt.frame(0.3);
        rt.click("sidebar-search-clear");
        assert!(rt.state.query.text.is_empty());
        rt.click("toggle-sidebar");
        assert!(!rt.state.sidebar_open);
    }

    #[test]
    fn custom_theme_palette_and_accent_hex_controls_update_state_cleanly() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        assert_eq!(rt.state.custom_theme, None);
        assert!(rt.find("theme-palette-default").is_some());
        assert!(rt.find("theme-palette-nord").is_some());
        assert!(rt.find("appearance-mode-row").is_some());

        // Select built-in Nord dark theme: Appearance mode (System/Light/Dark) disappears because
        // fixed-palette custom themes do not support Light/Dark mode toggling.
        rt.click("theme-palette-nord");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme.as_deref(), Some("nord"));
        assert!(rt.find("appearance-mode-row").is_none());
        let resolved_nord = rt.state.active_theme(false, 1.0);
        assert!(resolved_nord.dark);
        assert_eq!(resolved_nord.bg, Color::srgb(0x2E3440));

        // Switch to built-in Catppuccin Latte light theme: Appearance mode remains hidden.
        rt.click("theme-palette-catppuccin-latte");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme.as_deref(), Some("catppuccin-latte"));
        assert!(rt.find("appearance-mode-row").is_none());
        assert!(!rt.state.active_theme(true, 1.0).dark);

        // Selecting Standard restores Appearance mode (System/Light/Dark) cleanly.
        rt.click("theme-palette-default");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme, None);
        assert!(rt.find("appearance-mode-row").is_some());
        rt.click("theme-Dark");
        rt.frame(0.3);
        assert_eq!(rt.state.appearance, Appearance::Dark);

        // Invalid accent hex displays inline error and leaves accent untouched.
        rt.update(|s, _| s.accent_hex_input = TextEdit::new("#zzzzzz"));
        rt.frame(0.2);
        rt.click("accent-hex-apply");
        rt.frame(0.2);
        assert_eq!(rt.state.accent, theme::Accent::Red);
        assert!(rt.state.accent_hex_error.is_some());
        assert!(rt.find("accent-hex-error").is_some());

        // Valid custom accent hex applies Accent::Custom and clears the error.
        rt.update(|s, _| s.accent_hex_input = TextEdit::new("#3b82f6"));
        rt.frame(0.2);
        rt.click("accent-hex-apply");
        rt.frame(0.3);
        assert_eq!(rt.state.accent, theme::Accent::Custom(0x3B82F6));
        assert!(rt.state.accent_hex_error.is_none());
        assert_eq!(rt.state.accent_hex_input.text, "#3B82F6");
        assert!(rt.find("accent-hex-error").is_none());

        // Clicking a preset dot switches back cleanly.
        rt.click("accent-Green");
        rt.frame(0.2);
        assert_eq!(rt.state.accent, theme::Accent::Green);

        // Creating a sample theme in a temp dir reloads it and lets the UI select it.
        let dir = tempfile::tempdir().unwrap();
        rt.update(|s, _| s.create_sample_theme_in(dir.path()));
        rt.frame(0.3);
        assert!(rt.find("theme-palette-user:my-theme").is_some());
        rt.click("theme-palette-user:my-theme");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme.as_deref(), Some("user:my-theme"));

        // Narrow window layout renders without panics or overflow.
        let mut narrow_app = Lyra::new(Backend::mock(), Saved::default());
        narrow_app.sync = true;
        narrow_app.boot();
        narrow_app.go(Page::Settings);
        narrow_app.custom_theme = Some("catppuccin-mocha".into());
        narrow_app.accent = theme::Accent::Custom(0xCBA6F7);
        let mut narrow_rt =
            Runtime::new(narrow_app, crate::ui::view, (580.0, 2200.0), Env::default());
        narrow_rt.frame(0.0);
        narrow_rt.frame(0.5);
        assert!(narrow_rt.find("theme-palette-catppuccin-mocha").is_some());
        assert!(narrow_rt.find("accent-hex-apply").is_some());
    }

    #[test]
    fn ambient_frame_limit_is_only_offered_on_linux() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 3200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        if cfg!(target_os = "linux") {
            assert!(!rt.state.limit_ambient_fps);
            rt.click("ambient-frame-limit");
            rt.frame(0.3);
            assert!(rt.state.limit_ambient_fps);
            rt.click("ambient-frame-limit");
            assert!(!rt.state.limit_ambient_fps);
        } else {
            assert!(rt.find("ambient-frame-limit").is_none());
        }
    }

    #[test]
    fn playbar_style_toggle_switches_live_and_theme_chips_never_shift_vertically() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 3000.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        // Regression test for Bug 6 & fixed-palette mode hiding:
        // - Clicking custom theme chips must NEVER shift the chip grid vertically.
        // - Appearance mode (System/Light/Dark) is shown ONLY for Standard and hidden for
        //   fixed-palette custom themes that do not support light/dark toggling.
        assert!(rt.find("appearance-mode-row").is_some());
        let grid_y = |rt: &Runtime<Lyra>| rt.presented("theme-palette-grid").unwrap().0[1];
        let initial_y = grid_y(&rt);
        for (target, expect_mode_visible) in [
            ("theme-palette-nord", false),
            ("theme-palette-catppuccin-latte", false),
            ("theme-palette-catppuccin-mocha", false),
            ("theme-palette-default", true),
            ("theme-Dark", true),
        ] {
            rt.click(target);
            rt.frame(0.3);
            let now_y = grid_y(&rt);
            assert!(
                (now_y - initial_y).abs() < 0.5,
                "theme-palette-grid shifted after clicking {target}: initial y={initial_y}, now y={now_y}"
            );
            assert_eq!(
                rt.find("appearance-mode-row").is_some(),
                expect_mode_visible,
                "Appearance mode row visibility mismatch after clicking {target}"
            );
        }

        // Switching PlaybarStyle in Settings updates the rendered playbar live.
        assert_eq!(rt.state.playbar_style, PlaybarStyle::Floating);
        let floating_rect = rt.presented("player").unwrap().0;
        assert!((floating_rect[3] - crate::ui::BAR_H).abs() < 0.5);

        rt.click("playbar-style-MacOs");
        rt.frame(0.3);
        assert_eq!(rt.state.playbar_style, PlaybarStyle::MacOs);
        let macos_rect = rt.presented("player").unwrap().0;
        assert!((macos_rect[3] - 56.0).abs() < 0.5);
        assert!(((macos_rect[1] + macos_rect[3]) - (3000.0 - crate::ui::INSET)).abs() < 0.5);

        rt.click("playbar-style-Floating");
        rt.frame(0.3);
        assert_eq!(rt.state.playbar_style, PlaybarStyle::Floating);
        let back_rect = rt.presented("player").unwrap().0;
        assert!((back_rect[3] - crate::ui::BAR_H).abs() < 0.5);

        // Selecting a lyrics font updates state and keeps the live preview rendered.
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Sans);
        rt.click("lyrics-font-menu");
        rt.frame(0.5);
        rt.click("lyrics-font-Editorial");
        rt.frame(0.2);
        assert_eq!(rt.state.font_menu, None);
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Editorial);
        assert!(rt.find("lyrics-font-preview").is_some());

        // Applying a custom system font family works live and validates invalid input.
        rt.update(|s, _| s.custom_font_input = TextEdit::new("Bad;Font"));
        rt.frame(0.1);
        rt.click("lyrics-font-custom-apply");
        rt.frame(0.2);
        assert!(rt.state.custom_font_error.is_some());
        assert!(rt.find("custom-font-error").is_some());

        rt.update(|s, _| s.custom_font_input = TextEdit::new("EB Garamond"));
        rt.frame(0.1);
        rt.click("lyrics-font-custom-apply");
        rt.frame(0.2);
        assert_eq!(
            rt.state.lyrics_font,
            theme::LyricsFont::custom("EB Garamond").unwrap()
        );
        assert!(rt.find("custom-font-error").is_none());

        // A typed font stays in the menu after another one is chosen.
        rt.update(|s, tx| s.set_lyrics_font_tx(theme::LyricsFont::Sans, tx));
        rt.click("lyrics-font-menu");
        rt.frame(0.5);
        rt.click("lyrics-font-Custom");
        rt.frame(0.2);
        assert_eq!(
            rt.state.lyrics_font,
            theme::LyricsFont::custom("EB Garamond").unwrap()
        );

        // Picking a custom palette offers the 1-click "Match <Theme>" accent action.
        rt.click("theme-palette-nord");
        rt.frame(0.2);
        assert!(rt.find("accent-match-theme").is_some());
        rt.click("accent-match-theme");
        rt.frame(0.2);
        assert_eq!(rt.state.accent, theme::Accent::Custom(0x88C0D0));
        assert!(rt.find("accent-match-theme").is_none());
    }

    #[test]
    fn fullscreen_layout_can_be_changed_in_appearance_settings() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 3200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        assert_eq!(rt.state.fullscreen_layout, FullscreenLayout::Immersive);
        rt.click("fullscreen-layout-Classic");
        rt.frame(0.2);
        assert_eq!(rt.state.fullscreen_layout, FullscreenLayout::Classic);
        rt.click("fullscreen-layout-Immersive");
        rt.frame(0.2);
        assert_eq!(rt.state.fullscreen_layout, FullscreenLayout::Immersive);
    }

    #[test]
    fn interface_font_and_lyrics_size_and_weight_apply_live() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 3200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        rt.click("interface-font-menu");
        rt.frame(0.5);
        rt.click("interface-font-Serif");
        rt.frame(0.2);
        assert_eq!(rt.state.interface_font, theme::InterfaceFont::Serif);
        assert_eq!(
            rt.font_families().0,
            theme::InterfaceFont::Serif.families().0
        );

        rt.update(|s, _| s.custom_font_input = TextEdit::new("Fira Sans"));
        rt.frame(0.1);
        rt.click("interface-font-custom-apply");
        rt.frame(0.2);
        assert_eq!(rt.font_families().0, "Fira Sans, Inter");
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Sans);

        rt.click("interface-font-menu");
        rt.frame(0.5);
        assert!(rt.find("interface-font-Custom").is_some());
        rt.click("interface-font-Default");
        rt.frame(0.2);
        assert_eq!(rt.font_families().0, "Inter");

        rt.click("lyrics-size-Larger");
        rt.click("lyrics-weight-Bold");
        rt.frame(0.2);
        let ty = rt.state.lyrics_type();
        assert_eq!(ty.size, theme::LyricsSize::Larger);
        assert_eq!(ty.weight, theme::LyricsWeight::Bold);
    }

    #[test]
    fn offline_mode_toggle_works_and_wide_settings_column_is_centered() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (2048.0, 1280.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        let frame = rt.presented("settings-frame").unwrap().0;
        let col_rect = rt.presented("settings").unwrap().0;
        assert!((col_rect[2] - 780.0).abs() < 0.5);
        let left_margin = col_rect[0] - frame[0];
        let right_margin = (frame[0] + frame[2]) - (col_rect[0] + col_rect[2]);
        assert!(
            (left_margin - right_margin).abs() < 1.5,
            "settings column should be centered on wide windows: left={left_margin}, right={right_margin}"
        );

        assert!(!rt.state.offline_mode);
        rt.click("offline-mode-switch");
        rt.frame(0.2);
        assert!(rt.state.offline_mode);
        rt.click("offline-mode-switch");
        rt.frame(0.2);
        assert!(!rt.state.offline_mode);
    }

    #[test]
    fn quality_and_appearance_pills_glide_without_shifting_sibling_text() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.pref = QualityPref::High;
        app.appearance = Appearance::System;
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 2800.0), Env::default());
        rt.frame(0.0);
        for _ in 0..40 {
            rt.frame(0.02);
        }

        let text_rect = |rt: &Runtime<Lyra>, needle: &str| {
            rt.elements()
                .into_iter()
                .find(|e| !e.exiting && e.text.as_deref() == Some(needle))
                .unwrap_or_else(|| panic!("missing live text `{needle}`"))
                .rect
        };
        let has_exiting_text = |rt: &Runtime<Lyra>, needle: &str| {
            rt.elements()
                .into_iter()
                .any(|e| e.exiting && e.text.as_deref() == Some(needle))
        };

        let high_row = rt.presented("q-High").expect("q-High").0;
        let lossless_row = rt.presented("q-Lossless").expect("q-Lossless").0;
        let high_title_x = text_rect(&rt, tr!("settings.quality_high"))[0];
        let high_spec_x = text_rect(&rt, "AAC 256 kbps")[0];
        let lossless_title_x = text_rect(&rt, tr!("label.lossless"))[0];
        let lossless_spec_x = text_rect(&rt, tr!("settings.quality_lossless_spec"))[0];

        rt.click("q-Lossless");
        rt.frame(0.06);
        let mid_pill = rt.presented("q-Lossless/pill").expect("q-Lossless/pill").0;
        assert!(
            high_row[1] < mid_pill[1] && mid_pill[1] < lossless_row[1],
            "quality pill should glide mid-flight: high={high_row:?}, mid={mid_pill:?}, lossless={lossless_row:?}"
        );
        for (label, rest_x) in [
            (tr!("settings.quality_high"), high_title_x),
            ("AAC 256 kbps", high_spec_x),
            (tr!("label.lossless"), lossless_title_x),
            (tr!("settings.quality_lossless_spec"), lossless_spec_x),
        ] {
            let now_x = text_rect(&rt, label)[0];
            assert!(
                (now_x - rest_x).abs() < 0.5,
                "quality label `{label}` shifted horizontally mid-flight: rest={rest_x}, now={now_x}"
            );
            assert!(
                !has_exiting_text(&rt, label),
                "quality label `{label}` should not unmount/exit when pill toggles"
            );
        }
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02), "quality selection must settle idle");

        // Appearance System -> Dark glides the pill without remounting or shifting labels.
        let sys_cell = rt.presented("theme-System").expect("theme-System").0;
        let dark_cell = rt.presented("theme-Dark").expect("theme-Dark").0;
        let sys_lbl_x = text_rect(&rt, tr!("settings.appearance.system"))[0];
        let dark_lbl_x = text_rect(&rt, tr!("settings.appearance.dark"))[0];

        rt.click("theme-Dark");
        rt.frame(0.06);
        let mid_app = rt.presented("theme-Dark/pill").expect("theme-Dark/pill").0;
        assert!(
            sys_cell[0] < mid_app[0] && mid_app[0] < dark_cell[0],
            "appearance pill should glide mid-flight: sys={sys_cell:?}, mid={mid_app:?}, dark={dark_cell:?}"
        );
        assert!(
            (text_rect(&rt, tr!("settings.appearance.system"))[0] - sys_lbl_x).abs() < 0.5
                && !has_exiting_text(&rt, tr!("settings.appearance.system")),
            "System label must stay mounted and stationary"
        );
        assert!(
            (text_rect(&rt, tr!("settings.appearance.dark"))[0] - dark_lbl_x).abs() < 0.5
                && !has_exiting_text(&rt, tr!("settings.appearance.dark")),
            "Dark label must stay mounted and stationary"
        );
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02), "appearance selection must settle idle");

        // Reduce Motion lands both pills at their destination immediately.
        rt.update(|s, _| s.reduce_motion = true);
        rt.frame(0.02);
        let hires_row = rt.presented("q-HiResLossless").expect("q-HiResLossless").0;
        rt.click("q-HiResLossless");
        rt.frame(0.02);
        let rm_pill = rt.presented("q-HiResLossless/pill").expect("rm pill").0;
        assert!(
            (rm_pill[1] - hires_row[1]).abs() < 1.0,
            "Reduce Motion must skip quality pill flight: rm={rm_pill:?}, dest={hires_row:?}"
        );
    }

    #[test]
    fn account_profile_shows_real_details_missing_unknown_and_retry_fallback() {
        use std::sync::Arc;

        use lyra_core::mock::MockCatalog;
        use lyra_core::{AccountProfile, AccountSubscription, Artwork};

        let mock = Arc::new(MockCatalog::default());
        mock.set_account_profile(AccountProfile {
            display_name: Some("Ada Lovelace".into()),
            handle: Some("ada".into()),
            subscription: AccountSubscription::Active,
            storefront: Some("it".into()),
            avatar: Some(Artwork {
                url_template: "https://cdn.example/avatar/{w}x{h}cc.jpg".into(),
                width: 640,
                height: 640,
                ..Artwork::default()
            }),
        });
        let mut be = Backend::mock();
        be.catalog = mock.clone();
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.boot();
        app.settings.account = AccountUi::SignedIn {
            storefront: "it".into(),
        };
        app.load_account_profile();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 1800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        assert!(rt.find("account-profile").is_some());
        assert!(rt.find("account-avatar").is_some());
        let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|text| text == "Ada Lovelace"));
        assert!(texts.iter().any(|text| text == "@ada"));
        assert!(
            texts
                .iter()
                .any(|text| text.contains("subscription active"))
        );
        assert!(texts.iter().any(|text| text.contains("Storefront IT")));

        // Missing display name is honest; explicit inactive differs from missing subscription.
        rt.update(|s, _| {
            s.account_profile = Load::Ready(AccountProfile {
                subscription: AccountSubscription::Inactive,
                ..AccountProfile::default()
            });
        });
        rt.frame(0.02);
        let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Display name unavailable"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("No active Apple Music subscription"))
        );

        // Failed profile shows an honest fallback with Retry, then recovers.
        mock.set_account_profile_failure(true);
        rt.update(|s, _| {
            s.account_profile = Load::Idle;
            s.load_account_profile();
        });
        rt.frame(0.02);
        assert!(rt.find("account-profile-fallback").is_some());
        assert!(rt.find("account-profile-retry").is_some());
        mock.set_account_profile_failure(false);
        rt.click("account-profile-retry");
        rt.frame(0.02);
        assert!(rt.find("account-profile").is_some());
        assert!(rt.find("account-profile-fallback").is_none());
    }

    #[test]
    fn zoom_controls_change_and_reset_zoom_from_settings() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 2800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);
        assert_eq!(rt.state.zoom_percent, 100);
        rt.click("zoom-in");
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 110);
        assert_eq!(rt.zoom(), 1.1);
        rt.click("zoom-out");
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 100);
        rt.click("zoom-out");
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 90);
        rt.click("zoom-reset");
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 100);
        assert_eq!(rt.zoom(), 1.0);
    }
}
