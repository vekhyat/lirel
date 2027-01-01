//! Audio output device picker (playbar popover + Settings), Settings → Playback card,
//! and the compact Tahoe-style 10-band Equalizer sheet.

use std::borrow::Cow;

use lyra_core::{
    AudioOutputDevice, EQ_BAND_LABELS, EqualizerPreset, MAX_CROSSFADE_SECS, MIN_CROSSFADE_SECS,
    OutputKind, QualityPref, StreamQuality, TransitionMode,
};
use rune::{
    Align, Anim, Color, Cursor, Drag, El, Phase, ScrollSpec, Side, Spring, Transition, Tx, col, el,
    row,
};

use crate::app::{BIT_PERFECT_OUTPUT, Load, Lyra, PlaybarStyle, gestures::Surface};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ChildOpt, flex_col, ic, icon_btn, secondary_btn, toggle_btn};
use crate::ui::lyrics_options::{vocals_percent, vocals_track};
use crate::ui::settings::{card_head, detail_reveal, settings_card, switch};

pub fn output_button(s: &Lyra, t: Theme) -> El {
    toggle_btn(
        "output-toggle",
        &icons::AIRPLAY,
        15.5,
        s.output_picker_open,
        tr!("sound.output"),
        t,
    )
    .on_press(|s: &mut Lyra| s.toggle_output_picker())
}

fn kind_icon(kind: OutputKind) -> &'static rune::Icon {
    match kind {
        OutputKind::Speaker => &icons::SPEAKER,
        OutputKind::Headphones => &icons::HEADPHONES,
        OutputKind::Display => &icons::DISPLAY,
        OutputKind::Usb => &icons::DAC,
        OutputKind::Bluetooth => &icons::BLUETOOTH,
    }
}

fn device_row(key: String, dev: &AudioOutputDevice, on_glass: bool, t: Theme) -> El {
    let id = if dev.system_default {
        String::new()
    } else {
        dev.id.clone()
    };
    let active = dev.active;
    let (badge, glyph) = if active {
        (t.accent, Color::WHITE)
    } else {
        (t.control, t.text2)
    };
    let names = flex_col()
        .gap(1.0)
        .child(kit::label_trunc(
            dev.name.as_str(),
            if active {
                theme::BODY_STRONG
            } else {
                theme::BODY
            },
            t.text,
        ))
        .child_opt(
            dev.system_default
                .then(|| kit::label_trunc(tr!("sound.system_default"), theme::SMALL, t.text3)),
        );
    let label: Cow<'_, str> = if dev.system_default {
        Cow::Owned(tr!("sound.system_default_name", device = dev.name))
    } else {
        Cow::Borrowed(dev.name.as_str())
    };
    let item = row()
        .key(key)
        .w_full()
        .min_h(42.0)
        .px(8.0)
        .py(5.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .role(if on_glass { "menuitemradio" } else { "radio" })
        .label(label.as_ref())
        .checked(active)
        .focusable(true)
        .hover(if on_glass { t.glass.hover } else { t.hover })
        .press(t.press)
        .on_press(move |s: &mut Lyra| s.select_output_device(id.clone()))
        .child(
            el().size(28.0, 28.0)
                .radius(14.0)
                .fill(badge)
                .center()
                .child(ic(kind_icon(dev.kind), 15.0, glyph)),
        )
        .child(names);
    if active {
        item.fill(if on_glass { t.glass.sel } else { t.hover })
    } else {
        item
    }
}

pub fn output_popover(s: &Lyra, t: Theme) -> El {
    let apple_bar = !s.fullscreen && s.playbar_style == PlaybarStyle::MacOs;
    // At the minimum window width the open inspector leaves 288pt between insets.
    let width = if apple_bar { 284.0 } else { 300.0 };
    let mut body = col()
        .key("output-popover-body")
        .w(width)
        .px(6.0)
        .py(8.0)
        .gap(2.0)
        .child_opt(apple_bar.then(|| {
            el().w_full()
                .px(10.0)
                .py(4.0)
                .child(super::player::volume_slider_keyed(
                    s,
                    "out-",
                    Surface::VolumePopover,
                    width - 2.0 * (6.0 + 10.0) - 24.0,
                    t.text2,
                    t.track,
                    t.text,
                    t.dark,
                ))
        }))
        .child(el().w_full().px(10.0).pb(4.0).child(kit::label(
            tr!("sound.output_title"),
            theme::SMALL_STRONG,
            t.text2,
        )));
    match &s.output_devices {
        Load::Ready(devices) if !devices.is_empty() => {
            let mut list = col()
                .key("output-dev-scroll")
                .w_full()
                .max_h(280.0)
                .gap(2.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_edge_fade(12.0);
            for (idx, dev) in devices.iter().enumerate() {
                list = list.child(device_row(format!("out-dev-{idx}"), dev, true, t));
            }
            body = body.child(list);
        }
        Load::Ready(_) => {
            body = body.child(el().px(10.0).py(10.0).child(kit::label(
                tr!("sound.no_outputs"),
                theme::SMALL,
                t.text3,
            )))
        }
        Load::Failed(msg) => {
            body = body.child(el().px(10.0).py(8.0).child(kit::label_wrap(
                msg.as_str(),
                theme::SMALL,
                t.red,
            )))
        }
        Load::Idle | Load::Loading => {
            body = body.child(el().px(10.0).py(10.0).child(kit::label(
                tr!("sound.finding_outputs"),
                theme::SMALL,
                t.text3,
            )))
        }
    }
    let (eq_val, eq_color) = if s.equalizer.enabled {
        (preset_label(s.equalizer.preset), t.accent_text)
    } else {
        (tr!("label.off"), t.text3)
    };
    body = body
        .child_opt(s.output_error.as_deref().map(|err| {
            el().px(10.0)
                .pt(4.0)
                .child(kit::label_wrap(err, theme::SMALL, t.red))
        }))
        .child(kit::padded_divider(8.0, 4.0, t.sep_subtle, t))
        .child_opt(BIT_PERFECT_OUTPUT.then(|| {
            el().w_full().px(10.0).py(4.0).child(bit_perfect_row(
                "out-bit-perfect",
                tr!("sound.bit_perfect_short"),
                s,
                t,
            ))
        }))
        .child(kit::bypassed(
            row()
                .key("out-open-eq")
                .w_full()
                .h(32.0)
                .px(10.0)
                .gap(10.0)
                .center_y()
                .radius(7.0)
                .role("menuitem")
                .label(tr!("sound.equalizer"))
                .focusable(true)
                .hover(t.glass.hover)
                .press(t.press)
                .on_press(|s: &mut Lyra| s.open_equalizer())
                .child(
                    el().size(28.0, 16.0)
                        .center()
                        .child(ic(&icons::SLIDERS, 14.0, t.text2)),
                )
                .child(kit::label(tr!("sound.equalizer_open"), theme::BODY, t.text).grow(1.0))
                .child(kit::label(eq_val, theme::SMALL, eq_color)),
            s.bit_perfect_enabled(),
        ));
    kit::anchored_popover(
        body,
        "output-popover",
        None,
        14.0,
        if apple_bar {
            "bar-output-anchor"
        } else {
            "output-toggle"
        }
        .to_string(),
        Side::Top,
        Align::End,
        10.0,
        Some((0.06, 0.95)),
        t,
        Lyra::close_output_picker,
    )
}

fn preset_label(preset: EqualizerPreset) -> &'static str {
    match preset {
        EqualizerPreset::Flat => tr!("eq.flat"),
        EqualizerPreset::Acoustic => tr!("eq.acoustic"),
        EqualizerPreset::BassBooster => tr!("eq.bass_booster"),
        EqualizerPreset::Classical => tr!("eq.classical"),
        EqualizerPreset::Dance => tr!("eq.dance"),
        EqualizerPreset::Electronic => tr!("eq.electronic"),
        EqualizerPreset::HipHop => tr!("eq.hip_hop"),
        EqualizerPreset::Jazz => tr!("eq.jazz"),
        EqualizerPreset::Pop => tr!("eq.pop"),
        EqualizerPreset::RAndB => tr!("eq.r_and_b"),
        EqualizerPreset::Rock => tr!("eq.rock"),
        EqualizerPreset::SpokenWord => tr!("eq.spoken_word"),
        EqualizerPreset::VocalBooster => tr!("eq.vocal_booster"),
        EqualizerPreset::Custom => tr!("label.custom"),
    }
}

fn quality_tier_label(q: &StreamQuality) -> Cow<'static, str> {
    if q.is_lossless() {
        if q.sample_rate.is_some_and(|r| r > 48_000) {
            Cow::Borrowed(tr!("label.hi_res_lossless"))
        } else {
            Cow::Borrowed(tr!("label.lossless"))
        }
    } else if q.is_atmos() {
        Cow::Borrowed(tr!("label.atmos"))
    } else if q.is_dolby_audio() {
        Cow::Borrowed(tr!("label.dolby_audio"))
    } else if q.codec.eq_ignore_ascii_case("aac") {
        Cow::Borrowed(tr!("sound.high_quality"))
    } else if q.codec.is_empty() {
        Cow::Borrowed(tr!("label.audio_quality_title"))
    } else {
        Cow::Owned(q.codec.to_ascii_uppercase())
    }
}

fn quality_codec_label(q: &StreamQuality) -> Cow<'static, str> {
    if q.is_lossless() {
        Cow::Borrowed(tr!("sound.codec_alac"))
    } else if q.is_atmos() {
        Cow::Borrowed("Dolby Digital Plus JOC")
    } else if q.is_dolby_audio() {
        Cow::Borrowed("Dolby Digital")
    } else if q.codec.eq_ignore_ascii_case("aac") {
        Cow::Borrowed("AAC")
    } else if q.codec.is_empty() {
        Cow::Borrowed(tr!("sound.codec_unknown"))
    } else {
        Cow::Owned(q.codec.to_ascii_uppercase())
    }
}

fn quality_pref_short(pref: QualityPref, atmos: bool, q: &StreamQuality) -> &'static str {
    if atmos && q.is_atmos() {
        return tr!("label.atmos_short");
    }
    if atmos && q.is_dolby_audio() {
        return tr!("label.dolby_audio");
    }
    match pref {
        QualityPref::HiResLossless => tr!("label.hi_res"),
        QualityPref::Lossless => tr!("label.lossless"),
        QualityPref::High => tr!("sound.high"),
    }
}

fn quality_spec_row(key: &str, name: &str, value: impl rune::IntoTextStr, t: Theme) -> El {
    row()
        .key(key)
        .w_full()
        .gap(12.0)
        .center_y()
        .child(kit::label(name, theme::SMALL, t.text3).grow(1.0))
        .child(
            kit::label(value, theme::NUM, t.text)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}

/// Apple Music-style stream quality popover anchored to the ALAC/Atmos/AAC badge.
pub fn quality_popover(s: &Lyra, t: Theme) -> El {
    let Some(q) = s.quality.as_ref() else {
        return el().key("quality-popover-empty");
    };
    let tier = quality_tier_label(q);
    let summary = kit::format_stream_quality(q);
    let (badge_icon, accented) = if q.is_lossless() {
        (&icons::WAVE, true)
    } else if q.is_dolby() {
        (&icons::DOLBY, true)
    } else {
        (&icons::NOTE, false)
    };
    let badge = el()
        .size(32.0, 32.0)
        .radius(8.0)
        .continuous_corners()
        .fill(if accented {
            t.accent.alpha(if t.dark { 0.16 } else { 0.11 })
        } else {
            t.control
        })
        .border(
            t.hair,
            if accented {
                t.accent.alpha(if t.dark { 0.28 } else { 0.20 })
            } else {
                t.sep_subtle
            },
        )
        .center()
        .child(ic(
            badge_icon,
            15.0,
            if accented { t.accent_text } else { t.text2 },
        ));

    let header = row()
        .key("quality-popover-head")
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(10.0)
        .center_y()
        .child(badge)
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label_trunc(tier.as_ref(), theme::BODY_STRONG, t.text))
                .child(kit::label_trunc(summary.as_str(), theme::SMALL, t.text2)),
        );

    let active_output = s
        .output_devices
        .ready()
        .and_then(|devs| devs.iter().find(|d| d.active))
        .map(|d| d.name.as_str());

    let specs =
        col()
            .key("quality-popover-specs")
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(5.0)
            .radius(9.0)
            .continuous_corners()
            .fill(if t.dark {
                Color::WHITE.alpha(0.05)
            } else {
                Color::BLACK.alpha(0.035)
            })
            .border(t.hair, t.sep_subtle)
            .child(quality_spec_row(
                "qp-codec",
                tr!("label.codec"),
                quality_codec_label(q).as_ref(),
                t,
            ))
            .child_opt(q.bit_depth.map(|b| {
                quality_spec_row(
                    "qp-depth",
                    tr!("label.bit_depth"),
                    tr!("info.bits", bits = b),
                    t,
                )
            }))
            .child_opt(q.sample_rate.map(|r| {
                quality_spec_row("qp-rate", tr!("label.sample_rate"), kit::format_khz(r), t)
            }))
            .child_opt(q.bitrate_kbps.map(|k| {
                quality_spec_row("qp-bitrate", tr!("label.bitrate"), format!("{k} kbps"), t)
            }))
            .child_opt(
                kit::channels_label(q)
                    .map(|ch| quality_spec_row("qp-channels", tr!("label.channels"), ch, t)),
            )
            .child_opt(
                active_output
                    .map(|name| quality_spec_row("qp-output", tr!("sound.output_short"), name, t)),
            );

    let pref_val = quality_pref_short(s.pref, s.dolby_atmos, q);
    let body = col()
        .key("quality-popover-body")
        .w(284.0)
        .px(6.0)
        .py(8.0)
        .gap(4.0)
        .child(header)
        .child(el().w_full().px(6.0).py(2.0).child(specs))
        .child(kit::padded_divider(8.0, 4.0, t.sep_subtle, t))
        .child(
            row()
                .key("quality-open-settings")
                .w_full()
                .h(32.0)
                .px(10.0)
                .gap(10.0)
                .center_y()
                .radius(7.0)
                .role("menuitem")
                .label(tr!("sound.quality_settings"))
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover(t.glass.hover)
                .press(t.press)
                .on_press(|s: &mut Lyra| s.open_audio_quality_settings())
                .child(
                    el().size(20.0, 16.0)
                        .center()
                        .child(ic(&icons::SETTINGS, 14.0, t.text2)),
                )
                .child(kit::label(tr!("sound.quality_open"), theme::BODY, t.text).grow(1.0))
                .child(kit::label(pref_val, theme::SMALL, t.text3)),
        );

    let (anchor, side, align, gap) = if s.fullscreen {
        ("fs-quality".to_string(), Side::Top, Align::Center, 8.0)
    } else if s.playbar_style == PlaybarStyle::MacOs {
        (
            "bar-quality-anchor".to_string(),
            Side::Top,
            Align::End,
            10.0,
        )
    } else {
        ("bar-quality".to_string(), Side::Top, Align::Center, 10.0)
    };

    kit::anchored_popover(
        body,
        "quality-popover",
        Some(tr!("label.audio_quality")),
        14.0,
        anchor,
        side,
        align,
        gap,
        Some((0.06, 0.95)),
        t,
        Lyra::close_quality_popover,
    )
}

fn toggle_eq(s: &mut Lyra) {
    s.set_equalizer_enabled(!s.equalizer.enabled);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransitionChoice {
    Gapless,
    Crossfade,
    AutoMix,
}

fn transition_segmented(s: &Lyra, t: Theme) -> El {
    let options = [
        (TransitionChoice::Gapless, "Gapless", tr!("sound.gapless")),
        (
            TransitionChoice::Crossfade,
            "Crossfade",
            tr!("sound.crossfade"),
        ),
        (TransitionChoice::AutoMix, "AutoMix", tr!("sound.automix")),
    ];
    let active = match s.transition_mode {
        TransitionMode::Gapless => TransitionChoice::Gapless,
        TransitionMode::Crossfade { .. } => TransitionChoice::Crossfade,
        TransitionMode::AutoMix => TransitionChoice::AutoMix,
    };
    let (width, seg_h, pad) = (252.0, 32.0, 2.0);
    let each = (width - pad * 2.0) / 3.0;
    let idx = options
        .iter()
        .position(|(c, _, _)| *c == active)
        .unwrap_or(0);
    let mut segs = row().key("transition-mode-segs");
    for (i, (choice, id, lbl)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("transition-mode-{id}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra| {
                    let mode = match choice {
                        TransitionChoice::Gapless => TransitionMode::Gapless,
                        TransitionChoice::Crossfade => {
                            TransitionMode::crossfade(s.crossfade_secs, s.crossfade_preserve_albums)
                        }
                        TransitionChoice::AutoMix => TransitionMode::AutoMix,
                    };
                    s.set_transition_mode(mode);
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
    el().key("transition-mode-segmented")
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key("transition-mode-indicator")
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

fn crossfade_slider(secs: f32, t: Theme) -> El {
    let span = MAX_CROSSFADE_SECS - MIN_CROSSFADE_SECS;
    let clamped = TransitionMode::clamp_crossfade_secs(secs);
    let frac = ((clamped - MIN_CROSSFADE_SECS) / span).clamp(0.0, 1.0);
    let (w, thumb): (f32, f32) = (172.0, 14.0);
    let thumb_x = ((w - thumb) * frac).clamp(0.0, w - thumb);
    let value_lbl = if (clamped.fract()).abs() < 0.05 {
        tr!("sound.seconds", seconds = format!("{:.0}", clamped))
    } else {
        tr!("sound.seconds", seconds = format!("{:.1}", clamped))
    };
    row()
        .key("crossfade-length-row")
        .w_full()
        .flex_wrap()
        .center_y()
        .gap(10.0)
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label(
                    tr!("sound.crossfade_length"),
                    theme::BODY,
                    t.text,
                ))
                .child(kit::label(
                    tr!("sound.crossfade_note"),
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child(
            row()
                .center_y()
                .gap(8.0)
                .child(kit::label("1 s", theme::NUM_TINY, t.text3))
                .child(
                    el().key("crossfade-length-slider")
                        .size(w, 22.0)
                        .center_y()
                        .role("slider")
                        .label(tr!("sound.crossfade_length"))
                        .range_value(
                            f64::from(clamped),
                            f64::from(MIN_CROSSFADE_SECS),
                            f64::from(MAX_CROSSFADE_SECS),
                        )
                        .focusable(true)
                        .on_step(|s: &mut Lyra, delta: i32, _tx: &mut Tx| {
                            let next =
                                ((s.crossfade_secs + delta as f32 * 0.5) * 2.0).round() / 2.0;
                            s.set_crossfade_secs(next);
                        })
                        .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut Tx| {
                            s.set_crossfade_secs(if max {
                                MAX_CROSSFADE_SECS
                            } else {
                                MIN_CROSSFADE_SECS
                            });
                        })
                        .on_drag(move |s: &mut Lyra, d: &mut Drag, _tx: &mut Tx| {
                            let f = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
                            let raw = MIN_CROSSFADE_SECS + f * span;
                            let snapped = (raw * 2.0).round() / 2.0;
                            if d.phase == Phase::Up {
                                s.set_crossfade_secs(snapped);
                            } else {
                                s.set_crossfade_secs_preview(snapped);
                            }
                        })
                        .child(
                            el().size(w, 4.0)
                                .radius(2.0)
                                .fill(t.track)
                                .a11y_hidden()
                                .child(el().size(w * frac, 4.0).radius(2.0).fill(t.accent)),
                        )
                        .child(
                            el().absolute(thumb_x, (22.0 - thumb) / 2.0)
                                .size(thumb, thumb)
                                .radius(thumb / 2.0)
                                .fill(if t.dark {
                                    Color::srgb(0xE5E5EA)
                                } else {
                                    Color::WHITE
                                })
                                .border(0.75, Color::BLACK.alpha(if t.dark { 0.25 } else { 0.20 }))
                                .shadow(1.0, 2.5, Color::BLACK.alpha(0.24))
                                .a11y_hidden(),
                        ),
                )
                .child(kit::label("12 s", theme::NUM_TINY, t.text3))
                .child(
                    el().w(38.0)
                        .items_end()
                        .child(kit::label(value_lbl, theme::NUM, t.text2)),
                ),
        )
}

fn transitions_section(s: &Lyra, t: Theme) -> El {
    let is_automix = matches!(s.transition_mode, TransitionMode::AutoMix);
    let subtitle = match s.transition_mode {
        TransitionMode::Gapless => tr!("sound.gapless_note"),
        TransitionMode::Crossfade { .. } => {
            tr!("sound.crossfade_blend_rates")
        }
        TransitionMode::AutoMix => tr!("sound.automix_blend"),
    };
    let title_el = if is_automix {
        row()
            .gap(6.0)
            .center_y()
            .flex_wrap()
            .child(kit::label(tr!("sound.transitions"), theme::BODY, t.text))
            .child(kit::beta_badge("automix-beta", t))
    } else {
        kit::label(tr!("sound.transitions"), theme::BODY, t.text)
    };
    let mut section = col()
        .key("settings-transitions")
        .w_full()
        .gap(10.0)
        .motion(theme::SNAP)
        .child(
            row()
                .key("transitions-head")
                .w_full()
                .flex_wrap()
                .center_y()
                .gap(12.0)
                .child(flex_col().gap(2.0).child(title_el).child(kit::label_wrap(
                    subtitle,
                    theme::SMALL,
                    t.text3,
                )))
                .child(transition_segmented(s, t)),
        );
    let (fade_in, _) = theme::quick_fade();
    let mode_body = match s.transition_mode {
        TransitionMode::Gapless => None,
        TransitionMode::Crossfade {
            secs,
            preserve_albums,
        } => Some(
            col()
                .key("settings-crossfade-details")
                .w_full()
                .gap(10.0)
                .transition(Transition::asymmetric(
                    Transition::opacity(),
                    Transition::none(),
                ))
                .transition_motion(theme::POPOVER_IN, Anim::INSTANT)
                .transition_opacity_motion(fade_in, Anim::INSTANT)
                .child(crossfade_slider(secs, t))
                .child(kit::divider_subtle(t))
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(12.0)
                        .child(
                            flex_col()
                                .gap(1.0)
                                .child(kit::label(tr!("sound.albums_gapless"), theme::BODY, t.text))
                                .child(kit::label_wrap(
                                    tr!("sound.albums_gapless_note"),
                                    theme::SMALL,
                                    t.text3,
                                )),
                        )
                        .child(
                            switch(
                                "transition-preserve-albums",
                                tr!("sound.albums_gapless"),
                                preserve_albums,
                                t,
                            )
                            .on_press(|s: &mut Lyra| s.toggle_crossfade_preserve_albums()),
                        ),
                ),
        ),
        TransitionMode::AutoMix => Some(
            el().key("settings-automix-note")
                .w_full()
                .transition(Transition::asymmetric(
                    Transition::opacity(),
                    Transition::none(),
                ))
                .transition_motion(theme::POPOVER_IN, Anim::INSTANT)
                .transition_opacity_motion(fade_in, Anim::INSTANT)
                .child(kit::label_wrap(
                    tr!("sound.automix_note"),
                    theme::SMALL,
                    t.text3,
                )),
        ),
    };
    if let Some(body) = mode_body {
        section = section.child(detail_reveal(
            el().key("settings-transition-details")
                .w_full()
                .px(14.0)
                .py(12.0)
                .radius(10.0)
                .fill(t.surface_alt)
                .border(1.0, t.sep_subtle)
                .motion(theme::SNAP)
                .child(body),
        ));
    }
    section
}

fn loudness_target_segmented(target_lufs: f32, t: Theme) -> El {
    const OPTIONS: [(f32, &str, &str); 3] = [
        (-18.0, "-18 LUFS", "loudness-target-18"),
        (-16.0, "-16 LUFS", "loudness-target-16"),
        (-14.0, "-14 LUFS", "loudness-target-14"),
    ];
    let idx = OPTIONS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.0 - target_lufs)
                .abs()
                .total_cmp(&(b.0 - target_lufs).abs())
        })
        .map_or(1, |(i, _)| i);
    let (width, seg_h, pad) = (252.0, 32.0, 2.0);
    let each = (width - pad * 2.0) / 3.0;
    let mut segs = row().key("loudness-target-segs");
    for (i, (lufs, lbl, key)) in OPTIONS.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(key)
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .on_step(|s: &mut Lyra, delta: i32, _tx: &mut Tx| {
                    let presets = [-18.0_f32, -16.0, -14.0];
                    let cur = presets
                        .iter()
                        .enumerate()
                        .min_by(|(_, a), (_, b)| {
                            (**a - s.loudness_norm.target_lufs)
                                .abs()
                                .total_cmp(&(**b - s.loudness_norm.target_lufs).abs())
                        })
                        .map_or(1, |(p, _)| p) as i32;
                    let next = (cur + delta.signum()).clamp(0, 2) as usize;
                    s.set_loudness_target_lufs(presets[next]);
                })
                .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut Tx| {
                    s.set_loudness_target_lufs(if max { -14.0 } else { -18.0 });
                })
                .on_press(move |s: &mut Lyra| s.set_loudness_target_lufs(lufs))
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
    el().key("loudness-target-segmented")
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key("loudness-target-indicator")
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

fn loudness_section(s: &Lyra, t: Theme) -> El {
    let ln = s.loudness_norm;
    let sub: Cow<'_, str> = if ln.enabled {
        Cow::Owned(tr!(
            "sound.check_on",
            lufs = format!("{:.0}", ln.target_lufs)
        ))
    } else {
        Cow::Borrowed(tr!("sound.check_note"))
    };
    let mut section = col()
        .key("settings-loudness")
        .w_full()
        .gap(10.0)
        .motion(theme::SNAP)
        .child(
            row()
                .key("loudness-head")
                .w_full()
                .center_y()
                .gap(12.0)
                .child(
                    flex_col()
                        .gap(2.0)
                        .child(kit::label(tr!("sound.check"), theme::BODY, t.text))
                        .child(kit::label_wrap(
                            sub.as_ref(),
                            theme::SMALL,
                            if ln.enabled { t.accent_text } else { t.text3 },
                        )),
                )
                .child(
                    switch(
                        "settings-loudness-switch",
                        tr!("sound.check"),
                        ln.enabled,
                        t,
                    )
                    .on_press(Lyra::toggle_loudness_norm),
                ),
        );
    if ln.enabled {
        let preset_note = if (ln.target_lufs - (-14.0)).abs() < 0.5 {
            tr!("sound.loudness_streaming")
        } else if (ln.target_lufs - (-18.0)).abs() < 0.5 {
            tr!("sound.loudness_quiet")
        } else {
            tr!("sound.loudness_apple")
        };
        section = section.child(detail_reveal(
            col()
                .key("settings-loudness-details")
                .w_full()
                .px(14.0)
                .py(12.0)
                .gap(10.0)
                .radius(10.0)
                .fill(t.surface_alt)
                .border(1.0, t.sep_subtle)
                .child(
                    row()
                        .w_full()
                        .flex_wrap()
                        .center_y()
                        .gap(10.0)
                        .child(
                            flex_col()
                                .gap(1.0)
                                .child(kit::label(tr!("sound.loudness"), theme::BODY, t.text))
                                .child(kit::label(
                                    tr!("sound.loudness_range"),
                                    theme::SMALL,
                                    t.text3,
                                )),
                        )
                        .child(loudness_target_segmented(ln.target_lufs, t)),
                )
                .child(kit::label_wrap(preset_note, theme::SMALL, t.text3)),
        ));
    }
    section
}

fn sing_along_slider(s: &Lyra, t: Theme) -> El {
    row()
        .key("sing-along-level-row")
        .w_full()
        .flex_wrap()
        .center_y()
        .gap(10.0)
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label(tr!("sound.vocal_level"), theme::BODY, t.text))
                .child(kit::label(
                    tr!("sound.vocal_level_note"),
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child(
            row()
                .center_y()
                .gap(8.0)
                .child(kit::label("0%", theme::NUM_TINY, t.text3))
                .child(vocals_track("settings-sing-along-slider", s, t))
                .child(kit::label("100%", theme::NUM_TINY, t.text3))
                .child(vocals_percent(s, t)),
        )
}

fn sing_along_section(s: &Lyra, t: Theme) -> El {
    let sa = s.sing_along;
    let bypassed = sa.enabled && s.status.sing_along_bypassed;
    let sub = if bypassed {
        tr!("sound.sing_bypassed_on")
    } else if sa.enabled {
        tr!("label.on")
    } else {
        tr!("sound.sing_note")
    };
    let sub_color = if bypassed {
        t.amber
    } else if sa.enabled {
        t.accent_text
    } else {
        t.text3
    };
    let mut section = col()
        .key("settings-sing-along")
        .w_full()
        .gap(10.0)
        .motion(theme::SNAP)
        .child(
            row()
                .key("sing-along-head")
                .w_full()
                .center_y()
                .gap(12.0)
                .child(
                    flex_col()
                        .gap(2.0)
                        .child(
                            row()
                                .gap(6.0)
                                .center_y()
                                .flex_wrap()
                                .child(kit::label(tr!("sound.sing_along"), theme::BODY, t.text))
                                .child(kit::beta_badge("sing-along-beta", t)),
                        )
                        .child(kit::label_wrap(sub, theme::SMALL, sub_color)),
                )
                .child(
                    switch(
                        "settings-sing-along-switch",
                        tr!("sound.sing_along"),
                        sa.enabled,
                        t,
                    )
                    .on_press(Lyra::toggle_sing_along),
                ),
        );
    if sa.enabled {
        section = section.child(detail_reveal(
            col()
                .key("settings-sing-along-details")
                .w_full()
                .px(14.0)
                .py(12.0)
                .gap(10.0)
                .radius(10.0)
                .fill(t.surface_alt)
                .border(1.0, t.sep_subtle)
                .child(sing_along_slider(s, t))
                .child_opt(bypassed.then(|| {
                    kit::label_wrap(tr!("sound.sing_bypassed"), theme::SMALL_STRONG, t.amber)
                        .key("settings-sing-along-bypassed")
                }))
                .child(kit::label_wrap(
                    tr!("sound.sing_note_long"),
                    theme::SMALL,
                    t.text3,
                )),
        ));
    }
    section
}

fn bit_perfect_row(key: &str, note: &str, s: &Lyra, t: Theme) -> El {
    row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            flex_col()
                .gap(2.0)
                .child(kit::label(tr!("sound.bit_perfect"), theme::BODY, t.text))
                .child(kit::label_wrap(note, theme::SMALL, t.text3)),
        )
        .child(
            switch(key, tr!("sound.bit_perfect"), s.bit_perfect, t)
                .description(note)
                .on_press(Lyra::toggle_bit_perfect),
        )
}

pub fn playback_card(s: &Lyra, t: Theme) -> El {
    let mut out_col =
        col()
            .w_full()
            .gap(6.0)
            .child(kit::label(tr!("sound.output"), theme::BODY, t.text));
    if let Load::Failed(msg) = &s.output_devices {
        out_col = out_col.child(kit::label_wrap(msg.as_str(), theme::SMALL, t.red));
    }
    if let Some(devices) = s.output_devices.ready()
        && !devices.is_empty()
    {
        let mut list = col()
            .key("settings-output-list")
            .w_full()
            .padding(6.0)
            .gap(2.0)
            .radius(10.0)
            .fill(t.surface_alt)
            .border(1.0, t.sep_subtle)
            .role("radiogroup")
            .label(tr!("sound.output_device"));
        for (i, dev) in devices.iter().enumerate() {
            list = list.child(device_row(format!("settings-out-{i}"), dev, false, t));
        }
        out_col = out_col.child(list);
    }
    let eq_sub: Cow<'_, str> = if s.equalizer.enabled {
        Cow::Owned(tr!(
            "sound.eq_on",
            preset = preset_label(s.equalizer.preset)
        ))
    } else {
        Cow::Borrowed(tr!("sound.eq_off"))
    };
    let card = settings_card("playback", t)
        .motion(theme::SNAP)
        .child(card_head(
            tr!("sound.playback"),
            tr!("sound.playback_note"),
            t,
        ))
        .child(out_col)
        .child(kit::divider_subtle(t));
    let card = if BIT_PERFECT_OUTPUT {
        card.child(bit_perfect_row(
            "bit-perfect",
            tr!("sound.bit_perfect_note"),
            s,
            t,
        ))
        .child(kit::divider_subtle(t))
    } else {
        card
    };
    let exact = s.bit_perfect_enabled();
    let card = card
        .child(kit::bypassed(transitions_section(s, t), exact))
        .child(kit::divider_subtle(t))
        .child(kit::bypassed(loudness_section(s, t), exact))
        .child(kit::divider_subtle(t))
        .child(kit::bypassed(sing_along_section(s, t), exact))
        .child(kit::divider_subtle(t))
        .child(kit::bypassed(
            row()
                .w_full()
                .center_y()
                .gap(12.0)
                .child(
                    flex_col()
                        .gap(2.0)
                        .child(kit::label(tr!("sound.equalizer"), theme::BODY, t.text))
                        .child(kit::label(
                            eq_sub.as_ref(),
                            theme::SMALL,
                            if s.equalizer.enabled {
                                t.accent_text
                            } else {
                                t.text3
                            },
                        )),
                )
                .child(
                    secondary_btn(
                        "settings-eq-open",
                        Some(&icons::SLIDERS),
                        tr!("sound.equalizer_open"),
                        t,
                    )
                    .h(32.0)
                    .px(13.0)
                    .radius(8.0)
                    .on_press(|s: &mut Lyra| s.open_equalizer()),
                )
                .child(
                    switch(
                        "settings-eq-switch",
                        tr!("sound.equalizer"),
                        s.equalizer.enabled,
                        t,
                    )
                    .on_press(toggle_eq),
                ),
            exact,
        ));
    if s.be.mock {
        card
    } else {
        card.child(kit::divider_subtle(t))
            .child(super::downloads::cache_settings(s, t))
    }
}

pub fn equalizer_sheet(s: &Lyra, win_w: f32, win_h: f32, t: Theme) -> El {
    let sheet_w = (win_w - 48.0).clamp(320.0, 628.0);
    let eq = &s.equalizer;
    let header = row()
        .key("eq-header")
        .w_full()
        .center_y()
        .gap(10.0)
        .child(ic(&icons::SLIDERS, 16.0, t.accent_text))
        .child(kit::label(tr!("sound.equalizer"), theme::H3, t.text).grow(1.0))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(kit::label(
                    if eq.enabled {
                        tr!("label.on")
                    } else {
                        tr!("label.off")
                    },
                    theme::SMALL_STRONG,
                    if eq.enabled { t.text } else { t.text3 },
                ))
                .child(
                    switch("eq-switch", tr!("sound.eq_enable"), eq.enabled, t).on_press(toggle_eq),
                ),
        )
        .child(
            icon_btn(
                "eq-close",
                &icons::CLOSE,
                13.5,
                t.text2,
                tr!("action.close"),
                t,
            )
            .on_press(|s: &mut Lyra| s.close_equalizer()),
        );
    let preset_btn = row()
        .key("eq-preset-btn")
        .h(32.0)
        .w(196.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(1.0, t.sep)
        .role("button")
        .label(tr!("sound.eq_preset"))
        .focusable(true)
        .hover(t.hover)
        .press(t.press)
        .on_press(|s: &mut Lyra| s.eq_preset_menu_open = !s.eq_preset_menu_open)
        .child(
            kit::label(preset_label(eq.preset), theme::BODY_STRONG, t.text)
                .grow(1.0)
                .truncate(),
        )
        .child(ic(&icons::CHEVRON_DOWN, 12.0, t.text2));
    let preset_row = row()
        .key("eq-preset-row")
        .w_full()
        .h(32.0)
        .center_y()
        .gap(10.0)
        .child(kit::label(
            tr!("sound.preset"),
            theme::SMALL_STRONG,
            t.text2,
        ))
        .child(preset_btn)
        .child(el().grow(1.0))
        .child(
            secondary_btn("eq-reset", None, tr!("action.reset"), t)
                .h(32.0)
                .px(14.0)
                .radius(8.0)
                .on_press(|s: &mut Lyra| s.reset_equalizer()),
        );
    let track_h = (win_h - 346.0).clamp(100.0, 156.0);
    let mid_y = track_h / 2.0;
    let fader_w = ((sheet_w - 44.0 - 28.0 - 44.0 - 12.0 - 24.0) / 11.0).clamp(24.0, 40.0);
    let zero_line_c = if t.dark {
        Color::WHITE.alpha(0.15)
    } else {
        Color::BLACK.alpha(0.16)
    };
    let scale_col = col()
        .key("eq-scale")
        .w(42.0)
        .h(track_h)
        .pr(4.0)
        .items_end()
        .child(kit::label("+12 dB", theme::NUM_TINY, t.text3))
        .child(el().grow(1.0))
        .child(kit::label("0 dB", theme::NUM_TINY, t.text2))
        .child(el().grow(1.0))
        .child(kit::label(tr!("sound.eq_min"), theme::NUM_TINY, t.text3));
    let eq_dragging = s.eq_drag.is_some();
    let mut faders = row()
        .key("eq-fader-row")
        .w_full()
        .gap(2.0)
        .items_start()
        .child(eq_fader(
            "eq-preamp",
            tr!("sound.preamp_short"),
            EqTarget::Preamp,
            s.equalizer_preamp_db(),
            eq.enabled,
            eq_dragging,
            track_h,
            fader_w,
            t,
        ))
        .child(
            el().w(12.0)
                .h(track_h)
                .center()
                .child(kit::v_sep(track_h - 14.0, t.sep, t)),
        );
    for (i, lbl) in EQ_BAND_LABELS.iter().enumerate() {
        faders = faders.child(eq_fader(
            &format!("eq-band-{i}"),
            lbl,
            EqTarget::Band(i),
            eq.bands[i],
            eq.enabled,
            eq_dragging,
            track_h,
            fader_w,
            t,
        ));
    }
    let fader_stage = el()
        .key("eq-fader-stage")
        .grow(1.0)
        .min_w(0.0)
        .child(
            el().key("eq-max-line")
                .pin(Some(6.0), Some(7.0), Some(6.0), None)
                .h(t.hair)
                .fill(t.sep_subtle)
                .a11y_hidden(),
        )
        .child(
            el().key("eq-zero-line")
                .pin(Some(2.0), Some(mid_y - 0.5), Some(4.0), None)
                .h(1.0)
                .fill(zero_line_c)
                .a11y_hidden(),
        )
        .child(
            el().key("eq-min-line")
                .pin(Some(6.0), Some(track_h - 7.0), Some(6.0), None)
                .h(t.hair)
                .fill(t.sep_subtle)
                .a11y_hidden(),
        )
        .child(faders);
    let sliders = row()
        .key("eq-sliders")
        .w_full()
        .gap(2.0)
        .items_start()
        .child(col().w(42.0).gap(6.0).child(scale_col).child(el().h(28.0)))
        .child(fader_stage);
    let auto_preamp_row = row()
        .key("eq-auto-preamp-row")
        .w_full()
        .center_y()
        .gap(12.0)
        .child(
            flex_col()
                .gap(2.0)
                .child(kit::label(tr!("sound.preamp_auto"), theme::BODY, t.text))
                .child(kit::label_wrap(
                    tr!("sound.preamp_auto_note"),
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child(
            switch(
                "eq-auto-preamp",
                tr!("sound.preamp_auto"),
                eq.auto_preamp,
                t,
            )
            .on_press(|s: &mut Lyra| s.set_equalizer_auto_preamp(!s.equalizer.auto_preamp)),
        );
    let inner = col()
        .key("eq-sheet-inner")
        .w(sheet_w)
        .padding(22.0)
        .gap(16.0)
        .child(header)
        .child(kit::divider_subtle(t))
        .child(preset_row)
        .child(
            el().key("eq-deck")
                .w_full()
                .px(14.0)
                .py(16.0)
                .radius(12.0)
                .fill(t.surface_alt)
                .border(1.0, t.sep)
                .opacity(if eq.enabled { 1.0 } else { 0.62 })
                .child(
                    col().w_full().gap(6.0).child(sliders).child(
                        kit::label_wrap(tr!("sound.eq_ranges"), theme::NUM_TINY, t.text3)
                            .key("eq-range-legend"),
                    ),
                ),
        )
        .child(auto_preamp_row);
    kit::modal_sheet(
        inner,
        "eq-overlay",
        "eq-scrim",
        "eq-sheet",
        tr!("sound.equalizer"),
        win_h,
        t,
        |s| {
            if s.eq_preset_menu_open {
                s.eq_preset_menu_open = false
            } else {
                s.close_equalizer()
            }
        },
    )
    .child_opt(s.eq_preset_menu_open.then(|| eq_preset_popover(s, t)))
}

fn eq_preset_popover(s: &Lyra, t: Theme) -> El {
    let mut list = col().key("eq-preset-list").w(204.0).padding(5.0).gap(1.0);
    for preset in EqualizerPreset::ALL {
        let on = s.equalizer.preset == preset;
        let r = row()
            .key(format!("eq-p-{preset:?}"))
            .w_full()
            .h(26.0)
            .px(8.0)
            .gap(6.0)
            .center_y()
            .radius(6.0)
            .role("menuitemradio")
            .label(preset_label(preset))
            .checked(on)
            .focusable(true)
            .hover(t.glass.hover)
            .press(t.press)
            .on_press(move |s: &mut Lyra| s.select_equalizer_preset(preset))
            .child(el().size(13.0, 13.0).center().child(if on {
                ic(&icons::CHECK, 12.0, t.accent_text)
            } else {
                el().size(12.0, 12.0)
            }))
            .child(kit::label(
                preset_label(preset),
                if on {
                    theme::SMALL_STRONG
                } else {
                    theme::SMALL
                },
                if on { t.text } else { t.text2 },
            ));
        list = list.child(if on { r.fill(t.glass.sel) } else { r });
    }
    kit::anchored_popover(
        list,
        "eq-preset-menu",
        None,
        10.0,
        "eq-preset-btn".to_string(),
        Side::Bottom,
        Align::Start,
        4.0,
        Some((0.08, 0.97)),
        t,
        |s| s.eq_preset_menu_open = false,
    )
}

#[derive(Clone, Copy)]
enum EqTarget {
    Preamp,
    Band(usize),
}

impl EqTarget {
    fn min_db(self) -> f32 {
        match self {
            Self::Preamp => lyra_core::EQ_PREAMP_MIN_DB,
            Self::Band(_) => -12.0,
        }
    }

    // Both faders align at 0 dB; the preamp has extra room below zero.
    fn position(self, db: f32) -> f32 {
        let db = db.clamp(self.min_db(), 12.0);
        if db >= 0.0 {
            0.5 * (1.0 - db / 12.0)
        } else {
            0.5 * (1.0 + db / self.min_db())
        }
    }

    fn db_at(self, fraction: f32) -> f32 {
        let fraction = fraction.clamp(0.0, 1.0);
        if fraction <= 0.5 {
            12.0 * (1.0 - 2.0 * fraction)
        } else {
            self.min_db() * (2.0 * fraction - 1.0)
        }
    }

    fn get(self, s: &Lyra) -> f32 {
        match self {
            Self::Preamp => s.equalizer_preamp_db(),
            Self::Band(i) => s.equalizer.bands[i],
        }
    }

    fn apply(self, s: &mut Lyra, db: f32, commit: bool) {
        match self {
            Self::Preamp => s.set_equalizer_preamp_preview(db),
            Self::Band(i) => s.set_equalizer_band_preview(i, db),
        }
        if commit {
            s.equalizer.enabled = true;
            s.commit_equalizer();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eq_fader(
    key: &str,
    lbl: &str,
    target: EqTarget,
    db: f32,
    enabled: bool,
    dragging: bool,
    track_h: f32,
    col_w: f32,
    t: Theme,
) -> El {
    let min_db = target.min_db();
    let clamped = db.clamp(min_db, 12.0);
    let thumb = 14.0;
    let thumb_y = target.position(clamped) * (track_h - thumb);
    let mid_y = track_h / 2.0;
    let knob_c = thumb_y + thumb / 2.0;
    let track_x = (col_w - 4.0) / 2.0;
    // Glide faders on preset/reset/keyboard changes, while keeping pointer drags 1:1.
    let fader_motion = if dragging { Spring::NONE } else { theme::SNAP };
    let fill_color = if enabled { t.accent } else { t.text3 };
    let a11y_label = match target {
        EqTarget::Preamp => Cow::Borrowed(tr!("sound.preamp")),
        EqTarget::Band(_) => Cow::Owned(tr!("sound.band", frequency = lbl)),
    };
    let slider = el()
        .key(key)
        .size(col_w, track_h)
        .role("slider")
        .label(a11y_label.as_ref())
        .range_value(f64::from(clamped), f64::from(min_db), 12.0)
        .focusable(true)
        .on_step(move |s: &mut Lyra, delta: i32, _tx: &mut Tx| {
            let next = target.get(s) + delta as f32 * 0.5;
            target.apply(s, next, true);
        })
        .on_step_limit(move |s: &mut Lyra, max: bool, _tx: &mut Tx| {
            target.apply(s, if max { 12.0 } else { min_db }, true);
        })
        .on_drag(move |s: &mut Lyra, d: &mut Drag, tx: &mut Tx| {
            let travel = (d.h - thumb).max(1.0);
            let current_cy = target.position(target.get(s)) * travel + thumb / 2.0;
            let (offset, start_y, mut moved) = if d.phase == Phase::Down {
                let delta = d.y - current_cy;
                if delta.abs() <= thumb / 2.0 {
                    (delta, d.y, false)
                } else {
                    (0.0, d.y, true)
                }
            } else {
                s.eq_drag.unwrap_or((0.0, d.y, true))
            };
            moved |= (d.y - start_y).abs() >= 1.0;
            s.eq_drag = (d.phase != Phase::Up).then_some((offset, start_y, moved));
            if !moved {
                return;
            }
            tx.instant();
            let fraction = ((d.y - offset - thumb / 2.0) / travel).clamp(0.0, 1.0);
            target.apply(s, target.db_at(fraction), d.phase == Phase::Up);
        })
        .child(
            el().key("track")
                .absolute(track_x, 0.0)
                .size(4.0, track_h)
                .radius(2.0)
                .fill(t.track)
                .a11y_hidden(),
        )
        // Two zero-anchored clipped halves keep the fill glued to the thumb even when crossing 0 dB.
        .child(
            el().key("fill-pos-clip")
                .absolute(track_x, 0.0)
                .size(4.0, mid_y)
                .clip_rounded(2.0)
                .a11y_hidden()
                .child(
                    el().key("fill-pos")
                        .absolute(0.0, knob_c)
                        .size(4.0, mid_y)
                        .fill(fill_color)
                        .motion(fader_motion),
                ),
        )
        .child(
            el().key("fill-neg-clip")
                .absolute(track_x, mid_y)
                .size(4.0, mid_y)
                .clip_rounded(2.0)
                .a11y_hidden()
                .child(
                    el().key("fill-neg")
                        .absolute(0.0, knob_c - track_h)
                        .size(4.0, mid_y)
                        .fill(fill_color)
                        .motion(fader_motion),
                ),
        )
        .child(
            el().key("thumb")
                .absolute((col_w - thumb) / 2.0, thumb_y)
                .size(thumb, thumb)
                .radius(thumb / 2.0)
                .fill(if t.dark {
                    Color::srgb(0xF5F5F7)
                } else {
                    Color::WHITE
                })
                .border(1.0, Color::BLACK.alpha(if t.dark { 0.34 } else { 0.20 }))
                .shadow(
                    1.5,
                    4.0,
                    Color::BLACK.alpha(if t.dark { 0.38 } else { 0.22 }),
                )
                .motion(fader_motion)
                .a11y_hidden(),
        );
    // Show the exact applied gain, including tenths inherited from automatic mode.
    let non_zero = db.abs() >= 0.05;
    let db_str: Cow<'static, str> = if !non_zero {
        Cow::Borrowed("0")
    } else if db > 0.0 {
        Cow::Owned(format!("+{db:.1}"))
    } else {
        Cow::Owned(format!("{db:.1}"))
    };
    col()
        .grow(1.0)
        .items_center()
        .gap(5.0)
        .child(slider)
        .child(kit::label(lbl, theme::NUM_TINY, t.text2))
        .child(kit::label(
            db_str.as_ref(),
            theme::NUM_TINY,
            if enabled && non_zero {
                t.text2
            } else {
                t.text3
            },
        ))
}

#[cfg(test)]
mod tests {
    use super::EqTarget;
    use std::sync::Arc;

    use lyra_core::mock::MockPlayback;
    use rune::{Env, Runtime};

    use crate::app::{Lyra, Page, Saved};
    use crate::backend::Backend;

    #[test]
    fn bit_perfect_switches_in_the_output_list_and_locks_what_it_leaves_out() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.play_album("album-0", crate::queue::Start::Play);
        app.go(Page::Settings);
        app.toggle_output_picker();
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2400.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        assert!(
            rt.accessibility_tree().nodes.iter().any(|(_, node)| {
                node.label() == Some(tr!("sound.bit_perfect"))
                    && node.description() == Some(tr!("sound.bit_perfect_short"))
            }),
            "output picker bit-perfect switch exposes its full-volume warning"
        );

        rt.click("out-bit-perfect");
        rt.frame(0.3);
        assert!(rt.state.bit_perfect_enabled());
        assert!(rt.state.is_playing());
        assert!(rt.state.output_picker_open);
        // The equalizer does nothing now.
        rt.click("out-open-eq");
        rt.frame(0.2);
        assert!(!rt.state.eq_open);
        rt.update(|s, _| s.close_output_picker());
        rt.frame(0.5);

        assert!(
            rt.accessibility_tree().nodes.iter().any(|(_, node)| {
                node.label() == Some(tr!("sound.bit_perfect"))
                    && node.description() == Some(tr!("sound.bit_perfect_note"))
            }),
            "settings bit-perfect switch exposes its full-volume warning"
        );

        let locked = [
            "settings-loudness-switch",
            "settings-sing-along-switch",
            "settings-eq-switch",
            "dolby-atmos-switch",
        ];
        let on = |s: &Lyra| {
            [
                s.loudness_norm.enabled,
                s.sing_along.enabled,
                s.equalizer.enabled,
                s.dolby_atmos,
            ]
        };
        let before = on(&rt.state);
        for key in locked {
            rt.click(key);
            rt.frame(0.2);
        }
        assert_eq!(on(&rt.state), before);

        // Off again, they work.
        rt.click("bit-perfect");
        rt.frame(0.3);
        assert!(!rt.state.bit_perfect_enabled());
        for key in locked {
            rt.click(key);
            rt.frame(0.2);
        }
        assert_eq!(on(&rt.state), before.map(|on| !on));
    }

    #[test]
    fn playback_card_toggles_sound_check_and_sing_along_controls() {
        let mock_pb = Arc::new(MockPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(mock_pb.clone()), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);

        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2400.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        // Initially disabled: switches exist, detail drawers stay collapsed.
        assert!(rt.find("settings-loudness-switch").is_some());
        assert!(rt.find("settings-loudness-details").is_none());
        assert!(rt.find("settings-sing-along-switch").is_some());
        assert!(rt.find("settings-sing-along-details").is_none());

        // Enable Sound Check -> target loudness segments appear and forward to backend.
        rt.click("settings-loudness-switch");
        rt.frame(0.2);
        assert!(rt.state.loudness_norm.enabled);
        assert!(mock_pb.loudness_norm().enabled);
        assert!(rt.find("loudness-target-16").is_some());
        assert!(rt.find("loudness-target-14").is_some());
        assert!(rt.find("loudness-target-18").is_some());

        rt.click("loudness-target-14");
        rt.frame(0.2);
        assert_eq!(rt.state.loudness_norm.target_lufs, -14.0);
        assert_eq!(mock_pb.loudness_norm().target_lufs, -14.0);

        rt.click("loudness-target-18");
        rt.frame(0.2);
        assert_eq!(rt.state.loudness_norm.target_lufs, -18.0);
        assert_eq!(mock_pb.loudness_norm().target_lufs, -18.0);

        // Enable Sing-Along -> Vocal level slider appears and forwards to backend.
        rt.click("settings-sing-along-switch");
        rt.frame(0.2);
        assert!(rt.state.sing_along.enabled);
        assert!(mock_pb.sing_along().enabled);
        assert!(rt.find("settings-sing-along-slider").is_some());

        rt.click("settings-sing-along-switch");
        rt.frame(0.2);
        assert!(!rt.state.sing_along.enabled);
        assert!(!mock_pb.sing_along().enabled);
        assert!(rt.find("settings-sing-along-slider").is_none());
    }

    #[test]
    fn clicking_bar_quality_badge_opens_stream_popover_and_navigates_to_settings() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.load_album("album-0");
        app.play_album("album-0", crate::queue::Start::Track(1));
        app.quality = Some(lyra_core::StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(192_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        });

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.3);

        assert!(rt.find("bar-quality").is_some());
        assert!(rt.find("quality-popover").is_none());

        rt.click("bar-quality");
        rt.frame(0.2);
        assert!(rt.state.quality_popover_open);
        assert!(rt.find("quality-popover").is_some());
        assert!(rt.find("qp-codec").is_some());
        assert!(rt.find("qp-depth").is_some());
        assert!(rt.find("qp-rate").is_some());
        assert!(rt.find("qp-channels").is_some());
        assert!(rt.find("quality-open-settings").is_some());

        // Clicking Audio Quality… closes the popover and opens Settings.
        rt.click("quality-open-settings");
        rt.frame(0.2);
        assert!(!rt.state.quality_popover_open);
        assert!(rt.find("quality-popover").is_none());
        assert_eq!(rt.state.page, Page::Settings);
    }

    #[test]
    fn eq_preamp_label_keyboard_sliders_automix_beta_and_sing_along_bypass() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        app.set_transition_mode(lyra_core::TransitionMode::AutoMix);
        app.sing_along.enabled = true;
        app.status.sing_along_bypassed = true;
        app.open_equalizer();

        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2400.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.2);

        // Preamp has accessible label "Preamp" (never "Pre Hz") and responds to keyboard stepping.
        let preamp = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("eq-preamp"))
            .expect("eq-preamp");
        assert_eq!(preamp.label.as_deref(), Some("Preamp"));
        assert!(rt.find("eq-range-legend").is_some());

        rt.update(|s, tx| {
            tx.focus("eq-preamp", true);
            let _ = s;
        });
        rt.frame(0.05);
        rt.key(rune::KeyEvent {
            key: rune::Key::Right,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!((rt.state.equalizer.preamp_db() - 0.5).abs() < 1e-4);
        rt.key(rune::KeyEvent {
            key: rune::Key::End,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!((rt.state.equalizer.preamp_db() - 12.0).abs() < 1e-4);
        rt.key(rune::KeyEvent {
            key: rune::Key::Home,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!((rt.state.equalizer.preamp_db() - lyra_core::EQ_PREAMP_MIN_DB).abs() < 1e-4);

        // The automatic preamp follows the curve. Off again keeps its level, and so does moving
        // the slider, which takes over from it.
        rt.update(|s, _| s.select_equalizer_preset(lyra_core::EqualizerPreset::Dance));
        rt.frame(0.1);
        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(rt.state.equalizer.auto_preamp);
        let automatic = rt.state.equalizer.preamp_db();
        assert!(automatic < -7.0);
        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(!rt.state.equalizer.auto_preamp);
        assert_eq!(rt.state.equalizer.preamp_db(), automatic);
        rt.click("eq-auto-preamp");
        rt.update(|s, _| s.set_equalizer_preamp_preview(-3.0));
        assert!(!rt.state.equalizer.auto_preamp);
        assert_eq!(rt.state.equalizer.preamp_db(), -3.0);
        rt.update(|s, _| {
            for band in 0..10 {
                s.set_equalizer_band_preview(band, 12.0);
            }
            s.set_equalizer_auto_preamp(true);
        });
        rt.frame(0.1);
        let automatic = rt.state.equalizer.preamp_db();
        assert!(automatic < -12.0);
        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(!rt.state.equalizer.auto_preamp);
        assert_eq!(rt.state.equalizer.preamp_db(), automatic);

        // Active stream sample rate governs automatic display and manual takeover,
        // and stopping playback falls back to the rate-independent curve.
        rt.update(|s, _| {
            s.equalizer.bands = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0];
            s.status.state = lyra_core::PlayerState::Playing;
            s.quality = Some(lyra_core::StreamQuality {
                codec: "alac".into(),
                sample_rate: Some(32_000),
                bit_depth: Some(16),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            s.set_equalizer_auto_preamp(true);
        });
        rt.frame(0.1);
        assert_eq!(rt.state.equalizer_preamp_db(), 0.0);
        rt.update(|s, _| s.stop_playback());
        rt.frame(0.1);
        assert_eq!(rt.state.equalizer_preamp_db(), -12.0);
        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(!rt.state.equalizer.auto_preamp);
        assert_eq!(rt.state.equalizer.preamp, -12.0);

        // Active 32 kHz stream takeover preserves the active 32 kHz level.
        rt.update(|s, _| {
            s.equalizer.bands = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, -12.0];
            s.status.state = lyra_core::PlayerState::Playing;
            s.set_equalizer_auto_preamp(true);
        });
        rt.frame(0.1);
        assert_eq!(rt.state.equalizer_preamp_db(), -12.0);
        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(!rt.state.equalizer.auto_preamp);
        assert_eq!(rt.state.equalizer.preamp, -12.0);

        // Clicking the exact center of a slider thumb preserves its value without jumping.
        let thumb = 14.0;
        for (key, target, db) in [
            ("eq-preamp", EqTarget::Preamp, lyra_core::EQ_PREAMP_MIN_DB),
            ("eq-preamp", EqTarget::Preamp, 0.0),
            ("eq-preamp", EqTarget::Preamp, 12.0),
            ("eq-band-0", EqTarget::Band(0), -12.0),
            ("eq-band-0", EqTarget::Band(0), 12.0),
        ] {
            rt.update(|s, _| target.apply(s, db, true));
            rt.frame(0.05);
            let rect = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .expect(key)
                .rect;
            let cx = rect[0] + rect[2] / 2.0;
            let cy = rect[1] + target.position(db) * (rect[3] - thumb) + thumb / 2.0;
            rt.pointer_down(cx, cy);
            rt.pointer_up(cx, cy);
            rt.frame(0.05);
            assert!(
                (target.get(&rt.state) - db).abs() < 1e-4,
                "{key} at {db} dB jumped to {}",
                target.get(&rt.state)
            );
        }

        // Clicking the thumb of a fractional inherited preamp (e.g. Dance's -8.8 dB) without
        // moving preserves the exact tenth-dB value rather than snapping to 0.5 dB steps, and
        // grabbing off-center inside the thumb preserves the grab offset so dragging down never
        // jumps upward.
        rt.update(|s, _| {
            s.stop_playback();
            s.select_equalizer_preset(lyra_core::EqualizerPreset::Dance);
            s.set_equalizer_auto_preamp(true);
            s.set_equalizer_auto_preamp(false);
        });
        rt.frame(0.05);
        let inherited = rt.state.equalizer.preamp;
        assert!(
            ((inherited * 2.0) - (inherited * 2.0).round()).abs() > 0.05,
            "expected a fractional tenth-dB preamp, got {inherited}"
        );
        let rect = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("eq-preamp"))
            .expect("eq-preamp")
            .rect;
        let cx = rect[0] + rect[2] / 2.0;
        let cy = rect[1] + EqTarget::Preamp.position(inherited) * (rect[3] - thumb) + thumb / 2.0;
        rt.pointer_down(cx, cy - 6.0);
        rt.pointer_up(cx, cy - 6.0);
        rt.frame(0.05);
        assert_eq!(rt.state.equalizer.preamp, inherited);

        rt.pointer_down(cx, cy - 6.0);
        rt.pointer_move(cx, cy - 4.0);
        rt.pointer_up(cx, cy - 4.0);
        rt.frame(0.05);
        assert!(
            rt.state.equalizer.preamp < inherited,
            "dragging down 2 px from 6 px above thumb center jumped up: {inherited} -> {}",
            rt.state.equalizer.preamp
        );

        // Both ranges share a zero line and round-trip their endpoints and midpoint.
        for target in [EqTarget::Preamp, EqTarget::Band(0)] {
            assert_eq!(target.position(0.0), 0.5);
            assert_eq!(target.db_at(0.5), 0.0);
            assert_eq!(target.db_at(1.0), target.min_db());
            assert_eq!(target.position(target.min_db()), 1.0);
        }

        // Close EQ and check Settings playback Beta badges & Sing-Along bypass note.
        rt.update(|s, _| s.close_equalizer());
        rt.frame(0.1);
        assert!(rt.find("automix-beta").is_some());
        assert!(rt.find("sing-along-beta").is_some());
        assert!(rt.find("settings-sing-along-bypassed").is_some());
        assert!(rt.find("offline-beta").is_some());
        assert!(rt.find("lastfm-beta").is_some());
    }

    #[test]
    fn equalizer_faders_glide_on_preset_and_reset_while_drag_tracks_pointer_live() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..50 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02), "EQ sheet must settle idle");

        let rect_of = |rt: &Runtime<Lyra>, key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing {key}"))
                .0
        };
        let flat_thumb = rect_of(&rt, "eq-band-0/thumb");

        // Preset pick updates sound state immediately while faders glide smoothly mid-motion.
        rt.click("eq-preset-btn");
        for _ in 0..20 {
            rt.frame(0.02);
        }
        rt.click("eq-p-BassBooster");
        assert!(
            rt.state.equalizer.bands[0] > 4.0,
            "equalizer bands must update immediately without waiting for fader animation"
        );
        rt.frame(0.04);
        let mid_thumb = rect_of(&rt, "eq-band-0/thumb");
        let mid_pos_fill = rect_of(&rt, "eq-band-0/fill-pos-clip/fill-pos");
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let boosted_thumb = rect_of(&rt, "eq-band-0/thumb");
        assert!(
            boosted_thumb[1] < mid_thumb[1] && mid_thumb[1] < flat_thumb[1],
            "EQ thumb must glide upward on BassBooster: flat={flat_thumb:?}, mid={mid_thumb:?}, boosted={boosted_thumb:?}"
        );
        let mid_thumb_cy = mid_thumb[1] + mid_thumb[3] * 0.5;
        assert!(
            (mid_pos_fill[1] - mid_thumb_cy).abs() < 1.0,
            "fill edge must stay glued to thumb center mid-flight: fill_y={}, thumb_cy={mid_thumb_cy}",
            mid_pos_fill[1]
        );
        assert!(!rt.frame(0.02), "EQ faders must settle idle");

        // Reset updates equalizer state immediately and glides faders back to 0 dB.
        rt.click("eq-reset");
        assert_eq!(rt.state.equalizer.bands[0], 0.0);
        rt.frame(0.04);
        let mid_reset = rect_of(&rt, "eq-band-0/thumb");
        assert!(
            boosted_thumb[1] < mid_reset[1] && mid_reset[1] < flat_thumb[1],
            "EQ thumb must glide back to 0 dB on Reset: boosted={boosted_thumb:?}, mid={mid_reset:?}, flat={flat_thumb:?}"
        );
        for _ in 0..50 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02));

        // Live pointer drag stays 1:1 with the pointer and updates audio at once.
        let slider = rect_of(&rt, "eq-band-0");
        let start_thumb = rect_of(&rt, "eq-band-0/thumb");
        let cx = start_thumb[0] + start_thumb[2] * 0.5;
        let cy = start_thumb[1] + start_thumb[3] * 0.5;
        let drag_to = cy + 32.0;
        rt.pointer_down(cx, cy);
        rt.pointer_move(cx, drag_to);
        rt.frame(0.016);
        assert!(
            rt.state.equalizer.bands[0] < -3.0,
            "dragging EQ fader must update equalizer immediately"
        );
        let dragged_thumb = rect_of(&rt, "eq-band-0/thumb");
        let dragged_cy = dragged_thumb[1] + dragged_thumb[3] * 0.5;
        assert!(
            (dragged_cy - drag_to).abs() < 1.0,
            "live EQ drag must track pointer 1:1 without spring lag: target={drag_to}, actual={dragged_cy}, slider={slider:?}"
        );
        rt.pointer_up(cx, drag_to);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02));

        // Reduce Motion lands preset faders immediately.
        rt.update(|s, _| s.reduce_motion = true);
        rt.frame(0.02);
        rt.click("eq-preset-btn");
        rt.frame(0.05);
        rt.click("eq-p-BassBooster");
        rt.frame(0.016);
        let rm_thumb = rect_of(&rt, "eq-band-0/thumb");
        assert!(
            (rm_thumb[1] - boosted_thumb[1]).abs() < 0.75,
            "Reduce Motion must skip fader glide: rm={rm_thumb:?}, dest={boosted_thumb:?}"
        );
    }

    #[test]
    fn apple_binaural_setting_reveals_with_atmos_and_toggles() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1120.0, 2800.0), Env::default());
        rt.frame(0.0);
        for _ in 0..60 {
            rt.frame(0.02);
        }
        assert!(rt.find("apple-binaural-switch").is_none());

        rt.click("dolby-atmos-switch");
        rt.frame(0.2);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(rt.find("apple-binaural-switch").is_some());
        assert_eq!(
            rt.state.playback_pref().apple_binaural,
            rt.state.apple_binaural
        );
        rt.click("apple-binaural-switch");
        rt.frame(0.2);
        assert!(rt.state.apple_binaural);
        assert!(rt.state.playback_pref().apple_binaural);
        rt.click("apple-binaural-switch");
        rt.frame(0.2);
        assert!(!rt.state.apple_binaural);
        assert!(!rt.state.playback_pref().apple_binaural);
    }

    #[test]
    fn conditional_settings_detail_panels_reveal_smoothly_and_respect_reduce_motion() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.dolby_atmos = false;
        app.go(Page::Settings);

        let mut rt = Runtime::new(app, crate::ui::view, (1120.0, 2800.0), Env::default());
        rt.frame(0.0);
        for _ in 0..60 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02));

        // 1. Transitions: Gapless -> Crossfade reveals settings-transition-details smoothly,
        // and Crossfade -> AutoMix resizes the same card in place without dropping AutoMix below.
        let loudness_before = rt.presented("settings-loudness").expect("loudness").0;
        rt.click("transition-mode-Crossfade");
        rt.frame(0.10);
        let (cf_box_mid, cf_mid_op) = rt
            .presented("settings-transition-details")
            .expect("transition details");
        let loudness_mid = rt.presented("settings-loudness").expect("loudness mid").0;
        for _ in 0..60 {
            rt.frame(0.02);
        }
        let (cf_box_end, cf_end_op) = rt
            .presented("settings-transition-details")
            .expect("transition details end");
        let loudness_after = rt.presented("settings-loudness").expect("loudness after").0;
        assert!(
            cf_mid_op > 0.05 && cf_mid_op < 0.95 && cf_end_op > 0.99,
            "transition details must fade in mid-motion: mid={cf_mid_op}, end={cf_end_op}"
        );
        assert!(
            loudness_before[1] < loudness_mid[1] && loudness_mid[1] < loudness_after[1],
            "sibling below crossfade must glide smoothly: before={loudness_before:?}, mid={loudness_mid:?}, after={loudness_after:?}"
        );
        assert!(!rt.frame(0.02));

        rt.click("transition-mode-AutoMix");
        rt.frame(0.03);
        let (am_box_mid, _) = rt
            .presented("settings-transition-details")
            .expect("automix box mid");
        let am_note_mid = rt
            .presented("settings-automix-note")
            .expect("automix note mid")
            .0;
        for _ in 0..60 {
            rt.frame(0.02);
        }
        let (am_box_end, _) = rt
            .presented("settings-transition-details")
            .expect("automix box end");
        assert!(
            (am_note_mid[1] - cf_box_end[1]).abs() < 16.0,
            "AutoMix note must appear inside the same card top, not below Crossfade: cf_top={}, note_y={}",
            cf_box_end[1],
            am_note_mid[1]
        );
        assert!(
            am_box_end[3] < am_box_mid[3] && am_box_mid[3] < cf_box_end[3],
            "transition card height must glide between Crossfade and AutoMix: cf={cf_box_end:?}, mid={am_box_mid:?}, am={am_box_end:?}, cf_mid={cf_box_mid:?}"
        );
        assert!(!rt.frame(0.02));

        // 2. Sound Check toggle reveals settings-loudness-details smoothly.
        let sing_before = rt.presented("settings-sing-along").expect("sing-along").0;
        rt.click("settings-loudness-switch");
        rt.frame(0.10);
        let (_, ln_mid_op) = rt
            .presented("settings-loudness-details")
            .expect("loudness details");
        let sing_mid = rt.presented("settings-sing-along").expect("sing mid").0;
        for _ in 0..60 {
            rt.frame(0.02);
        }
        let sing_after = rt.presented("settings-sing-along").expect("sing after").0;
        assert!(
            ln_mid_op > 0.05 && ln_mid_op < 0.95,
            "loudness details mid opacity={ln_mid_op}"
        );
        assert!(
            sing_before[1] < sing_mid[1] && sing_mid[1] < sing_after[1],
            "sing-along below loudness must glide: before={sing_before:?}, mid={sing_mid:?}, after={sing_after:?}"
        );
        assert!(!rt.frame(0.02));

        // 3. Dolby Atmos toggle reveals atmos-spatial-details smoothly.
        let playback_before = rt.presented("playback").expect("playback").0;
        rt.click("dolby-atmos-switch");
        rt.frame(0.10);
        let (_, atmos_mid_op) = rt
            .presented("atmos-spatial-details")
            .expect("atmos details");
        let playback_mid = rt.presented("playback").expect("playback mid").0;
        for _ in 0..60 {
            rt.frame(0.02);
        }
        let playback_after = rt.presented("playback").expect("playback after").0;
        assert!(
            atmos_mid_op > 0.05 && atmos_mid_op < 0.95,
            "atmos details mid opacity={atmos_mid_op}"
        );
        assert!(
            playback_before[1] < playback_mid[1] && playback_mid[1] < playback_after[1],
            "playback card below atmos must glide: before={playback_before:?}, mid={playback_mid:?}, after={playback_after:?}"
        );
        assert!(!rt.frame(0.02));

        // 4. Reduce Motion skips spatial travel when toggling conditional panels.
        rt.update(|s, _| s.reduce_motion = true);
        rt.frame(0.02);
        rt.click("settings-loudness-switch");
        rt.frame(0.016);
        let sing_rm_now = rt.presented("settings-sing-along").expect("sing rm").0;
        for _ in 0..30 {
            rt.frame(0.02);
        }
        let sing_rm_settled = rt.presented("settings-sing-along").expect("sing rm end").0;
        assert!(
            (sing_rm_now[1] - sing_rm_settled[1]).abs() < 0.5,
            "Reduce Motion must land sibling position immediately: now={sing_rm_now:?}, end={sing_rm_settled:?}"
        );
    }
}
