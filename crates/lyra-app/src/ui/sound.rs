//! Audio output device picker (playbar popover + Settings), Settings → Playback card,
//! and the compact Tahoe-style Equalizer sheet (10-band graphic and parametric PEQ editors).

mod peq_graph;

use std::borrow::Cow;

use lyra_core::{
    AudioOutputDevice, EQ_BAND_LABELS, EQ_PARAM_FREQ_MAX, EQ_PARAM_FREQ_MIN, EQ_PARAM_GAIN_MAX_DB,
    EQ_PARAM_MAX_FILTERS, EQ_PARAM_Q_MAX, EQ_PARAM_Q_MIN, EQ_PREAMP_MAX_DB, EQ_PREAMP_MIN_DB,
    EqualizerMode, EqualizerPreset, MAX_CROSSFADE_SECS, MIN_CROSSFADE_SECS, OutputKind,
    ParamFilter, ParamFilterKind, QualityPref, StreamQuality, TransitionMode,
};
use rune::{
    Align, Anim, Color, Cursor, Drag, El, Phase, ScrollSpec, Side, Spring, Transition, Tx, col, el,
    row, text_input,
};

use crate::app::{
    BIT_PERFECT_OUTPUT, EqNumericDraft, EqNumericField, Load, Lyra, PlaybarStyle, gestures::Surface,
};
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
    let (eq_val, eq_color): (Cow<'_, str>, Color) = if s.equalizer.enabled {
        if s.equalizer.mode == EqualizerMode::Parametric {
            (
                Cow::Borrowed(tr!("sound.eq_mode_parametric")),
                t.accent_text,
            )
        } else {
            (
                Cow::Borrowed(preset_label(s.equalizer.preset)),
                t.accent_text,
            )
        }
    } else {
        (Cow::Borrowed(tr!("label.off")), t.text3)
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
            col()
                .gap(1.0)
                .grow(1.0)
                .shrink()
                .flex_basis(170.0)
                .min_w(170.0)
                .child(
                    kit::label(tr!("sound.crossfade_length"), theme::BODY, t.text)
                        .key("crossfade-length-label"),
                )
                .child(
                    kit::label_wrap(tr!("sound.crossfade_note"), theme::SMALL, t.text3)
                        .key("crossfade-length-note"),
                ),
        )
        .child(
            row()
                .key("crossfade-length-controls")
                .center_y()
                .gap(8.0)
                .flex_wrap()
                .shrink()
                .min_w(0.0)
                .child(kit::label("1 s", theme::NUM_TINY, t.text3).key("crossfade-min-label"))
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
                .child(kit::label("12 s", theme::NUM_TINY, t.text3).key("crossfade-max-label"))
                .child(el().w(38.0).shrink().min_w(38.0).items_end().child(
                    kit::label(value_lbl, theme::NUM, t.text2).key("crossfade-value-label"),
                )),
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
        if s.equalizer.mode == EqualizerMode::Parametric {
            Cow::Owned(tr!(
                "sound.eq_on_parametric",
                count = s.equalizer.parametric.len()
            ))
        } else {
            Cow::Owned(tr!(
                "sound.eq_on",
                preset = preset_label(s.equalizer.preset)
            ))
        }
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
    let sheet_w = (win_w - 24.0).clamp(220.0, 628.0);
    let sheet_inner_w = (sheet_w - 44.0).max(120.0);
    let mode_w = sheet_inner_w.clamp(120.0, 196.0);
    let compact_preset = sheet_inner_w < 360.0;
    let sheet_h = (win_h - 48.0).max(200.0);
    let scroll_h = (sheet_h - 44.0 - 32.0 - 16.0).max(80.0);
    let eq = &s.equalizer;
    let header = row()
        .key("eq-header")
        .w_full()
        .h(32.0)
        .center_y()
        .gap(10.0)
        .child(ic(&icons::SLIDERS, 16.0, t.accent_text))
        .child(
            kit::label(tr!("sound.equalizer"), theme::H3, t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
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
    let mode_row = col()
        .key("eq-mode-row")
        .w_full()
        .gap(6.0)
        .child(kit::label(
            tr!("sound.eq_mode"),
            theme::SMALL_STRONG,
            t.text2,
        ))
        .child(eq_mode_segmented(eq.mode, mode_w, t));

    let mut preset_btn = row()
        .key("eq-preset-btn")
        .h(32.0)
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
        .on_press(|s: &mut Lyra| s.eq_preset_menu_open = !s.eq_preset_menu_open);
    preset_btn = if compact_preset {
        preset_btn.grow(1.0).shrink().min_w(0.0)
    } else {
        preset_btn.w(196.0)
    };
    let preset_btn = preset_btn
        .child(
            kit::label(preset_label(eq.preset), theme::BODY_STRONG, t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(ic(&icons::CHEVRON_DOWN, 12.0, t.text2));
    let reset_btn = secondary_btn("eq-reset", None, tr!("action.reset"), t)
        .h(32.0)
        .px(if compact_preset { 10.0 } else { 14.0 })
        .radius(8.0)
        .on_press(|s: &mut Lyra| s.reset_equalizer());
    let preset_row = if compact_preset {
        col()
            .key("eq-preset-row")
            .w_full()
            .gap(8.0)
            .child(kit::label(
                tr!("sound.preset"),
                theme::SMALL_STRONG,
                t.text2,
            ))
            .child(
                row()
                    .w_full()
                    .center_y()
                    .gap(8.0)
                    .child(preset_btn)
                    .child(reset_btn),
            )
    } else {
        row()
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
            .child(reset_btn)
    };
    let track_h = (win_h - 346.0).clamp(100.0, 156.0);
    let mid_y = track_h / 2.0;
    let fader_w = ((sheet_w - 44.0 - 28.0 - 44.0 - 12.0 - 24.0) / 11.0).clamp(32.0, 40.0);
    let faders_w = (sheet_inner_w - 72.0).max(11.0 * fader_w + 12.0 + 11.0 * 2.0);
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
        .w(faders_w)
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
        .key("eq-fader-scroll")
        .grow(1.0)
        .min_w(0.0)
        .scroll_x()
        .scroll_margin(8.0)
        .child(
            el().key("eq-fader-stage")
                .w(faders_w)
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
                .child(faders),
        );
    let sliders = row()
        .key("eq-sliders")
        .w_full()
        .gap(2.0)
        .items_start()
        .child(col().w(42.0).gap(6.0).child(scale_col).child(el().h(28.0)))
        .child(fader_stage);
    let graphic_body = col()
        .key("eq-graphic-body")
        .w_full()
        .gap(16.0)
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
        );
    let param_body = if eq.mode == EqualizerMode::Parametric {
        eq_parametric_body(s, sheet_w, t)
    } else {
        el().key("eq-param-hidden")
    };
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
    let scroll_body = col()
        .key("eq-scroll")
        .w_full()
        .min_h(0.0)
        .max_h(scroll_h)
        .gap(16.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(16.0)
        .scroll_margin(8.0)
        .child(kit::divider_subtle(t))
        .child(mode_row)
        .child(if eq.mode == EqualizerMode::Parametric {
            param_body
        } else {
            graphic_body
        })
        .child(auto_preamp_row);
    let inner = col()
        .key("eq-sheet-inner")
        .w(sheet_w)
        .padding(22.0)
        .gap(16.0)
        .child(header)
        .child(scroll_body);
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
    .child_opt(
        (s.eq_preset_menu_open && eq.mode == EqualizerMode::Graphic)
            .then(|| eq_preset_popover(s, t)),
    )
}

fn eq_mode_segmented(mode: EqualizerMode, width: f32, t: Theme) -> El {
    let options = [
        (
            EqualizerMode::Graphic,
            "graphic",
            tr!("sound.eq_mode_graphic"),
        ),
        (
            EqualizerMode::Parametric,
            "parametric",
            tr!("sound.eq_mode_parametric"),
        ),
    ];
    let (seg_h, pad) = (32.0, 2.0);
    let each = (width - pad * 2.0) / 2.0;
    let idx = options
        .iter()
        .position(|(value, _, _)| *value == mode)
        .unwrap_or(0);
    let mut segs = row().key("eq-mode-segs");
    for (i, (choice, id, label)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("eq-mode-{id}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(label)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra| s.set_equalizer_mode(choice))
                .child(kit::label(
                    label,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if on { t.text } else { t.text2 },
                )),
        );
    }
    el().key("eq-mode-segmented")
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key("eq-mode-indicator")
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

fn format_frequency(frequency: f32) -> String {
    format!("{frequency:.0} Hz")
}

fn format_db_signed(db: f32) -> String {
    let rounded = (db * 10.0).round() / 10.0;
    if rounded.abs() < 0.05 {
        "0.0 dB".into()
    } else if rounded > 0.0 {
        format!("+{rounded:.1} dB")
    } else {
        format!("{rounded:.1} dB")
    }
}

fn kind_label(kind: ParamFilterKind) -> &'static str {
    match kind {
        ParamFilterKind::Peak => tr!("sound.eq_kind_peak"),
        ParamFilterKind::LowShelf => tr!("sound.eq_kind_low_shelf"),
        ParamFilterKind::HighShelf => tr!("sound.eq_kind_high_shelf"),
        ParamFilterKind::LowPass => tr!("sound.eq_kind_low_pass"),
        ParamFilterKind::HighPass => tr!("sound.eq_kind_high_pass"),
        ParamFilterKind::Notch => tr!("sound.eq_kind_notch"),
    }
}

fn kind_short(kind: ParamFilterKind) -> &'static str {
    match kind {
        ParamFilterKind::Peak => tr!("sound.eq_kind_short_peak"),
        ParamFilterKind::LowShelf => tr!("sound.eq_kind_short_low_shelf"),
        ParamFilterKind::HighShelf => tr!("sound.eq_kind_short_high_shelf"),
        ParamFilterKind::LowPass => tr!("sound.eq_kind_short_low_pass"),
        ParamFilterKind::HighPass => tr!("sound.eq_kind_short_high_pass"),
        ParamFilterKind::Notch => tr!("sound.eq_kind_short_notch"),
    }
}

fn kind_id(kind: ParamFilterKind) -> &'static str {
    match kind {
        ParamFilterKind::Peak => "peak",
        ParamFilterKind::LowShelf => "low-shelf",
        ParamFilterKind::HighShelf => "high-shelf",
        ParamFilterKind::LowPass => "low-pass",
        ParamFilterKind::HighPass => "high-pass",
        ParamFilterKind::Notch => "notch",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamField {
    Frequency,
    Gain,
    Q,
}

impl ParamField {
    fn key(self) -> &'static str {
        match self {
            Self::Frequency => "frequency",
            Self::Gain => "gain",
            Self::Q => "q",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Frequency => tr!("sound.eq_frequency"),
            Self::Gain => tr!("sound.eq_gain"),
            Self::Q => tr!("sound.eq_q"),
        }
    }

    fn min(self) -> f32 {
        match self {
            Self::Frequency => EQ_PARAM_FREQ_MIN,
            Self::Gain => -EQ_PARAM_GAIN_MAX_DB,
            Self::Q => EQ_PARAM_Q_MIN,
        }
    }

    fn max(self) -> f32 {
        match self {
            Self::Frequency => EQ_PARAM_FREQ_MAX,
            Self::Gain => EQ_PARAM_GAIN_MAX_DB,
            Self::Q => EQ_PARAM_Q_MAX,
        }
    }

    fn get(self, filter: &ParamFilter) -> f32 {
        match self {
            Self::Frequency => filter.frequency,
            Self::Gain => filter.gain,
            Self::Q => filter.q,
        }
    }

    fn current(self, s: &Lyra, index: usize) -> f32 {
        s.equalizer
            .parametric
            .get(index)
            .map(|filter| self.get(filter))
            .unwrap_or_else(|| self.min())
    }

    fn fraction(self, value: f32) -> f32 {
        let value = value.clamp(self.min(), self.max());
        match self {
            Self::Gain => (value - self.min()) / (self.max() - self.min()),
            Self::Frequency | Self::Q => (value / self.min()).ln() / (self.max() / self.min()).ln(),
        }
    }

    fn value_at(self, fraction: f32) -> f32 {
        let fraction = fraction.clamp(0.0, 1.0);
        match self {
            Self::Gain => {
                let value = self.min() + fraction * (self.max() - self.min());
                (value * 10.0).round() / 10.0
            }
            Self::Frequency => {
                let value = self.min() * (self.max() / self.min()).powf(fraction);
                value.round().clamp(self.min(), self.max())
            }
            Self::Q => {
                let value = self.min() * (self.max() / self.min()).powf(fraction);
                (value * 100.0).round() / 100.0
            }
        }
    }

    fn step(self, value: f32, delta: i32) -> f32 {
        match self {
            Self::Gain => ((value + delta as f32 * 0.5) * 10.0).round() / 10.0,
            Self::Frequency => {
                let next = value * 1.05_f32.powi(delta);
                next.round().clamp(self.min(), self.max())
            }
            Self::Q => {
                let next = value * 1.05_f32.powi(delta);
                (next * 100.0).round() / 100.0
            }
        }
    }

    fn quantize(self, value: f32) -> f32 {
        match self {
            Self::Frequency => value.round().clamp(self.min(), self.max()),
            Self::Gain => ((value * 10.0).round() / 10.0).clamp(self.min(), self.max()),
            Self::Q => ((value * 100.0).round() / 100.0).clamp(self.min(), self.max()),
        }
    }

    fn nudge(self, value: f32, direction: i32, fine: bool, page: bool) -> f32 {
        let step = match (self, page, fine) {
            (Self::Frequency, true, _) => 100.0,
            (Self::Frequency, false, true) => 1.0,
            (Self::Frequency, false, false) => 10.0,
            (Self::Gain, true, _) => 1.0,
            (Self::Gain, false, true) => 0.1,
            (Self::Gain, false, false) => 0.5,
            (Self::Q, true, _) => 0.5,
            (Self::Q, false, true) => 0.01,
            (Self::Q, false, false) => 0.05,
        };
        self.quantize(value + direction as f32 * step)
    }

    fn parse(self, text: &str) -> Option<f32> {
        let clean = text.trim().replace(',', ".");
        if clean.is_empty() {
            return None;
        }
        let lower = clean.to_ascii_lowercase();
        let (number, scale) = match self {
            Self::Frequency => {
                if let Some(rest) = lower.strip_suffix("khz") {
                    (rest, 1_000.0)
                } else if let Some(rest) = lower.strip_suffix('k') {
                    (rest, 1_000.0)
                } else if let Some(rest) = lower.strip_suffix("hz") {
                    (rest, 1.0)
                } else {
                    (lower.as_str(), 1.0)
                }
            }
            Self::Gain => {
                if let Some(rest) = lower.strip_suffix("db") {
                    (rest, 1.0)
                } else {
                    (lower.as_str(), 1.0)
                }
            }
            Self::Q => {
                if let Some(rest) = lower.strip_prefix('q') {
                    (rest, 1.0)
                } else {
                    (lower.as_str(), 1.0)
                }
            }
        };
        let parsed: f32 = number.trim().trim_start_matches('+').parse().ok()?;
        if !parsed.is_finite() {
            return None;
        }
        Some(self.quantize((parsed * scale).clamp(self.min(), self.max())))
    }

    fn raw_text(self, value: f32) -> String {
        let value = self.quantize(value);
        match self {
            Self::Frequency => format!("{value:.0}"),
            Self::Gain => {
                if value.fract().abs() < 1e-4 {
                    format!("{value:.0}")
                } else {
                    format!("{value:.1}")
                }
            }
            Self::Q => {
                if value.fract().abs() < 1e-4 {
                    format!("{value:.0}")
                } else if (value * 10.0 - (value * 10.0).round()).abs() < 1e-4 {
                    format!("{value:.1}")
                } else {
                    format!("{value:.2}")
                }
            }
        }
    }

    fn editing_text(self, draft: &str) -> String {
        if draft.trim().is_empty() {
            match self {
                Self::Frequency => "Hz".into(),
                Self::Gain => "dB".into(),
                Self::Q => "Q".into(),
            }
        } else {
            match self {
                Self::Frequency => format!("{draft} Hz"),
                Self::Gain => format!("{draft} dB"),
                Self::Q => format!("Q {draft}"),
            }
        }
    }

    fn display(self, value: f32) -> String {
        match self {
            Self::Frequency => format_frequency(value),
            Self::Gain => format_db_signed(value),
            Self::Q => format!("Q {value:.2}"),
        }
    }

    fn preview(self, s: &mut Lyra, index: usize, value: f32) {
        match self {
            Self::Frequency => s.set_equalizer_filter_frequency_preview(index, value),
            Self::Gain => s.set_equalizer_filter_gain_preview(index, value),
            Self::Q => s.set_equalizer_filter_q_preview(index, value),
        }
    }

    fn draft_field(self) -> EqNumericField {
        match self {
            Self::Frequency => EqNumericField::Frequency,
            Self::Gain => EqNumericField::Gain,
            Self::Q => EqNumericField::Q,
        }
    }
}

fn numeric_char_allowed(field: ParamField, ch: char) -> bool {
    match field {
        ParamField::Gain => ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.' | ','),
        ParamField::Frequency => {
            ch.is_ascii_digit() || matches!(ch, '.' | ',' | 'k' | 'K' | 'h' | 'H' | 'z' | 'Z')
        }
        ParamField::Q => ch.is_ascii_digit() || matches!(ch, '.' | ','),
    }
}

fn numeric_draft_matches(draft: &EqNumericDraft, index: usize, field: ParamField) -> bool {
    draft.index == index && draft.field == field.draft_field()
}

fn numeric_draft_text(s: &Lyra, index: usize, field: ParamField) -> Option<String> {
    s.eq_numeric_draft
        .as_ref()
        .filter(|draft| numeric_draft_matches(draft, index, field))
        .map(|draft| draft.text.clone())
}

fn numeric_draft_exists(s: &Lyra, index: usize, field: ParamField) -> bool {
    s.eq_numeric_draft
        .as_ref()
        .is_some_and(|draft| numeric_draft_matches(draft, index, field))
}

fn numeric_draft_take(s: &mut Lyra, index: usize, field: ParamField) -> Option<EqNumericDraft> {
    if numeric_draft_exists(s, index, field) {
        s.eq_numeric_draft.take()
    } else {
        None
    }
}

fn numeric_edit(
    s: &mut Lyra,
    index: usize,
    field: ParamField,
    initial: &str,
    edit: impl FnOnce(&mut String),
) -> String {
    if !numeric_draft_exists(s, index, field) {
        let original = field.current(s, index);
        s.eq_numeric_draft = Some(EqNumericDraft {
            index,
            field: field.draft_field(),
            text: initial.to_owned(),
            original,
        });
    }
    let draft = s.eq_numeric_draft.as_mut().expect("numeric draft");
    edit(&mut draft.text);
    draft.text.clone()
}

fn numeric_draft_apply(s: &mut Lyra, index: usize, field: ParamField, text: &str) {
    if let Some(value) = field.parse(text) {
        field.preview(s, index, value);
    }
}

fn numeric_draft_commit(s: &mut Lyra, index: usize, field: ParamField) {
    if let Some(draft) = numeric_draft_take(s, index, field) {
        let value = field.parse(&draft.text).unwrap_or(draft.original);
        field.preview(s, index, value);
        s.commit_equalizer_filter();
    }
}

fn nudge_filter_value(
    s: &mut Lyra,
    index: usize,
    field: ParamField,
    direction: i32,
    fine: bool,
    page: bool,
) {
    let _ = numeric_draft_take(s, index, field);
    let current = field.current(s, index);
    let next = field.nudge(current, direction, fine, page);
    field.preview(s, index, next);
    s.eq_param_selected = index;
    s.commit_equalizer_filter();
}

fn handle_numeric_key(s: &mut Lyra, index: usize, field: ParamField, e: &rune::KeyEvent) -> bool {
    if e.mods.cmd || e.mods.ctrl || e.mods.alt {
        return false;
    }
    match &e.key {
        rune::Key::Text(text) => {
            if !text.chars().any(|ch| numeric_char_allowed(field, ch)) {
                return true;
            }
            let typed = text.clone();
            let draft = numeric_edit(s, index, field, "", |draft| {
                for ch in typed.chars() {
                    if numeric_char_allowed(field, ch) && draft.chars().count() < 16 {
                        draft.push(ch);
                    }
                }
            });
            numeric_draft_apply(s, index, field, &draft);
            s.eq_param_selected = index;
            true
        }
        rune::Key::Backspace => {
            let raw = field.raw_text(field.current(s, index));
            let draft = numeric_edit(s, index, field, &raw, |draft| {
                draft.pop();
            });
            numeric_draft_apply(s, index, field, &draft);
            s.eq_param_selected = index;
            true
        }
        rune::Key::Delete => {
            let draft = numeric_edit(s, index, field, "", |draft| draft.clear());
            numeric_draft_apply(s, index, field, &draft);
            s.eq_param_selected = index;
            true
        }
        rune::Key::Enter => {
            numeric_draft_commit(s, index, field);
            true
        }
        rune::Key::Escape => {
            if let Some(draft) = numeric_draft_take(s, index, field) {
                // Typing only previews the model and never reaches live audio. Restore the
                // value without committing, which would enable a disabled equalizer.
                field.preview(s, index, draft.original);
                true
            } else {
                false
            }
        }
        rune::Key::Tab => {
            numeric_draft_commit(s, index, field);
            false
        }
        rune::Key::Right | rune::Key::Up => {
            nudge_filter_value(s, index, field, 1, e.mods.shift, false);
            true
        }
        rune::Key::Left | rune::Key::Down => {
            nudge_filter_value(s, index, field, -1, e.mods.shift, false);
            true
        }
        rune::Key::PageUp => {
            nudge_filter_value(s, index, field, 1, false, true);
            true
        }
        rune::Key::PageDown => {
            nudge_filter_value(s, index, field, -1, false, true);
            true
        }
        rune::Key::Home => {
            let _ = numeric_draft_take(s, index, field);
            field.preview(s, index, field.min());
            s.eq_param_selected = index;
            s.commit_equalizer_filter();
            true
        }
        rune::Key::End => {
            let _ = numeric_draft_take(s, index, field);
            field.preview(s, index, field.max());
            s.eq_param_selected = index;
            s.commit_equalizer_filter();
            true
        }
        _ => false,
    }
}

fn save_named_eq_preset_ui(s: &mut Lyra) {
    let saved = s.save_named_eq_preset();
    let message = if saved {
        tr!("sound.eq_preset_saved", name = s.eq_preset_name.clone()).to_string()
    } else if s.eq_preset_name.trim().is_empty() {
        tr!("sound.eq_preset_name_needed").to_string()
    } else {
        tr!("sound.eq_preset_save_failed").to_string()
    };
    s.eq_profile_notice = Some((message, !saved));
}

fn preamp_suggestion_text(suggestion: f32, active_rate: Option<u32>) -> String {
    let db = format_db_signed(suggestion);
    match active_rate {
        Some(rate) => tr!(
            "sound.eq_auto_suggestion_rate",
            db = db,
            rate = kit::format_khz(rate)
        )
        .to_string(),
        None => tr!("sound.eq_auto_suggestion", db = db).to_string(),
    }
}

fn eq_named_presets_section(s: &Lyra, t: Theme) -> El {
    let field_fill = if t.dark {
        Color::WHITE.alpha(0.06)
    } else {
        Color::BLACK.alpha(0.04)
    };
    let name_input = text_input(&s.eq_preset_name_input, theme::BODY)
        .key("eq-named-name")
        .label(tr!("sound.eq_preset_name"))
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .single_line()
        .placeholder(tr!("sound.eq_preset_name_placeholder"), t.text3)
        .color(t.text)
        .on_edit(|s: &mut Lyra| &mut s.eq_preset_name_input)
        .on_input_change(|s: &mut Lyra, _tx: &mut Tx| {
            let text = s.eq_preset_name_input.text.clone();
            s.eq_preset_name = text;
        })
        .on_submit(|s: &mut Lyra, _tx: &mut Tx| {
            let text = s.eq_preset_name_input.text.clone();
            s.eq_preset_name = text;
            save_named_eq_preset_ui(s);
        });
    let name_box = el()
        .key("eq-named-name-box")
        .grow(1.0)
        .shrink()
        .min_w(120.0)
        .h(30.0)
        .px(8.0)
        .center_y()
        .radius(7.0)
        .fill(field_fill)
        .border(t.hair, t.sep_subtle)
        .child(name_input);
    let blank_name = s.eq_preset_name.trim().is_empty();
    let save_btn = secondary_btn("eq-named-save", None, tr!("sound.eq_preset_save"), t)
        .h(30.0)
        .px(10.0)
        .radius(7.0)
        .opacity(if blank_name { 0.55 } else { 1.0 })
        .on_press(|s: &mut Lyra| save_named_eq_preset_ui(s));
    let name_row = row()
        .key("eq-named-name-row")
        .w_full()
        .flex_wrap()
        .center_y()
        .gap(6.0)
        .child(name_box)
        .child(save_btn);

    let mut list = col().key("eq-named-list").w_full().gap(2.0);
    if s.eq_named_presets.is_empty() {
        list = list.child(
            kit::label_wrap(tr!("sound.eq_preset_empty"), theme::SMALL, t.text3)
                .key("eq-named-empty"),
        );
    } else {
        for (index, preset) in s.eq_named_presets.iter().enumerate() {
            let active = preset.name.eq_ignore_ascii_case(s.eq_preset_name.trim());
            let name = preset.name.clone();
            let load_label = tr!("sound.eq_preset_load", name = name.clone());
            let load_btn = row()
                .key(format!("eq-named-row-{index}"))
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .h(30.0)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .role("button")
                .label(load_label)
                .checked(active)
                .focusable(true)
                .hover(t.hover)
                .press(t.press)
                .on_press(move |s: &mut Lyra| {
                    s.load_named_eq_preset(index);
                    let loaded_name = s.eq_named_presets.get(index).map(|p| p.name.clone());
                    if let Some(name) = loaded_name {
                        s.set_eq_preset_name(name);
                    }
                })
                .child(
                    kit::label(
                        name.clone(),
                        if active {
                            theme::SMALL_STRONG
                        } else {
                            theme::SMALL
                        },
                        if active { t.text } else { t.text2 },
                    )
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
                );
            let load_btn = if active {
                load_btn.fill(t.glass.sel)
            } else {
                load_btn
            };
            let delete_btn = el()
                .key(format!("eq-named-delete-{index}"))
                .size(24.0, 24.0)
                .center()
                .radius(6.0)
                .role("button")
                .label(tr!("sound.eq_preset_delete", name = name.clone()))
                .focusable(true)
                .hover(t.hover)
                .press(t.press)
                .on_press(move |s: &mut Lyra| s.delete_named_eq_preset(index))
                .child(ic(&icons::CLOSE, 11.0, t.text2));
            list = list.child(
                row()
                    .key(format!("eq-named-item-{index}"))
                    .w_full()
                    .center_y()
                    .gap(4.0)
                    .child(load_btn)
                    .child(delete_btn),
            );
        }
    }
    let list_wrap = if s.eq_named_presets.len() > 3 {
        el().w_full().child(list.max_h(108.0).scroll(ScrollSpec {
            stick_bottom: false,
        }))
    } else {
        el().w_full().child(list)
    };
    col()
        .key("eq-named-section")
        .w_full()
        .gap(6.0)
        .child(kit::label(
            tr!("sound.eq_named_presets"),
            theme::SMALL_STRONG,
            t.text2,
        ))
        .child(name_row)
        .child(
            kit::label_wrap(tr!("sound.eq_named_note"), theme::NUM_TINY, t.text3)
                .key("eq-named-note"),
        )
        .child(list_wrap)
}

fn eq_numeric_field(
    s: &Lyra,
    index: usize,
    filter: ParamFilter,
    field: ParamField,
    key: String,
    width: f32,
    t: Theme,
) -> El {
    let draft = numeric_draft_text(s, index, field);
    let editing = draft.is_some();
    let value = field.get(&filter);
    let text = match draft.as_deref() {
        Some(draft) => field.editing_text(draft),
        None => field.display(value),
    };
    let label = format!(
        "{} {}",
        tr!("sound.eq_filter_n", n = index + 1),
        field.title()
    );
    el().key(key)
        .w(width)
        .h(24.0)
        .px(6.0)
        .center_y()
        .radius(6.0)
        .role("textbox")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Text)
        .fill(if editing {
            t.accent.alpha(if t.dark { 0.18 } else { 0.12 })
        } else {
            t.control
        })
        .border(
            t.hair,
            if editing {
                t.accent.alpha(0.65)
            } else {
                t.sep_subtle
            },
        )
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.eq_param_selected = index;
        })
        .on_key_preview(move |s: &mut Lyra, e, _tx| handle_numeric_key(s, index, field, e))
        .on_focus_change(move |s: &mut Lyra, focused, _tx| {
            if !focused {
                numeric_draft_commit(s, index, field);
            }
        })
        .child(
            kit::label(
                text,
                theme::NUM_TINY,
                if filter.enabled { t.text } else { t.text3 },
            )
            .w_full()
            .truncate(),
        )
}

fn eq_filter_row(s: &Lyra, index: usize, filter: ParamFilter, selected: bool, t: Theme) -> El {
    let mut summary = format!(
        "{}. {} · {}",
        index + 1,
        kind_label(filter.kind),
        format_frequency(filter.frequency)
    );
    if filter.kind.has_gain() {
        summary.push_str(" · ");
        summary.push_str(&format_db_signed(filter.gain));
    }
    summary.push_str(&format!(" · Q {:.2}", filter.q));
    if !filter.enabled {
        summary.push_str(" · ");
        summary.push_str(tr!("label.off"));
    }
    let toggle = el()
        .key(format!("eq-param-toggle-{index}"))
        .size(22.0, 22.0)
        .radius(6.0)
        .center()
        .role("switch")
        .label(tr!("sound.eq_filter_toggle_n", n = index + 1))
        .checked(filter.enabled)
        .focusable(true)
        .fill(if filter.enabled { t.accent } else { t.control })
        .border(
            t.hair,
            if filter.enabled {
                t.accent
            } else {
                t.sep_subtle
            },
        )
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            let enabled = s.equalizer.parametric.get(index).is_some_and(|f| f.enabled);
            s.set_equalizer_filter_enabled(index, !enabled);
        })
        .child(if filter.enabled {
            ic(&icons::CHECK, 12.0, Color::WHITE)
        } else {
            el().size(10.0, 10.0)
        });
    let kind_badge = el()
        .key(format!("eq-param-row-{index}-kind"))
        .h(24.0)
        .px(7.0)
        .center_y()
        .radius(6.0)
        .role("button")
        .label(format!(
            "{} {}",
            tr!("sound.eq_filter_kind"),
            kind_label(filter.kind)
        ))
        .focusable(true)
        .fill(if selected { t.glass.sel } else { t.control })
        .border(
            t.hair,
            if selected {
                t.accent.alpha(0.55)
            } else {
                t.sep_subtle
            },
        )
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.eq_param_selected = index;
        })
        .child(kit::label(
            kind_short(filter.kind),
            theme::SMALL_STRONG,
            if filter.enabled { t.text } else { t.text3 },
        ));
    let gain_field = if filter.kind.has_gain() {
        eq_numeric_field(
            s,
            index,
            filter,
            ParamField::Gain,
            format!("eq-param-row-{index}-gain"),
            64.0,
            t,
        )
    } else {
        el().key(format!("eq-param-row-{index}-gain-empty"))
            .w(64.0)
            .h(24.0)
            .center_y()
            .px(6.0)
            .radius(6.0)
            .opacity(0.55)
            .border(t.hair, t.sep_subtle)
            .child(kit::label("—", theme::NUM_TINY, t.text3))
    };
    let remove = el()
        .key(format!("eq-param-row-{index}-remove"))
        .size(22.0, 22.0)
        .center()
        .radius(6.0)
        .role("button")
        .label(tr!("sound.eq_filter_remove_n", n = index + 1))
        .focusable(true)
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.remove_equalizer_filter(index);
        })
        .child(ic(&icons::CLOSE, 11.0, t.text3));
    let row_el = row()
        .key(format!("eq-param-row-{index}"))
        .w_full()
        .min_h(32.0)
        .px(6.0)
        .py(3.0)
        .gap(5.0)
        .flex_wrap()
        .center_y()
        .radius(7.0)
        .role("button")
        .label(summary)
        .checked(selected)
        .focusable(true)
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.eq_param_selected = index;
        })
        .child(toggle)
        .child(
            kit::label(format!("{}", index + 1), theme::NUM_TINY, t.text3)
                .w(12.0)
                .shrink(),
        )
        .child(kind_badge)
        .child(eq_numeric_field(
            s,
            index,
            filter,
            ParamField::Frequency,
            format!("eq-param-row-{index}-frequency"),
            74.0,
            t,
        ))
        .child(gain_field)
        .child(eq_numeric_field(
            s,
            index,
            filter,
            ParamField::Q,
            format!("eq-param-row-{index}-q"),
            56.0,
            t,
        ))
        .child(remove);
    if selected {
        row_el
            .fill(t.glass.sel)
            .border(t.hair, t.accent.alpha(0.35))
    } else {
        row_el.border(t.hair, Color::TRANSPARENT)
    }
}

fn eq_param_slider(
    index: usize,
    filter: &ParamFilter,
    field: ParamField,
    width: f32,
    t: Theme,
) -> El {
    let value = field.get(filter);
    let min = field.min();
    let max = field.max();
    let fraction = field.fraction(value);
    let thumb = 12.0;
    let thumb_x = ((width - thumb) * fraction).clamp(0.0, (width - thumb).max(0.0));
    let value_text = field.display(value);
    let slider_key = format!("eq-param-{}", field.key());
    let fill_color = if filter.enabled { t.accent } else { t.text3 };
    let field_copy = field;
    let slider = el()
        .key(slider_key)
        .w(width)
        .h(22.0)
        .center_y()
        .role("slider")
        .label(field.title())
        .range_value(f64::from(value), f64::from(min), f64::from(max))
        .focusable(true)
        .on_step(move |s: &mut Lyra, delta: i32, _tx: &mut Tx| {
            let current = field_copy.current(s, index);
            let next = field_copy.step(current, delta);
            field_copy.preview(s, index, next);
            s.commit_equalizer_filter();
        })
        .on_step_limit(move |s: &mut Lyra, max_end: bool, _tx: &mut Tx| {
            let value = if max_end {
                field_copy.max()
            } else {
                field_copy.min()
            };
            field_copy.preview(s, index, value);
            s.commit_equalizer_filter();
        })
        .on_drag(move |s: &mut Lyra, d: &mut Drag, tx: &mut Tx| {
            let fraction = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
            let value = field_copy.value_at(fraction);
            field_copy.preview(s, index, value);
            if d.phase == Phase::Up {
                s.commit_equalizer_filter();
            } else {
                tx.instant();
            }
        })
        .child(
            el().key("track")
                .absolute(0.0, 9.0)
                .size(width, 4.0)
                .radius(2.0)
                .fill(t.track)
                .a11y_hidden(),
        )
        .child(
            el().key("fill")
                .absolute(0.0, 9.0)
                .size(width * fraction, 4.0)
                .radius(2.0)
                .fill(fill_color)
                .a11y_hidden(),
        )
        .child(
            el().key("thumb")
                .absolute(thumb_x, 5.0)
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
                    3.5,
                    Color::BLACK.alpha(if t.dark { 0.34 } else { 0.20 }),
                )
                .a11y_hidden(),
        );
    col()
        .key(format!("eq-param-{}-field", field.key()))
        .w(width)
        .gap(4.0)
        .child(
            row()
                .key(format!("eq-param-{}-label", field.key()))
                .w_full()
                .center_y()
                .child(kit::label(field.title(), theme::SMALL_STRONG, t.text2).grow(1.0))
                .child(kit::label(value_text, theme::NUM, t.text)),
        )
        .child(slider)
}

/// Breakpoint that keeps the former manual range detailed after extending down to -48 dB.
const EQ_PREAMP_NORMAL_MIN_DB: f32 = -24.0;
/// Share of a preamp slider's travel kept for the normal -24..+12 dB range.
const EQ_PREAMP_NORMAL_SHARE: f32 = 0.85;

fn preamp_slider_fraction(db: f32) -> f32 {
    let min = EQ_PREAMP_MIN_DB;
    let max = EQ_PREAMP_MAX_DB;
    let break_db = EQ_PREAMP_NORMAL_MIN_DB;
    let detail = EQ_PREAMP_NORMAL_SHARE;
    let db = db.clamp(min, max);
    if break_db <= min {
        ((db - min) / (max - min)).clamp(0.0, 1.0)
    } else if db <= break_db {
        (1.0 - detail) * ((db - min) / (break_db - min))
    } else {
        (1.0 - detail) + detail * ((db - break_db) / (max - break_db))
    }
}

fn preamp_db_from_slider_fraction(fraction: f32, min: f32) -> f32 {
    let max = EQ_PREAMP_MAX_DB;
    let break_db = EQ_PREAMP_NORMAL_MIN_DB;
    let detail = EQ_PREAMP_NORMAL_SHARE;
    let fraction = fraction.clamp(0.0, 1.0);
    if break_db <= min {
        min + fraction * (max - min)
    } else if fraction <= 1.0 - detail {
        min + (fraction / (1.0 - detail)) * (break_db - min)
    } else {
        break_db + ((fraction - (1.0 - detail)) / detail) * (max - break_db)
    }
}

fn preamp_lower_fraction(db: f32) -> f32 {
    let min = EQ_PREAMP_MIN_DB;
    let break_db = EQ_PREAMP_NORMAL_MIN_DB;
    let detail = EQ_PREAMP_NORMAL_SHARE;
    let db = db.clamp(min, 0.0);
    if break_db <= min {
        (-db / -min).clamp(0.0, 1.0)
    } else {
        let lower = -db;
        let normal = -break_db;
        if lower <= normal {
            detail * (lower / normal)
        } else {
            detail + (1.0 - detail) * ((lower - normal) / (-(min - break_db)))
        }
    }
}

fn preamp_db_from_lower_fraction(fraction: f32) -> f32 {
    let min = EQ_PREAMP_MIN_DB;
    let break_db = EQ_PREAMP_NORMAL_MIN_DB;
    let detail = EQ_PREAMP_NORMAL_SHARE;
    let fraction = fraction.clamp(0.0, 1.0);
    if break_db <= min {
        min * fraction
    } else if fraction <= detail {
        break_db * (fraction / detail)
    } else {
        break_db + (min - break_db) * ((fraction - detail) / (1.0 - detail))
    }
}

fn eq_param_preamp_slider(s: &Lyra, width: f32, t: Theme) -> El {
    let value = s.equalizer_preamp_db();
    let fraction = preamp_slider_fraction(value);
    let thumb = 12.0;
    let thumb_x = ((width - thumb) * fraction).clamp(0.0, (width - thumb).max(0.0));
    let fill_color = if s.equalizer.enabled {
        t.accent
    } else {
        t.text3
    };
    el().key("eq-param-preamp")
        .w(width)
        .h(22.0)
        .center_y()
        .role("slider")
        .label(tr!("sound.preamp"))
        .range_value(
            f64::from(value),
            f64::from(value.min(EQ_PREAMP_MIN_DB)),
            f64::from(EQ_PREAMP_MAX_DB),
        )
        .focusable(true)
        .on_step(|s: &mut Lyra, delta: i32, _tx: &mut Tx| {
            let next = s.equalizer_preamp_db() + delta as f32 * 0.5;
            s.set_equalizer_preamp_preview(next);
            s.equalizer.enabled = true;
            s.commit_equalizer();
        })
        .on_step_limit(|s: &mut Lyra, max_end: bool, _tx: &mut Tx| {
            let next = if max_end {
                EQ_PREAMP_MAX_DB
            } else {
                s.equalizer_preamp_db().min(EQ_PREAMP_MIN_DB)
            };
            s.set_equalizer_preamp_preview(next);
            s.equalizer.enabled = true;
            s.commit_equalizer();
        })
        .on_drag(move |s: &mut Lyra, d: &mut Drag, tx: &mut Tx| {
            // Keep the starting floor for the entire gesture. Touching a thumb at
            // -72 dB must not jump to the ordinary -48 dB floor on the first pixel.
            if d.phase == Phase::Down {
                d.data = s.equalizer_preamp_db().min(EQ_PREAMP_MIN_DB);
            }
            let fraction = ((d.x - thumb / 2.0) / (d.w - thumb).max(1.0)).clamp(0.0, 1.0);
            let db = preamp_db_from_slider_fraction(fraction, d.data.min(EQ_PREAMP_MIN_DB));
            s.set_equalizer_preamp_preview(db);
            if d.phase == Phase::Up {
                s.equalizer.enabled = true;
                s.commit_equalizer();
            } else {
                tx.instant();
            }
        })
        .child(
            el().key("track")
                .absolute(0.0, 9.0)
                .size(width, 4.0)
                .radius(2.0)
                .fill(t.track)
                .a11y_hidden(),
        )
        .child(
            el().key("fill")
                .absolute(0.0, 9.0)
                .size(width * fraction, 4.0)
                .radius(2.0)
                .fill(fill_color)
                .a11y_hidden(),
        )
        .child(
            el().key("thumb")
                .absolute(thumb_x, 5.0)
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
                    3.5,
                    Color::BLACK.alpha(if t.dark { 0.34 } else { 0.20 }),
                )
                .a11y_hidden(),
        )
}

fn eq_preamp_section(
    s: &Lyra,
    width: f32,
    suggestion: f32,
    active_rate: Option<u32>,
    t: Theme,
) -> El {
    let value = s.equalizer_preamp_db();
    let value_text = format_db_signed(value);
    let auto_on = s.equalizer.auto_preamp;
    let suggestion_text = preamp_suggestion_text(suggestion, active_rate);
    let suggestion_btn = row()
        .key("eq-preamp-suggestion")
        .w_full()
        .min_h(22.0)
        .px(8.0)
        .py(3.0)
        .radius(6.0)
        .role("button")
        .label(suggestion_text.clone())
        .focusable(true)
        .fill(if auto_on {
            t.accent.alpha(if t.dark { 0.16 } else { 0.10 })
        } else {
            t.control
        })
        .border(
            t.hair,
            if auto_on {
                t.accent.alpha(0.35)
            } else {
                t.sep_subtle
            },
        )
        .hover(t.hover)
        .press(t.press)
        .on_press(|s: &mut Lyra| s.set_equalizer_auto_preamp(true))
        .child(
            kit::label_wrap(
                suggestion_text,
                theme::NUM_TINY,
                if auto_on { t.accent_text } else { t.text2 },
            )
            .grow(1.0)
            .shrink()
            .min_w(0.0),
        );
    col()
        .key("eq-param-preamp-section")
        .w(width)
        .gap(4.0)
        .child(
            row()
                .key("eq-param-preamp-label")
                .w_full()
                .center_y()
                .gap(6.0)
                .child(kit::label(tr!("sound.preamp"), theme::SMALL_STRONG, t.text2).grow(1.0))
                .child(kit::label(value_text, theme::NUM, t.text).key("eq-preamp-value")),
        )
        .child(eq_param_preamp_slider(s, width, t))
        .child(suggestion_btn)
}

fn eq_parametric_body(s: &Lyra, sheet_w: f32, t: Theme) -> El {
    let eq = &s.equalizer;
    let control_w = (sheet_w - 44.0 - 28.0).max(120.0);
    let active_rate = s.active_sample_rate();
    let suggested_preamp = match active_rate {
        Some(rate) => lyra_core::parametric_auto_preamp_db_for_rate(&eq.parametric, rate),
        None => lyra_core::parametric_auto_preamp_db(&eq.parametric),
    };
    let count_label = tr!(
        "sound.eq_filter_count",
        count = eq.parametric.len(),
        max = EQ_PARAM_MAX_FILTERS
    );
    let profile_row = row()
        .key("eq-profile-row")
        .w_full()
        .flex_wrap()
        .center_y()
        .gap(8.0)
        .child(
            kit::label(count_label, theme::SMALL_STRONG, t.text2)
                .key("eq-filter-count")
                .grow(1.0),
        )
        .child(
            secondary_btn("eq-profile-import", None, tr!("sound.eq_profile_import"), t)
                .h(30.0)
                .px(10.0)
                .radius(7.0)
                .on_press(|s: &mut Lyra, tx: &mut Tx| {
                    s.eq_profile_notice = None;
                    let options = rune::FileDialogOptions {
                        title: tr!("sound.eq_profile_import_title").to_string(),
                        ..Default::default()
                    }
                    .filter(
                        tr!("sound.eq_profile_filter"),
                        &["txt", "apo", "eq", "peq", "vyp"],
                    );
                    tx.pick_file(options, |s: &mut Lyra, result, _| match result {
                        Ok(Some(handle)) => s.import_equalizer_profile_file(handle),
                        Ok(None) => {}
                        Err(err) => {
                            s.eq_profile_notice = Some((
                                tr!("sound.eq_profile_open_failed", error = err.to_string())
                                    .to_string(),
                                true,
                            ));
                        }
                    });
                }),
        )
        .child(
            secondary_btn("eq-profile-paste", None, tr!("sound.eq_profile_paste"), t)
                .h(30.0)
                .px(10.0)
                .radius(7.0)
                .on_press(|s: &mut Lyra, tx: &mut Tx| {
                    s.eq_profile_notice = None;
                    tx.read_clipboard(|s: &mut Lyra, content, _| {
                        s.paste_equalizer_profile(content.text());
                    });
                }),
        )
        .child(
            secondary_btn("eq-profile-copy", None, tr!("sound.eq_profile_copy"), t)
                .h(30.0)
                .px(10.0)
                .radius(7.0)
                .on_press(|s: &mut Lyra, tx: &mut Tx| {
                    tx.copy(s.export_equalizer_profile());
                    s.eq_profile_notice = Some((tr!("sound.eq_profile_copied").to_string(), false));
                }),
        )
        .child(
            secondary_btn("eq-param-add", None, tr!("sound.eq_add_filter"), t)
                .h(30.0)
                .px(10.0)
                .radius(7.0)
                .opacity(if eq.parametric.len() >= EQ_PARAM_MAX_FILTERS {
                    0.5
                } else {
                    1.0
                })
                .on_press(|s: &mut Lyra| {
                    s.add_equalizer_filter();
                }),
        )
        .child(
            secondary_btn("eq-reset", None, tr!("action.reset"), t)
                .h(30.0)
                .px(10.0)
                .radius(7.0)
                .on_press(|s: &mut Lyra| s.reset_equalizer()),
        );
    let profile_note =
        kit::label_wrap(tr!("sound.eq_profile_note"), theme::SMALL, t.text3).key("eq-profile-note");
    let notice = s.eq_profile_notice.as_ref().map(|(message, error)| {
        kit::label_wrap(
            message.as_str(),
            theme::SMALL,
            if *error { t.red } else { t.green },
        )
        .key("eq-profile-notice")
    });

    let mut list = col().key("eq-param-list").w_full().gap(2.0);
    if eq.parametric.is_empty() {
        list = list.child(
            kit::label_wrap(tr!("sound.eq_no_filters"), theme::SMALL, t.text3)
                .key("eq-param-empty"),
        );
    } else {
        for index in 0..eq.parametric.len() {
            let filter = eq.parametric.as_slice()[index];
            let selected = s.eq_param_selected.min(eq.parametric.len() - 1) == index;
            list = list.child(eq_filter_row(s, index, filter, selected, t));
        }
    }
    let list_wrap = if eq.parametric.len() > 5 {
        el().w_full().child(list.max_h(168.0).scroll(ScrollSpec {
            stick_bottom: false,
        }))
    } else {
        el().w_full().child(list)
    };

    let selected_index = s
        .eq_param_selected
        .min(eq.parametric.len().saturating_sub(1));
    let editor = eq.parametric.get(selected_index).map(|filter| {
        let mut kinds = row().key("eq-param-kind-row").w_full().flex_wrap().gap(4.0);
        for kind in ParamFilterKind::ALL {
            let on = filter.kind == kind;
            let label = kind_label(kind);
            let short = kind_short(kind);
            kinds = kinds.child(
                el().key(format!("eq-param-kind-{}", kind_id(kind)))
                    .h(26.0)
                    .px(8.0)
                    .center_y()
                    .radius(6.0)
                    .role("radio")
                    .label(label)
                    .checked(on)
                    .focusable(true)
                    .fill(if on { t.glass.sel } else { t.control })
                    .border(
                        t.hair,
                        if on {
                            t.accent.alpha(0.55)
                        } else {
                            t.sep_subtle
                        },
                    )
                    .hover(t.hover)
                    .press(t.press)
                    .on_press(move |s: &mut Lyra| {
                        s.set_equalizer_filter_kind(selected_index, kind);
                    })
                    .child(kit::label(
                        short,
                        if on {
                            theme::SMALL_STRONG
                        } else {
                            theme::SMALL
                        },
                        if on { t.text } else { t.text2 },
                    )),
            );
        }
        let enabled = filter.enabled;
        col()
            .key("eq-param-editor")
            .w_full()
            .gap(8.0)
            .child(
                row()
                    .key("eq-param-editor-head")
                    .w_full()
                    .flex_wrap()
                    .center_y()
                    .gap(8.0)
                    .child(
                        kit::label(
                            tr!("sound.eq_filter_n", n = selected_index + 1),
                            theme::SMALL_STRONG,
                            t.text2,
                        )
                        .grow(1.0),
                    )
                    .child(kit::label(
                        tr!("sound.eq_filter_enabled"),
                        theme::SMALL,
                        t.text2,
                    ))
                    .child(
                        switch(
                            "eq-param-enabled",
                            tr!("sound.eq_filter_enabled"),
                            enabled,
                            t,
                        )
                        .on_press(move |s: &mut Lyra| {
                            let enabled = s
                                .equalizer
                                .parametric
                                .get(selected_index)
                                .is_some_and(|f| f.enabled);
                            s.set_equalizer_filter_enabled(selected_index, !enabled);
                        }),
                    )
                    .child(
                        secondary_btn("eq-param-remove", None, tr!("sound.eq_remove_filter"), t)
                            .h(30.0)
                            .px(10.0)
                            .radius(7.0)
                            .on_press(move |s: &mut Lyra| {
                                s.remove_equalizer_filter(selected_index);
                            }),
                    ),
            )
            .child(
                col()
                    .key("eq-param-kind-label")
                    .w_full()
                    .gap(4.0)
                    .child(kit::label(
                        tr!("sound.eq_filter_kind"),
                        theme::SMALL_STRONG,
                        t.text2,
                    ))
                    .child(kinds),
            )
            .child(eq_param_slider(
                selected_index,
                filter,
                ParamField::Frequency,
                control_w,
                t,
            ))
            .child_opt(
                filter.kind.has_gain().then(|| {
                    eq_param_slider(selected_index, filter, ParamField::Gain, control_w, t)
                }),
            )
            .child(eq_param_slider(
                selected_index,
                filter,
                ParamField::Q,
                control_w,
                t,
            ))
    });

    let deck = el()
        .key("eq-param-deck")
        .w_full()
        .px(14.0)
        .py(12.0)
        .radius(12.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .opacity(if eq.enabled { 1.0 } else { 0.62 })
        .child(
            col()
                .key("eq-param-deck-inner")
                .w_full()
                .gap(10.0)
                .child(
                    kit::label(tr!("sound.eq_graph_title"), theme::SMALL_STRONG, t.text2)
                        .key("eq-graph-title"),
                )
                .child(
                    kit::label_wrap(tr!("sound.eq_graph_hint"), theme::NUM_TINY, t.text3)
                        .key("eq-graph-hint"),
                )
                .child(peq_graph::graph(s, control_w, t))
                .child(kit::divider_subtle(t))
                .child(eq_preamp_section(
                    s,
                    control_w,
                    suggested_preamp,
                    active_rate,
                    t,
                ))
                .child(kit::divider_subtle(t))
                .child(list_wrap)
                .child_opt(editor)
                .child(
                    kit::label_wrap(tr!("sound.eq_param_ranges"), theme::NUM_TINY, t.text3)
                        .key("eq-param-range-legend"),
                ),
        );

    col()
        .key("eq-param-body")
        .w_full()
        .gap(10.0)
        .child(profile_row)
        .child(profile_note)
        .child_opt(notice)
        .child(eq_named_presets_section(s, t))
        .child(deck)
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

    // Both faders align at 0 dB; the preamp has extra room below zero, with the normal
    // attenuation range given most of the lower travel so the deeper range stays coarse.
    fn position(self, db: f32) -> f32 {
        let min_db = self.min_db();
        let db = db.clamp(min_db, 12.0);
        if db >= 0.0 {
            0.5 * (1.0 - db / 12.0)
        } else if min_db < EQ_PREAMP_NORMAL_MIN_DB {
            0.5 + 0.5 * preamp_lower_fraction(db)
        } else {
            0.5 * (1.0 + db / min_db)
        }
    }

    fn db_at(self, fraction: f32) -> f32 {
        let fraction = fraction.clamp(0.0, 1.0);
        if fraction <= 0.5 {
            12.0 * (1.0 - 2.0 * fraction)
        } else if self.min_db() < EQ_PREAMP_NORMAL_MIN_DB {
            preamp_db_from_lower_fraction(2.0 * fraction - 1.0)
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
    use std::sync::{Arc, Mutex};

    use lyra_core::{EqualizerMode, ParamFilterKind, Playback};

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
    fn crossfade_slider_note_wraps_within_row_at_compact_widths() {
        for width in [763.0_f32, 460.0, 360.0] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.go(Page::Settings);
            app.set_transition_mode(lyra_core::TransitionMode::crossfade(4.0, false));
            let mut rt = Runtime::new(app, crate::ui::view, (width, 2800.0), Env::default());
            rt.frame(0.0);
            for _ in 0..60 {
                rt.frame(0.02);
            }
            let elements = rt.elements();
            let elem = |key: &str| {
                elements
                    .iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("missing {key} at width {width}"))
            };
            let rect = |key: &str| elem(key).rect;
            let row = rect("crossfade-length-row");
            let note_el = elem("crossfade-length-note");
            let note = note_el.rect;
            let title = rect("crossfade-length-label");
            let controls = rect("crossfade-length-controls");
            let slider = rect("crossfade-length-slider");
            let min = rect("crossfade-min-label");
            let max = rect("crossfade-max-label");
            let value = rect("crossfade-value-label");
            let row_right = row[0] + row[2];
            let row_bottom = row[1] + row[3];
            for (name, r) in [
                ("title", title),
                ("note", note),
                ("controls", controls),
                ("slider", slider),
                ("min label", min),
                ("max label", max),
                ("value label", value),
            ] {
                assert!(
                    r[0] >= row[0] - 0.5
                        && r[0] + r[2] <= row_right + 0.5
                        && r[1] >= row[1] - 0.5
                        && r[1] + r[3] <= row_bottom + 0.5,
                    "{name} escapes crossfade row at width {width}: row={row:?} rect={r:?}"
                );
            }
            let overlaps = |a: [f32; 4], b: [f32; 4]| {
                a[0] < b[0] + b[2] - 0.5
                    && b[0] < a[0] + a[2] - 0.5
                    && a[1] < b[1] + b[3] - 0.5
                    && b[1] < a[1] + a[3] - 0.5
            };
            for (name, r) in [
                ("controls", controls),
                ("slider", slider),
                ("1 s label", min),
                ("12 s label", max),
                ("value label", value),
            ] {
                assert!(
                    !overlaps(note, r),
                    "crossfade note overlaps {name} at width {width}: note={note:?} other={r:?}"
                );
            }
            assert!(note_el.wrap, "crossfade note must wrap at width {width}");
            assert_eq!(elem("crossfade-length-slider").role, "slider");
            assert_eq!(
                elem("crossfade-length-slider").label,
                Some(tr!("sound.crossfade_length").to_string())
            );
        }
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
    #[test]
    fn parametric_equalizer_ui_edits_filters_and_imports_profiles() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();

        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2400.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.find("eq-mode-graphic").is_some());
        assert!(rt.find("eq-mode-parametric").is_some());
        assert!(rt.find("eq-param-add").is_none());

        rt.click("eq-mode-parametric");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.mode, EqualizerMode::Parametric);
        assert!(rt.find("eq-param-empty").is_some());
        assert!(rt.find("eq-param-add").is_some());
        assert!(rt.find("eq-param-graph").is_some());

        rt.click("eq-param-add");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.parametric.len(), 1);
        assert!(rt.find("eq-param-row-0").is_some());
        assert!(rt.find("eq-param-frequency").is_some());
        assert!(rt.find("eq-param-gain").is_some());
        assert!(rt.find("eq-param-q").is_some());
        assert!(rt.find("eq-param-enabled").is_some());
        assert!(rt.find("eq-param-remove").is_some());
        assert!(rt.find("eq-param-preamp").is_some());

        // Filter types can be switched; no-gain types hide the gain field.
        rt.click("eq-param-kind-low-pass");
        rt.frame(0.2);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().kind,
            ParamFilterKind::LowPass
        );
        assert!(rt.find("eq-param-gain").is_none());
        rt.click("eq-param-kind-low-shelf");
        rt.frame(0.2);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().kind,
            ParamFilterKind::LowShelf
        );
        assert!(rt.find("eq-param-gain").is_some());

        // Dragging the frequency slider updates the filter and commits on release.
        let rect = rt
            .presented("eq-param-frequency")
            .expect("frequency slider")
            .0;
        let y = rect[1] + rect[3] * 0.5;
        let middle = rect[0] + rect[2] * 0.5;
        rt.pointer_down(middle - 4.0, y);
        rt.pointer_move(middle, y);
        rt.frame(0.016);
        rt.pointer_up(middle, y);
        rt.frame(0.1);
        let frequency = rt.state.equalizer.parametric.get(0).unwrap().frequency;
        assert!(
            (frequency - 632.0).abs() <= 2.0,
            "log slider at half width should be about 632 Hz, got {frequency}"
        );

        // Keyboard stepping on Q and enabling/disabling the filter.
        rt.update(|s, tx| {
            tx.focus("eq-param-q", true);
            let _ = s;
        });
        rt.frame(0.05);
        rt.key(rune::KeyEvent {
            key: rune::Key::Right,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!(rt.state.equalizer.parametric.get(0).unwrap().q > 1.0);
        rt.click("eq-param-enabled");
        rt.frame(0.2);
        assert!(!rt.state.equalizer.parametric.get(0).unwrap().enabled);
        rt.click("eq-param-enabled");
        rt.frame(0.2);
        assert!(rt.state.equalizer.parametric.get(0).unwrap().enabled);

        // Adding and removing rows.
        rt.click("eq-param-add");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.parametric.len(), 2);
        rt.click("eq-param-row-0");
        rt.frame(0.1);
        assert_eq!(rt.state.eq_param_selected, 0);
        rt.click("eq-param-remove");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.parametric.len(), 1);

        // Pasting from the app clipboard imports a profile and reports its status.
        let board = rune::clipboard::memory();
        board.set_text("Preamp: -5 dB\nFilter 1: ON PK Fc 1500 Hz Gain 4 dB Q 2\n");
        rt.use_clipboard(&board);
        rt.click("eq-profile-paste");
        for _ in 0..6 {
            rt.frame(0.1);
        }
        assert_eq!(rt.state.equalizer.parametric.len(), 1);
        assert_eq!(rt.state.equalizer.preamp, -5.0);
        assert!(!rt.state.equalizer.auto_preamp);
        assert!(rt.find("eq-profile-notice").is_some());
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().frequency,
            1500.0
        );

        // File picker import through Rune's handle flow.
        rt.click("eq-profile-import");
        rt.frame(0.1);
        rt.resolve_file_dialog_handle(Some(rune::FileHandle::from_bytes(
            "profile.txt",
            b"Preamp: -2 dB\nFilter 1: ON HSC Fc 8000 Hz Gain 3 dB Q 0.7\n".to_vec(),
        )))
        .expect("resolve file picker");
        for _ in 0..6 {
            rt.frame(0.1);
        }
        assert_eq!(rt.state.equalizer.parametric.len(), 1);
        assert_eq!(rt.state.equalizer.preamp, -2.0);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().kind,
            ParamFilterKind::HighShelf
        );

        // Malformed clipboard text reports an error and leaves the filters untouched.
        board.set_text("this is not: a profile\n");
        rt.click("eq-profile-paste");
        for _ in 0..6 {
            rt.frame(0.1);
        }
        assert!(
            rt.state
                .eq_profile_notice
                .as_ref()
                .is_some_and(|(_, error)| *error)
        );
        assert_eq!(rt.state.equalizer.parametric.len(), 1);

        // Switching back keeps the 10-band editor and its preset picker.
        rt.click("eq-mode-graphic");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.mode, EqualizerMode::Graphic);
        assert!(rt.find("eq-fader-row").is_some());
        assert!(rt.find("eq-preset-btn").is_some());
    }

    #[test]
    fn stacked_boost_preamp_readout_and_takeover_stay_below_manual_minimum() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();
        app.set_equalizer_mode(EqualizerMode::Parametric);
        for _ in 0..3 {
            assert!(app.add_equalizer_filter());
        }
        for index in 0..3 {
            app.set_equalizer_filter_kind(index, ParamFilterKind::Peak);
            app.set_equalizer_filter_frequency_preview(index, 1_000.0);
            app.set_equalizer_filter_gain_preview(index, 24.0);
            app.set_equalizer_filter_q_preview(index, 1.0);
        }
        app.commit_equalizer_filter();
        app.set_equalizer_auto_preamp(true);
        let automatic = app.equalizer_preamp_db();
        assert!(
            automatic < lyra_core::EQ_PREAMP_MIN_DB,
            "stacked boosts need stronger attenuation than the manual minimum: {automatic}"
        );

        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2600.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);
        let readout = |rt: &Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("eq-preamp-value"))
                .and_then(|e| e.text)
                .expect("preamp readout")
        };
        assert_eq!(readout(&rt), super::format_db_signed(automatic));

        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(!rt.state.equalizer.auto_preamp);
        assert_eq!(rt.state.equalizer.preamp, automatic);
        assert_eq!(readout(&rt), super::format_db_signed(automatic));

        rt.update(|_, tx| tx.focus("eq-param-preamp", true));
        rt.frame(0.05);
        rt.key(rune::KeyEvent {
            key: rune::Key::Right,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
        assert!(
            rt.state.equalizer.preamp > automatic
                && rt.state.equalizer.preamp < lyra_core::EQ_PREAMP_MIN_DB,
            "stepping an inherited strong preamp jumped to {} from {automatic}",
            rt.state.equalizer.preamp
        );
        assert_eq!(
            readout(&rt),
            super::format_db_signed(rt.state.equalizer.preamp)
        );

        for db in [
            lyra_core::EQ_PREAMP_MAX_DB,
            0.0,
            -12.0,
            -24.0,
            -36.0,
            lyra_core::EQ_PREAMP_MIN_DB,
        ] {
            let fraction = super::preamp_slider_fraction(db);
            assert!(
                (super::preamp_db_from_slider_fraction(fraction, lyra_core::EQ_PREAMP_MIN_DB) - db)
                    .abs()
                    < 1e-4,
                "parametric slider mapping lost {db} dB"
            );
        }
        for db in [0.0, -12.0, -24.0, -36.0, lyra_core::EQ_PREAMP_MIN_DB] {
            let fraction = super::preamp_lower_fraction(db);
            assert!(
                (super::preamp_db_from_lower_fraction(fraction) - db).abs() < 1e-4,
                "graphic fader mapping lost {db} dB"
            );
        }
        assert_eq!(super::preamp_db_from_slider_fraction(0.0, -72.0), -72.0);
        assert!(super::preamp_db_from_slider_fraction(0.001, -72.0) < -71.0);
        // The extended lower range takes only a small share of travel; normal attenuation
        // keeps nearly all of its former precision.
        assert!(super::preamp_slider_fraction(-24.0) < 0.2);
        assert!(super::EqTarget::Preamp.position(-12.0) > 0.7);
    }

    #[test]
    fn parametric_preamp_only_is_visible_and_editable_without_filters() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.paste_equalizer_profile("Preamp: -5 dB\n");
        assert!(app.equalizer.parametric.is_empty());
        assert!(app.equalizer.enabled);
        assert!(!app.equalizer.auto_preamp);
        app.open_equalizer();

        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2400.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.find("eq-param-empty").is_some());
        assert!(rt.find("eq-param-editor").is_none());
        assert!(rt.find("eq-param-preamp").is_some());

        rt.update(|_, tx| tx.focus("eq-param-preamp", true));
        rt.frame(0.05);
        rt.key(rune::KeyEvent {
            key: rune::Key::Right,
            mods: rune::Mods::default(),
        });
        rt.frame(0.1);
        assert!(
            rt.state.equalizer.preamp > -5.0,
            "preamp-only slider did not step: {}",
            rt.state.equalizer.preamp
        );
        assert!(!rt.state.equalizer.auto_preamp);
        assert!(rt.state.equalizer.enabled);
        assert_eq!(rt.state.equalizer.mode, EqualizerMode::Parametric);
        assert!(rt.state.equalizer.parametric.is_empty());
    }

    #[test]
    fn parametric_filter_list_scroll_reaches_all_rows_in_small_modal() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();
        app.set_equalizer_mode(EqualizerMode::Parametric);
        for _ in 0..lyra_core::EQ_PARAM_MAX_FILTERS {
            assert!(app.add_equalizer_filter());
        }
        let mut rt = Runtime::new(app, crate::ui::view, (560.0, 520.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(
            rt.scroll_max_f64("eq-param-list")
                .is_some_and(|(_, max)| max > 20.0),
            "filter list needs its own scroll path"
        );
        for index in [0usize, 12, lyra_core::EQ_PARAM_MAX_FILTERS - 1] {
            let key = format!("eq-param-row-{index}");
            rt.update(|_, tx| {
                tx.scroll_into_view(key.clone());
                tx.instant();
                tx.focus(key.clone(), true);
            });
            for _ in 0..4 {
                rt.frame(0.02);
            }
            assert!(
                rt.elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key.as_str()))
                    .is_some_and(|e| e.focused),
                "{key} not reachable/focused"
            );
            let row = rt.presented(&key).expect("filter row presented").0;
            let list = rt.presented("eq-param-list").expect("filter list").0;
            assert!(
                row[1] >= list[1] - 1.0 && row[1] + row[3] <= list[1] + list[3] + 1.0,
                "{key} {row:?} clipped outside filter list {list:?}"
            );
        }
    }

    #[test]
    fn parametric_modal_scrolls_without_clipping_and_preserves_focus() {
        for (win_w, win_h, scale) in [
            (560.0_f32, 520.0_f32, 1.0_f32),
            (1280.0, 680.0, 1.0),
            (640.0, 340.0, 2.0),
            (280.0, 260.0, 2.0),
            (1280.0, 680.0, 2.0),
        ] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.open_equalizer();
            app.set_equalizer_mode(EqualizerMode::Parametric);
            assert!(app.add_equalizer_filter());
            let mut rt = Runtime::new(app, crate::ui::view, (win_w, win_h), Env::new(true, scale));
            rt.on_key = Some(crate::keys::on_key);
            rt.frame(0.0);
            for _ in 0..30 {
                rt.frame(0.02);
            }
            let sheet = rt.presented("eq-sheet").expect("eq-sheet").0;
            assert!(
                sheet[0] >= -0.5
                    && sheet[1] >= -0.5
                    && sheet[0] + sheet[2] <= win_w + 0.5
                    && sheet[1] + sheet[3] <= win_h + 0.5,
                "{win_w}x{win_h}@{scale}: sheet {sheet:?} spills outside window"
            );
            let scroll = rt.presented("eq-scroll").expect("eq-scroll").0;
            let max_y = rt.scroll_max_f64("eq-scroll").expect("eq-scroll max").1;
            assert!(
                max_y > 20.0,
                "{win_w}x{win_h}@{scale}: equalizer content must overflow into a real scroll path, max={max_y}"
            );
            assert_eq!(
                rt.scroll_offset_f64("eq-scroll")
                    .expect("eq-scroll offset")
                    .1,
                0.0
            );

            // Notched mouse-wheel scrolling moves the modal body down its real scroll path.
            let at = (scroll[0] + scroll[2] * 0.5, scroll[1] + scroll[3] * 0.5);
            rt.wheel_event(
                rune::WheelEvent::new(0.0, -120.0)
                    .at(at.0, at.1)
                    .precise(false)
                    .notch(true),
            );
            for _ in 0..20 {
                rt.frame(0.02);
            }
            let scrolled = rt
                .scroll_offset_f64("eq-scroll")
                .expect("eq-scroll offset")
                .1;
            assert!(
                scrolled > 0.0,
                "{win_w}x{win_h}@{scale}: wheel did not scroll the modal ({scrolled})"
            );

            // Every control can be reached by focus/reveal and stays focused while scrolling.
            for key in [
                "eq-switch",
                "eq-close",
                "eq-profile-import",
                "eq-profile-paste",
                "eq-param-add",
                "eq-reset",
                "eq-param-kind-peak",
                "eq-param-frequency",
                "eq-param-gain",
                "eq-param-q",
                "eq-param-preamp",
                "eq-param-remove",
                "eq-auto-preamp",
            ] {
                let in_header = matches!(key, "eq-switch" | "eq-close");
                rt.update(|_, tx| {
                    if !in_header {
                        tx.scroll_into_view(key);
                        tx.instant();
                    }
                    tx.focus(key, true);
                });
                for _ in 0..4 {
                    rt.frame(0.02);
                }
                let element = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("{win_w}x{win_h}@{scale}: missing {key}"));
                assert!(element.focused, "{win_w}x{win_h}@{scale}: {key} lost focus");
                let rect = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{win_w}x{win_h}@{scale}: {key} not presented"))
                    .0;
                let bounds = if in_header {
                    sheet
                } else {
                    rt.presented("eq-scroll").expect("eq-scroll").0
                };
                assert!(
                    rect[0] >= sheet[0] - 1.0
                        && rect[0] + rect[2] <= sheet[0] + sheet[2] + 1.0
                        && rect[1] >= bounds[1] - 1.0
                        && rect[1] + rect[3] <= bounds[1] + bounds[3] + 1.0,
                    "{win_w}x{win_h}@{scale}: {key} {rect:?} is clipped outside {bounds:?}"
                );
            }

            // Keyboard editing continues on the focused control after scrolling.
            rt.update(|_, tx| {
                tx.scroll_into_view("eq-param-gain");
                tx.instant();
                tx.focus("eq-param-gain", true);
            });
            rt.frame(0.05);
            let before = rt.state.equalizer.parametric.get(0).unwrap().gain;
            rt.wheel_event(
                rune::WheelEvent::new(0.0, -120.0)
                    .at(at.0, at.1)
                    .precise(false)
                    .notch(true),
            );
            for _ in 0..20 {
                rt.frame(0.02);
            }
            assert!(
                rt.elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some("eq-param-gain"))
                    .is_some_and(|e| e.focused),
                "{win_w}x{win_h}@{scale}: wheel scrolled focus away"
            );
            rt.key(rune::KeyEvent {
                key: rune::Key::Right,
                mods: rune::Mods::default(),
            });
            rt.frame(0.05);
            let after = rt.state.equalizer.parametric.get(0).unwrap().gain;
            assert_ne!(
                before, after,
                "{win_w}x{win_h}@{scale}: focused slider stopped responding after scroll"
            );
        }
    }

    #[test]
    fn graphic_modal_controls_fit_and_fader_strip_scrolls_in_ultra_narrow_modal() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();

        let (win_w, win_h, scale) = (280.0_f32, 260.0_f32, 2.0_f32);
        let mut rt = Runtime::new(app, crate::ui::view, (win_w, win_h), Env::new(true, scale));
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }
        let sheet = rt.presented("eq-sheet").expect("eq-sheet").0;
        assert!(
            sheet[0] >= -0.5
                && sheet[1] >= -0.5
                && sheet[0] + sheet[2] <= win_w + 0.5
                && sheet[1] + sheet[3] <= win_h + 0.5,
            "graphic sheet {sheet:?} spills outside {win_w}x{win_h}"
        );

        // Responsive preset controls stay inside the narrow sheet and remain reachable.
        for key in ["eq-preset-btn", "eq-reset"] {
            rt.update(|_, tx| {
                tx.scroll_into_view(key);
                tx.instant();
                tx.focus(key, true);
            });
            for _ in 0..4 {
                rt.frame(0.02);
            }
            assert!(
                rt.elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .is_some_and(|e| e.focused),
                "{key} not reachable/focused"
            );
            let rect = rt.presented(key).expect("preset control presented").0;
            let scroll = rt.presented("eq-scroll").expect("eq-scroll").0;
            assert!(
                rect[0] >= sheet[0] - 1.0
                    && rect[0] + rect[2] <= sheet[0] + sheet[2] + 1.0
                    && rect[1] >= scroll[1] - 1.0
                    && rect[1] + rect[3] <= scroll[1] + scroll[3] + 1.0,
                "{key} {rect:?} is clipped outside sheet/scroll {sheet:?} / {scroll:?}"
            );
        }

        // The fader strip has a real horizontal scroll path at this width.
        rt.update(|_, tx| {
            tx.scroll_into_view("eq-preamp");
            tx.instant();
            tx.focus("eq-preamp", true);
        });
        for _ in 0..4 {
            rt.frame(0.02);
        }
        let max_x = rt
            .scroll_max_f64("eq-fader-scroll")
            .expect("fader scroll range")
            .0;
        assert!(
            max_x > 20.0,
            "narrow graphic fader strip must overflow into horizontal scroll, max={max_x}"
        );
        let fader_vp = rt.presented("eq-fader-scroll").expect("fader viewport").0;
        let outer = rt.presented("eq-scroll").expect("eq-scroll").0;
        let top = fader_vp[1].max(outer[1]) + 4.0;
        let bottom = (fader_vp[1] + fader_vp[3]).min(outer[1] + outer[3]) - 4.0;
        assert!(
            bottom > top,
            "fader viewport is not visible inside the modal body"
        );
        let at = (fader_vp[0] + fader_vp[2] * 0.5, (top + bottom) * 0.5);
        rt.wheel_event(
            rune::WheelEvent::new(-120.0, 0.0)
                .at(at.0, at.1)
                .precise(false)
                .notch(true),
        );
        for _ in 0..20 {
            rt.frame(0.02);
        }
        let moved_x = rt
            .scroll_offset_f64("eq-fader-scroll")
            .expect("fader scroll offset")
            .0;
        assert!(
            moved_x > 0.0,
            "horizontal wheel did not move the fader strip ({moved_x})"
        );

        // Every fader can be revealed, focused and fully shown without clipping.
        let mut keys = vec!["eq-preamp".to_string()];
        for index in 0..lyra_core::EQ_BANDS_HZ.len() {
            keys.push(format!("eq-band-{index}"));
        }
        for key in keys {
            rt.update(|_, tx| {
                tx.scroll_into_view(key.clone());
                tx.instant();
                tx.focus(key.clone(), true);
            });
            for _ in 0..4 {
                rt.frame(0.02);
            }
            let element = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key.as_str()))
                .unwrap_or_else(|| panic!("missing {key}"));
            assert!(element.focused, "{key} lost focus");
            let rect = rt
                .presented(&key)
                .unwrap_or_else(|| panic!("{key} not presented"))
                .0;
            let viewport = rt.presented("eq-fader-scroll").expect("fader viewport").0;
            let body = rt.presented("eq-scroll").expect("eq-scroll").0;
            assert!(
                rect[0] >= viewport[0] - 1.0
                    && rect[0] + rect[2] <= viewport[0] + viewport[2] + 1.0
                    && rect[1] >= body[1] - 1.0
                    && rect[1] + rect[3] <= body[1] + body[3] + 1.0,
                "{key} {rect:?} clipped outside fader viewport {viewport:?} / body {body:?}"
            );
        }
    }

    fn type_text(rt: &mut Runtime<Lyra>, text: &str) {
        for ch in text.chars() {
            rt.key(rune::KeyEvent {
                key: rune::Key::Text(ch.to_string()),
                mods: rune::Mods::default(),
            });
        }
        rt.frame(0.05);
    }

    fn press_key(rt: &mut Runtime<Lyra>, key: rune::Key) {
        rt.key(rune::KeyEvent {
            key,
            mods: rune::Mods::default(),
        });
        rt.frame(0.05);
    }

    #[test]
    fn parametric_compact_rows_edit_values_precisely_and_toggle_kinds() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();
        app.set_equalizer_mode(EqualizerMode::Parametric);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2400.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);

        // The response graph and its gesture hint stay visible even before any filter exists.
        assert!(rt.find("eq-param-empty").is_some());
        assert!(rt.find("eq-param-graph").is_some());
        assert!(rt.find("eq-graph-hint").is_some());
        assert!(rt.find("eq-param-editor").is_none());

        rt.click("eq-param-add");
        rt.frame(0.2);
        for key in [
            "eq-param-row-0",
            "eq-param-toggle-0",
            "eq-param-row-0-kind",
            "eq-param-row-0-frequency",
            "eq-param-row-0-gain",
            "eq-param-row-0-q",
            "eq-param-row-0-remove",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }

        // Typing exact values into the compact row's cells updates and commits the filter.
        rt.update(|_, tx| tx.focus("eq-param-row-0-frequency", true));
        rt.frame(0.05);
        type_text(&mut rt, "250");
        press_key(&mut rt, rune::Key::Enter);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().frequency,
            250.0
        );

        rt.update(|_, tx| tx.focus("eq-param-row-0-gain", true));
        rt.frame(0.05);
        type_text(&mut rt, "-3.5");
        press_key(&mut rt, rune::Key::Enter);
        assert_eq!(rt.state.equalizer.parametric.get(0).unwrap().gain, -3.5);

        rt.update(|_, tx| tx.focus("eq-param-row-0-q", true));
        rt.frame(0.05);
        type_text(&mut rt, "2.25");
        press_key(&mut rt, rune::Key::Enter);
        assert_eq!(rt.state.equalizer.parametric.get(0).unwrap().q, 2.25);

        // Arrow keys nudge the same precise cells, and Escape restores a cancelled edit.
        rt.update(|_, tx| tx.focus("eq-param-row-0-frequency", true));
        rt.frame(0.05);
        press_key(&mut rt, rune::Key::Right);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().frequency,
            260.0
        );
        type_text(&mut rt, "9999");
        press_key(&mut rt, rune::Key::Escape);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().frequency,
            260.0
        );

        // Row toggle disables and re-enables the filter.
        rt.click("eq-param-toggle-0");
        rt.frame(0.15);
        assert!(!rt.state.equalizer.parametric.get(0).unwrap().enabled);
        rt.click("eq-param-toggle-0");
        rt.frame(0.15);
        assert!(rt.state.equalizer.parametric.get(0).unwrap().enabled);

        // Filter type chips select PK/LSQ/HSQ/LP/HP/Notch; no-gain kinds hide the gain cell.
        rt.click("eq-param-kind-high-pass");
        rt.frame(0.15);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().kind,
            ParamFilterKind::HighPass
        );
        assert!(rt.find("eq-param-row-0-gain").is_none());
        assert!(rt.find("eq-param-row-0-gain-empty").is_some());
        rt.click("eq-param-kind-high-shelf");
        rt.frame(0.15);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().kind,
            ParamFilterKind::HighShelf
        );
        assert!(rt.find("eq-param-row-0-gain").is_some());

        // Per-row remove empties the list while keeping the graph mounted.
        rt.click("eq-param-row-0-remove");
        rt.frame(0.2);
        assert!(rt.state.equalizer.parametric.is_empty());
        assert!(rt.find("eq-param-empty").is_some());
        assert!(rt.find("eq-param-graph").is_some());
    }

    #[test]
    fn parametric_named_presets_copy_apo_and_auto_suggestion() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();
        assert!(app.add_equalizer_filter());
        app.set_equalizer_filter_kind(0, ParamFilterKind::LowShelf);
        app.set_equalizer_filter_frequency_preview(0, 120.0);
        app.set_equalizer_filter_gain_preview(0, 5.0);
        app.set_equalizer_filter_q_preview(0, 0.7);
        app.commit_equalizer_filter();

        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2600.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        let board = rune::clipboard::memory();
        rt.use_clipboard(&board);
        rt.frame(0.0);
        rt.frame(0.5);

        // The automatic preamp suggestion is visible even while manual preamp is active.
        let suggestion = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("eq-preamp-suggestion"))
            .expect("preamp suggestion");
        let suggestion_db = lyra_core::parametric_auto_preamp_db(&rt.state.equalizer.parametric);
        let expected_suggestion = tr!(
            "sound.eq_auto_suggestion",
            db = super::format_db_signed(suggestion_db)
        )
        .to_string();
        assert_eq!(
            suggestion.label.as_deref(),
            Some(expected_suggestion.as_str())
        );
        rt.click("eq-auto-preamp");
        rt.frame(0.1);
        assert!(!rt.state.equalizer.auto_preamp);
        rt.click("eq-preamp-suggestion");
        rt.frame(0.1);
        assert!(rt.state.equalizer.auto_preamp);

        // With an active stream the visible suggestion follows its sample rate.
        rt.update(|s, _| {
            s.status.state = lyra_core::PlayerState::Playing;
            s.quality = Some(lyra_core::StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(48_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
        });
        rt.frame(0.1);
        let suggestion = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("eq-preamp-suggestion"))
            .expect("preamp suggestion");
        let active_db =
            lyra_core::parametric_auto_preamp_db_for_rate(&rt.state.equalizer.parametric, 48_000);
        let active_label = tr!(
            "sound.eq_auto_suggestion_rate",
            db = super::format_db_signed(active_db),
            rate = crate::ui::kit::format_khz(48_000)
        )
        .to_string();
        assert_eq!(suggestion.label.as_deref(), Some(active_label.as_str()));

        // Copy APO exports the effective preamp and every filter as Equalizer APO text.
        rt.click("eq-profile-copy");
        for _ in 0..4 {
            rt.frame(0.05);
        }
        let copied = board
            .text()
            .map(|text| text.as_str().to_owned())
            .expect("clipboard text");
        assert_eq!(copied, rt.state.export_equalizer_profile());
        assert!(copied.contains("Filter 1: ON LSC Fc 120 Hz Gain 5.0 dB Q 0.700"));
        assert!(
            rt.state
                .eq_profile_notice
                .as_ref()
                .is_some_and(|(_, error)| !*error)
        );

        // Named preset name field accepts spaces and saves, loads, and deletes.
        rt.update(|_, tx| tx.focus("eq-named-name", true));
        rt.frame(0.05);
        type_text(&mut rt, "Desk Bass");
        assert_eq!(rt.state.eq_preset_name, "Desk Bass");
        rt.click("eq-named-save");
        rt.frame(0.2);
        assert_eq!(rt.state.eq_named_presets.len(), 1);
        assert_eq!(rt.state.eq_named_presets[0].name, "Desk Bass");
        assert!(rt.find("eq-named-row-0").is_some());
        assert!(rt.find("eq-named-delete-0").is_some());

        rt.click("eq-param-add");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.parametric.len(), 2);
        rt.click("eq-named-row-0");
        rt.frame(0.2);
        assert_eq!(rt.state.equalizer.parametric.len(), 1);
        assert_eq!(
            rt.state.equalizer.parametric.get(0).unwrap().frequency,
            120.0
        );
        rt.click("eq-named-delete-0");
        rt.frame(0.2);
        assert!(rt.state.eq_named_presets.is_empty());
        assert!(rt.find("eq-named-empty").is_some());
    }

    #[test]
    fn parametric_numeric_draft_is_owned_and_preset_load_updates_text_model() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();
        app.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(app.add_equalizer_filter());
        app.eq_preset_name = "Desk Bass".into();
        assert!(app.save_named_eq_preset());
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2600.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);

        rt.update(|_, tx| tx.focus("eq-param-row-0-frequency", true));
        rt.frame(0.05);
        type_text(&mut rt, "440");
        assert_eq!(
            rt.state
                .eq_numeric_draft
                .as_ref()
                .map(|draft| draft.text.as_str()),
            Some("440")
        );
        rt.update(|s, _| s.reset_equalizer());
        rt.frame(0.1);
        assert!(rt.state.eq_numeric_draft.is_none());

        rt.update(|s, _| {
            assert!(s.add_equalizer_filter());
        });
        rt.frame(0.1);
        rt.update(|_, tx| tx.focus("eq-param-row-0-gain", true));
        rt.frame(0.05);
        type_text(&mut rt, "-2");
        assert!(rt.state.eq_numeric_draft.is_some());
        rt.update(|s, _| s.close_equalizer());
        rt.frame(0.1);
        assert!(rt.state.eq_numeric_draft.is_none());

        rt.update(|s, _| s.open_equalizer());
        rt.frame(0.1);
        rt.update(|_, tx| tx.focus("eq-named-name", true));
        rt.frame(0.05);
        type_text(&mut rt, "s");
        assert_eq!(rt.state.eq_preset_name, "Desk Basss");
        assert_eq!(rt.state.eq_preset_name_input.text, "Desk Basss");
        rt.click("eq-named-row-0");
        rt.frame(0.2);
        assert_eq!(rt.state.eq_preset_name, "Desk Bass");
        assert_eq!(rt.state.eq_preset_name_input.text, "Desk Bass");
    }

    #[test]
    fn parametric_compact_editor_fits_and_scrolls_in_narrow_and_zoomed_sheets() {
        for (win_w, win_h, scale) in [
            (280.0_f32, 260.0_f32, 2.0_f32),
            (560.0, 520.0, 1.0),
            (640.0, 340.0, 2.0),
        ] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.open_equalizer();
            app.set_equalizer_mode(EqualizerMode::Parametric);
            assert!(app.add_equalizer_filter());
            app.eq_preset_name = "Studio".into();
            assert!(app.save_named_eq_preset());
            let mut rt = Runtime::new(app, crate::ui::view, (win_w, win_h), Env::new(true, scale));
            rt.on_key = Some(crate::keys::on_key);
            rt.frame(0.0);
            for _ in 0..30 {
                rt.frame(0.02);
            }
            let sheet = rt.presented("eq-sheet").expect("eq-sheet").0;
            assert!(
                sheet[0] >= -0.5
                    && sheet[1] >= -0.5
                    && sheet[0] + sheet[2] <= win_w + 0.5
                    && sheet[1] + sheet[3] <= win_h + 0.5,
                "{win_w}x{win_h}@{scale}: sheet {sheet:?} spills outside window"
            );
            let max_y = rt.scroll_max_f64("eq-scroll").expect("eq-scroll max").1;
            assert!(
                max_y > 20.0,
                "{win_w}x{win_h}@{scale}: compact editor must scroll, max={max_y}"
            );
            for key in [
                "eq-preamp-suggestion",
                "eq-param-preamp",
                "eq-param-toggle-0",
                "eq-param-row-0-kind",
                "eq-param-row-0-frequency",
                "eq-param-row-0-gain",
                "eq-param-row-0-q",
                "eq-param-row-0-remove",
                "eq-named-name",
                "eq-named-save",
                "eq-named-row-0",
                "eq-named-delete-0",
                "eq-profile-copy",
                "eq-profile-import",
                "eq-profile-paste",
                "eq-param-add",
            ] {
                rt.update(|_, tx| {
                    tx.scroll_into_view(key);
                    tx.instant();
                    tx.focus(key, true);
                });
                for _ in 0..4 {
                    rt.frame(0.02);
                }
                let element = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("{win_w}x{win_h}@{scale}: missing {key}"));
                assert!(element.focused, "{win_w}x{win_h}@{scale}: {key} lost focus");
                let rect = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("{win_w}x{win_h}@{scale}: {key} not presented"))
                    .0;
                let scroll = rt.presented("eq-scroll").expect("eq-scroll").0;
                assert!(
                    rect[0] >= scroll[0] - 1.0
                        && rect[0] + rect[2] <= scroll[0] + scroll[2] + 1.0
                        && rect[1] >= scroll[1] - 1.0
                        && rect[1] + rect[3] <= scroll[1] + scroll[3] + 1.0,
                    "{win_w}x{win_h}@{scale}: {key} {rect:?} clipped outside {scroll:?}"
                );
            }
        }
    }

    #[derive(Default)]
    struct RecordingPlayback {
        inner: MockPlayback,
        applied: Mutex<Vec<lyra_core::EqualizerSettings>>,
    }

    impl RecordingPlayback {
        fn applied(&self) -> Vec<lyra_core::EqualizerSettings> {
            self.applied.lock().unwrap().clone()
        }
    }

    impl Playback for RecordingPlayback {
        fn play(
            &self,
            track: &lyra_core::Track,
            pref: lyra_core::PlaybackPref,
            start_ms: u64,
        ) -> lyra_core::Result<lyra_core::StreamQuality> {
            self.inner.play(track, pref, start_ms)
        }

        fn pause(&self) -> lyra_core::Result<()> {
            self.inner.pause()
        }

        fn resume(&self) -> lyra_core::Result<()> {
            self.inner.resume()
        }

        fn stop(&self) -> lyra_core::Result<()> {
            self.inner.stop()
        }

        fn seek(&self, position_ms: u64) -> lyra_core::Result<()> {
            self.inner.seek(position_ms)
        }

        fn set_volume(&self, volume: u8) -> lyra_core::Result<()> {
            self.inner.set_volume(volume)
        }

        fn status(&self) -> lyra_core::Result<lyra_core::PlayerStatus> {
            self.inner.status()
        }

        fn prefetch(
            &self,
            upcoming: &[lyra_core::Track],
            pref: lyra_core::PlaybackPref,
        ) -> lyra_core::Result<()> {
            self.inner.prefetch(upcoming, pref)
        }

        fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
            self.inner.lossless_status()
        }

        fn drm_sign_in(
            &self,
            apple_id: &str,
            password: &str,
        ) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_sign_in(apple_id, password)
        }

        fn drm_submit_code(&self, code: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_submit_code(code)
        }

        fn drm_sign_out(&self) -> lyra_core::Result<()> {
            self.inner.drm_sign_out()
        }

        fn set_credentials(&self, creds: &lyra_core::Credentials) -> lyra_core::Result<()> {
            self.inner.set_credentials(creds)
        }

        fn set_equalizer(&self, eq: &lyra_core::EqualizerSettings) -> lyra_core::Result<()> {
            self.applied.lock().unwrap().push(eq.clone());
            self.inner.set_equalizer(eq)
        }
    }

    #[test]
    fn numeric_escape_restores_disabled_equalizer_without_live_send() {
        let playback = Arc::new(RecordingPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(playback.clone()), Saved::default());
        app.sync = true;
        app.boot();
        app.open_equalizer();
        app.set_equalizer_mode(EqualizerMode::Parametric);
        assert!(app.add_equalizer_filter());
        app.set_equalizer_filter_frequency_preview(0, 250.0);
        app.set_equalizer_filter_gain_preview(0, -3.5);
        app.commit_equalizer_filter();
        app.set_equalizer_enabled(false);
        let original = app.equalizer.clone();
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2600.0), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(!rt.state.equalizer.enabled);
        let sent_before_edit = playback.applied().len();
        assert_eq!(playback.applied().last(), Some(&original));

        rt.update(|_, tx| tx.focus("eq-param-row-0-frequency", true));
        rt.frame(0.05);
        type_text(&mut rt, "9999");
        assert_eq!(
            rt.state
                .eq_numeric_draft
                .as_ref()
                .map(|draft| draft.text.as_str()),
            Some("9999")
        );
        assert_ne!(
            rt.state.equalizer.parametric.get(0).unwrap().frequency,
            original.parametric.get(0).unwrap().frequency
        );
        assert!(!rt.state.equalizer.enabled);
        assert_eq!(
            playback.applied().len(),
            sent_before_edit,
            "typing only previews the model"
        );

        press_key(&mut rt, rune::Key::Escape);
        assert!(rt.state.eq_numeric_draft.is_none());
        assert!(!rt.state.equalizer.enabled);
        assert_eq!(rt.state.equalizer, original);
        assert_eq!(
            playback.applied().len(),
            sent_before_edit,
            "Escape must not send a redundant live update"
        );
        assert_eq!(playback.applied().last(), Some(&original));
    }
}
