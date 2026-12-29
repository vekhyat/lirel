//! Asks for donations: the card at the top of Settings, the request after an update, and the UPI
//! code that both open.

use rune::{
    Align, AnimExt, Color, Curve, Easing, El, Gradient, Icon, Side, Spring, TextStyle, Transition,
    Tx, col, el, row,
};

use super::settings::{card_head, settings_card};
use crate::app::{Lyra, support::Stage};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, flex_col, ic, secondary_btn};

const BUY_ME_A_COFFEE: &str = "https://buymeacoffee.com/vekhyat";
const UPI_ID: &str = "vekhyat@ptaxis";
const UPI_NAME: &str = "Vekhyat Jain";

/// `qrencode -l M "upi://pay?pa=vekhyat@ptaxis&pn=Vekhyat%20Jain&cu=INR"`, as outlines so that no
/// seams show between its squares. Another UPI ID needs a new code.
static UPI_CODE: Icon = Icon {
    name: "upi-code",
    view: 33.0,
    body: "<path fill=\"currentColor\" d=\"M0 0H7V7H0ZM1 1V6H6V1ZM9 0H10V1H11V2H8V1H9ZM11 0H16V2H15V3H16V2H18V1H19V0H20V2H19V3 \
            H20V4H19V5H18V4H17V5H18V6H17V7H16V6H15V7H14V5H13V7H14V8H15V13H16V9H17V7H18V9H20V8H21 \
            V7H22V14H21V15H24V16H22V18H23V19H24V20H22V21H21V22H19V21H20V20H21V18H20V17H21V16H20 \
            V14H17V15H18V17H14V21H12V22H13V23H14V24H15V25H13V24H12V23H11V24H12V26H13V27H14V26H15 \
            V27H16V28H17V31H18V33H14V32H16V31H15V30H14V31H13V30H10V31H13V32H10V33H8V32H9V31H8V30 \
            H9V29H11V28H12V29H13V28H12V27H11V25H10V24H9V25H10V26H8V23H10V21H11V20H13V19H12V17H13 \
            V16H14V15H15V16H16V15H15V14H14V12H13V11H14V10H13V8H12V5H11V3H12V4H13V3H12V2H14V1H11Z \
            M17 0H18V1H17ZM21 0H22V1H21ZM22 1H23V0H24V1H25V2H23V3H22ZM26 0H33V7H26ZM27 1V6H32V1Z \
            M20 2H21V3H20ZM2 2H5V5H2ZM28 2H31V5H28ZM9 3H10V4H9ZM9 4V5H8V4ZM16 4H15V5H16ZM20 4H21 \
            V5H20ZM19 5H20V6H19ZM22 4H24V5H25V7H24V6H23V7H22ZM18 6H19V7H18ZM20 6H21V7H20ZM8 6H9 \
            V7H8ZM9 7H10V6H11V8H10V9H9ZM15 7H16V8H15ZM23 7H24V9H23ZM11 8H12V11H10V9H11ZM0 8H1V10 \
            H0ZM2 8H3V9H4V10H5V11H6V12H4V11H2ZM4 8H5V9H4ZM5 9H6V10H5ZM6 8H7V9H6ZM7 9H8V10H9V11 \
            H10V12H9V13H10V14H11V15H10V17H11V19H10V18H9V17H8V14H7V13H8V12H7V11H6V10H7ZM28 8H29V9 \
            H28ZM29 9H30V10H29ZM31 8H32V9H33V11H30V10H31ZM18 10H17V11H18ZM20 10H19V11H20ZM25 9 \
            H27V11H25ZM29 10V11H28V10ZM2 11V12H1V13H0V11ZM27 11H28V12H27ZM2 12H3V14H4V15H2V17H0 \
            V15H1V14H2ZM6 12H7V13H6ZM10 12H12V13H13V14H11V13H10ZM18 12H17V13H18ZM19 12V13H21V12Z \
            M23 11H24V12H23ZM24 12H25V14H24ZM27 12V13H28V14H27V15H26V12ZM31 12H33V15H31V14H32V13 \
            H31ZM31 13V14H30V15H28V14H29V13ZM4 13H5V14H4ZM5 14H7V15H5ZM12 15H13V16H12ZM12 16V17 \
            H11V16ZM20 16V17H19V16ZM24 16H28V17H27V18H28V19H27V20H28V21H27V22H26V20H25V19H26V17 \
            H25V19H24ZM2 17H3V18H2ZM3 16H5V17H3ZM6 16H7V17H6ZM7 17H8V19H6V18H7ZM31 16H33V23H32 \
            V24H33V25H31V23H30V22H29V20H28V19H29V17H31ZM3 18H5V19H6V20H7V21H5V22H4V21H3V20H4V19 \
            H3ZM0 18H1V20H0ZM8 19H10V20H8ZM17 18H18V19H17ZM31 19H30V21H31V22H32V21H31ZM19 19H20 \
            V20H19ZM24 20H25V23H24ZM7 21H8V23H6V22H7ZM14 21H16V22H14ZM22 21H23V24H22V26H20V25H19 \
            V24H18V25H19V27H20V28H21V27H23V30H24V32H25V33H23V31H22V29H21V30H19V31H18V28H17V27H18 \
            V26H16V25H17V23H18V22H19V23H20V24H21V22H22ZM17 21H18V22H17ZM27 22H29V23H28V24H30V25 \
            H31V26H29V27H30V28H29V29H31V31H29V32H28V30H27V29H26V32H25V30H24V27H23V26H24V25H23V24 \
            H27ZM0 22H1V23H0ZM1 23H2V22H3V24H1ZM1 24V25H0V24ZM3 24H4V23H5V25H3ZM15 23H16V24H15Z \
            M6 24H7V25H6ZM25 25V28H28V25ZM31 26H33V27H31ZM0 26H7V33H0ZM1 27V32H6V27ZM11 27V28H9 \
            V27ZM26 26H27V27H26ZM9 28V29H8V28ZM2 28H5V31H2ZM31 28H32V29H31ZM32 29H33V31H32Z \
            M19 31H22V33H21V32H20V33H19ZM31 31H32V32H33V33H31ZM26 32H28V33H26Z\"/>",
};
/// Points for each of the code's squares, a whole number to keep them sharp.
const SQUARE: f32 = 6.0;
const QUIET_ZONE: f32 = 16.0;
const CODE_SIZE: f32 = UPI_CODE.view * SQUARE + QUIET_ZONE * 2.0;
const SHEET_W: f32 = 380.0;
/// The letter leaves a margin in the smallest window, which is 560 by 520 pt.
const LETTER_W: f32 = 520.0;
const PURPLE: u32 = 0x6734BC;

/// Lyra's icon with a heart at its corner, once it is `hearted`.
fn emblem(size: f32, hearted: bool) -> El {
    let badge = (size * 0.46).round();
    let heart = el()
        .size(badge, badge)
        .radius(badge / 2.0)
        .center()
        .linear_gradient(
            2.6,
            [
                (0.0, Color::srgb(0xFF8A6B)),
                (0.5, Color::srgb(0xFF4F7B)),
                (1.0, Color::srgb(0xE0246F)),
            ],
        )
        .child(ic(&icons::HEART, badge * 0.66, Color::WHITE));
    let out = -(size * 0.09).round();
    el().size(size, size)
        .child(ic(&icons::LYRA, size, Color::WHITE))
        .child(
            heart
                .scale(if hearted { 1.0 } else { 0.0 })
                .scale_motion(Spring::new(0.5, 0.45).delay(HEART))
                .pin(None, None, Some(out), Some(out)),
        )
        .a11y_hidden()
}

fn ribbon(width: f32, height: f32, size: f32) -> El {
    el().size(width, height)
        .clip_rounded(0.0)
        .center_y()
        .a11y_hidden()
        .child(ic(&icons::RIBBON, size, Color::WHITE))
}

fn coffee_btn(key: &str) -> El {
    kit::pill_btn(
        key,
        Some(&icons::COFFEE),
        "Buy Me a Coffee",
        16.0,
        Color::srgb(0xFFDC43),
        Color::srgb(0x291705),
        Color::WHITE.alpha(0.24),
        Color::BLACK.alpha(0.12),
        None,
    )
    .h(38.0)
    .radius(10.0)
}

fn upi_btn(key: &str, fill: Color, ink: Color) -> El {
    kit::pill_btn(
        key,
        Some(&icons::SCAN_CODE),
        tr!("support.upi"),
        16.0,
        fill,
        ink,
        Color::BLACK.alpha(0.06),
        Color::BLACK.alpha(0.12),
        Some((1.0, Color::BLACK.alpha(0.12))),
    )
    .h(38.0)
    .radius(10.0)
    .on_press(|s: &mut Lyra| s.upi_open = !s.upi_open)
}

fn open_coffee(tx: &mut Tx) {
    let _ = crate::share::safe_open_url(tx, BUY_ME_A_COFFEE);
}

pub(super) fn card(t: Theme) -> El {
    let words =
        flex_col()
            .flex_basis(220.0)
            .child(card_head(tr!("support.title"), tr!("support.note"), t));
    let upi = upi_btn("support-upi", Color::srgb(PURPLE), Color::WHITE).h(34.0);
    let coffee = coffee_btn("support-coffee")
        .h(34.0)
        .on_press(|_: &mut Lyra, tx: &mut Tx| open_coffee(tx));
    settings_card("support", t).child(
        row()
            .w_full()
            .flex_wrap()
            .center_y()
            .gap(14.0)
            .child(emblem(40.0, true))
            .child(words)
            .child(row().flex_wrap().gap(8.0).child(upi).child(coffee)),
    )
}

/// Keep the white margin inside the code, independent of the surrounding layout.
fn upi_code(t: Theme) -> El {
    el().key("upi-code")
        .padding(QUIET_ZONE)
        .radius(16.0)
        .border(t.hair, Color::BLACK.alpha(0.12))
        .fill(Color::WHITE)
        .role("img")
        .label(tr!("support.upi_scan"))
        .child(ic(&UPI_CODE, UPI_CODE.view * SQUARE, Color::BLACK))
}

fn upi_details(t: Theme) -> El {
    let copy = secondary_btn("upi-copy", Some(&icons::COPY), tr!("support.upi_copy"), t)
        .w_full()
        .h(36.0)
        .radius(10.0)
        .on_press(|s: &mut Lyra, tx: &mut Tx| {
            tx.copy(UPI_ID);
            s.show_toast(tr!("support.upi_copied"));
        });
    col()
        .w_full()
        .gap(12.0)
        .items_center()
        .child(
            col()
                .gap(2.0)
                .items_center()
                .child(kit::label(UPI_NAME, theme::H3, t.text))
                .child(kit::label(UPI_ID, theme::BODY, t.text)),
        )
        .child(copy)
}

/// The code over Settings.
pub(super) fn upi_popover(t: Theme) -> El {
    // At 520 pt tall there is only room for the payee beside the code.
    let payee = col()
        .w(174.0)
        .items_center()
        .gap(16.0)
        .child(emblem(54.0, true))
        .child(kit::label(
            tr!("support.upi_scan"),
            theme::BODY_STRONG,
            t.text,
        ))
        .child(upi_details(t));
    kit::anchored_popover(
        row()
            .padding(16.0)
            .gap(16.0)
            .center_y()
            .child(upi_code(t))
            .child(payee),
        "upi-popover",
        Some(tr!("support.upi")),
        14.0,
        "support-upi".to_string(),
        Side::Bottom,
        Align::End,
        8.0,
        Some((0.06, 0.95)),
        t,
        |s| s.upi_open = false,
    )
}

const ENVELOPE_W: f32 = 348.0;
const ENVELOPE_H: f32 = 220.0;
/// From the fold to the tip of the flap.
const FLAP_H: f32 = 132.0;

/// What happens in turns, in seconds from when the envelope opens: its flap swings up, the letter
/// rises out of it, the envelope drops away while the letter grows to its size, and confetti flies
/// out from behind. assets/sounds/letter.mp3 goes with it.
const FLAP_TURN: f32 = 0.24;
const RISE: f32 = 0.5;
const RISE_TIME: f32 = 0.42;
const DROP: f32 = 0.8;
const DROP_TIME: f32 = 0.6;
const GROW: f32 = 0.84;
const CONFETTI: f32 = 1.12;
const HEART: f32 = 1.45;
/// How far the letter comes out before it grows.
const RISE_BY: f32 = 132.0;

/// Where something is before and after its turn.
fn moves(e: El, on: bool, from: [f32; 2], to: [f32; 2], anim: impl Into<rune::Anim>) -> El {
    let [x, y] = if on { to } else { from };
    e.offset(x, y).offset_motion(anim)
}

/// Falls in from above the window, a little askew, and settles.
fn lands(inner: El, stage: Stage, win_h: f32) -> El {
    let here = stage >= Stage::Here;
    let above = [0.0, -(win_h + ENVELOPE_H) / 2.0 - 40.0];
    moves(
        el().child(inner),
        here,
        above,
        [0.0, 0.0],
        Spring::new(0.42, 0.24),
    )
    .rotate(if here { 0.0 } else { -0.16 })
    .rotate_motion(Spring::new(0.62, 0.5))
}

/// Confetti in the colours of the ribbon. It waits behind the envelope, bursts to the sides of the
/// letter, sinks and is gone.
fn confetti(open: bool) -> El {
    const PIECES: usize = 46;
    const INKS: [u32; 5] = [0xFFCE63, 0xFF755B, 0xFC4092, 0xAC71FF, 0xFFF3B9];
    let pieces = (0..PIECES).map(|i| {
        // The golden ratio spreads the pieces evenly without a pattern that shows.
        let spread = (i as f32 * 0.618_034).fract();
        let side = if i % 2 == 0 { 1.0 } else { -1.0 };
        let angle = (spread - 0.62) * 2.3;
        let far = 330.0 + 150.0 * (i as f32 * 0.414_214).fract();
        let (w, h) = [(10.0, 10.0), (7.0, 15.0), (14.0, 7.0)][i % 3];
        let late = CONFETTI + 0.1 * (i as f32 * 0.732_051).fract();
        let piece = el()
            .size(w, h)
            .radius(if w == h { w / 2.0 } else { 2.0 })
            .fill(Color::srgb(INKS[i % INKS.len()]))
            .rotate(if open {
                side * (3.0 + 5.0 * spread)
            } else {
                0.0
            })
            .rotate_motion(Curve::tween(1.9, Easing::EASE_OUT).delay(late))
            // Unseen until its turn, and again at the end.
            .scale(if open { 0.0 } else { 1.0 })
            .scale_motion(Curve::tween(0.5, Easing::EASE_IN).delay(late + 1.15));
        let sinks = moves(
            el().child(piece),
            open,
            [0.0, 0.0],
            [0.0, 130.0],
            Curve::tween(1.7, Easing::EASE_IN).delay(late),
        );
        moves(
            el().child(sinks),
            open,
            [0.0, 0.0],
            [side * far * angle.cos(), far * angle.sin()],
            Curve::tween(1.1, Easing::ENTER).delay(late),
        )
        .scale(if open { 1.0 } else { 0.0 })
        .scale_motion(Curve::tween(0.12, Easing::EASE_OUT).delay(late))
    });
    el().key("ask-confetti")
        .children(pieces.map(|piece| kit::pin_fill(el()).center().child(piece)))
        .a11y_hidden()
}

fn envelope_part(icon: &'static Icon) -> El {
    ic(icon, ENVELOPE_W, Color::WHITE).pin(Some(0.0), Some(0.0), None, None)
}

/// What lies behind the letter, or in front of it.
fn envelope(key: &str, front: bool, stage: Stage, win_h: f32) -> El {
    let open = stage == Stage::Open;
    use std::f32::consts::FRAC_PI_2;
    // The flap is edge-on, and so not drawn, when one side of it takes over from the other.
    let flap = |y: f32, side: El| {
        el().size(ENVELOPE_W, FLAP_H)
            .child(side)
            .pin(Some(0.0), Some(y), None, None)
    };
    let parts = if front {
        let seal = el()
            .size(56.0, 56.0)
            .child(ic(&icons::LYRA, 56.0, Color::WHITE))
            .pin(
                Some((ENVELOPE_W - 56.0) / 2.0),
                Some(FLAP_H - 40.0),
                None,
                None,
            );
        [
            envelope_part(&icons::ENVELOPE_FRONT),
            flap(0.0, envelope_part(&icons::ENVELOPE_FLAP))
                .child(seal)
                .origin(0.5, 0.0)
                .rotate_x(if open { FRAC_PI_2 } else { 0.0 })
                .rotate_x_motion(Curve::tween(FLAP_TURN, Easing::EASE_IN)),
        ]
    } else {
        [
            flap(-FLAP_H, envelope_part(&icons::ENVELOPE_LINER))
                .origin(0.5, 1.0)
                .rotate_x(if open { 0.0 } else { -FRAC_PI_2 })
                .rotate_x_motion(Curve::tween(FLAP_TURN, Easing::EASE_OUT).delay(FLAP_TURN)),
            envelope_part(&icons::ENVELOPE_BACK),
        ]
    };
    // Down past the edge of the window, flap and all.
    let below = (win_h + ENVELOPE_H) / 2.0 + FLAP_H;
    let whole = moves(
        el().size(ENVELOPE_W, ENVELOPE_H).children(parts),
        open,
        [0.0, 0.0],
        [-30.0, below],
        Curve::tween(DROP_TIME, Easing::EASE_IN).delay(DROP),
    )
    .rotate(if open { -0.22 } else { 0.0 })
    .rotate_motion(Curve::tween(DROP_TIME, Easing::EASE_IN).delay(DROP));
    let (fade_in, fade_out) = theme::quick_fade();
    lands(whole, stage, win_h)
        .key(key)
        .transition(Transition::opacity())
        .transition_opacity_motion(fade_in, fade_out)
        .a11y_hidden()
}

/// Asks for a donation after an update, in a letter that comes out of an envelope.
pub(super) fn prompt(s: &Lyra, win_h: f32, app: Theme) -> El {
    // Paper and ink, light or dark as the app is.
    let hex = |dark, light| Color::srgb(if app.dark { dark } else { light });
    let (violet, pink) = (hex(0xB792FF, PURPLE), hex(0xFF7BA9, 0xE0246F));
    let mut t = Theme::resolve(app.dark, 1.0, s.accent);
    (t.hair, t.reduced_motion) = (app.hair, app.reduced_motion);
    t.text = hex(0xE9E1F2, 0x2E2440);
    t.glass.solid = true;
    t.glass.opaque = hex(0x231A31, 0xFFFAF0);
    let sheet = col().w(SHEET_W).items_center();
    let sheet = if s.upi_open {
        let done = kit::pill_btn(
            "ask-done",
            None,
            tr!("action.done"),
            16.0,
            Color::srgb(PURPLE),
            Color::WHITE,
            Color::WHITE.alpha(0.10),
            Color::BLACK.alpha(0.12),
            None,
        )
        .w_full()
        .h(36.0)
        .radius(10.0)
        .on_press(Lyra::close_support_prompt);
        sheet
            .py(20.0)
            .gap(12.0)
            .child(kit::label(tr!("support.upi_scan"), theme::H3, t.text))
            .child(upi_code(t))
            .child(
                col()
                    .w(CODE_SIZE)
                    .gap(8.0)
                    .child(upi_details(t))
                    .child(done),
            )
    } else {
        // The smallest window is 520 pt tall. Others have room for a larger letter.
        let roomy = win_h >= 700.0;
        let (art_h, icon, text, gap) = if roomy {
            (
                112.0,
                76.0,
                TextStyle {
                    size: 14.5,
                    ..theme::BODY
                }
                .lh(22.0),
                14.0,
            )
        } else {
            (54.0, 44.0, theme::BODY.lh(19.0), 8.0)
        };
        let sky = hex(0x5B3585, 0xCDA6FF);
        let art = el()
            .w_full()
            .h(art_h)
            .linear_gradient(std::f32::consts::PI, [(0.0, sky), (1.0, sky.alpha(0.0))])
            .child(ribbon(LETTER_W, art_h, LETTER_W))
            .child(kit::pin_fill(el()).center().child(emblem(
                icon,
                app.reduced_motion || s.support_stage() == Stage::Open,
            )));
        let headline = kit::label(tr!("support.ask"), theme::LETTER_TITLE, t.text).text_gradient(
            Gradient::linear(std::f32::consts::FRAC_PI_2, [(0.0, violet), (1.0, pink)]),
        );
        let paragraph = |words| kit::label_wrap(words, text, t.text);
        let words = col()
            .w_full()
            .gap(gap)
            .child(paragraph(tr!("support.letter_story")))
            .child(paragraph(tr!("support.letter_time")))
            .child(paragraph(tr!("support.letter_ask")))
            .child(
                col()
                    .child(kit::label(tr!("support.letter_thanks"), text, t.text))
                    .child(kit::label(
                        tr!("support.letter_name"),
                        theme::SIGNATURE,
                        violet,
                    )),
            );
        let buttons = row()
            .w_full()
            .gap(9.0)
            .child(upi_btn("ask-upi", Color::srgb(PURPLE), Color::WHITE).grow(1.0))
            .child(
                coffee_btn("ask-coffee")
                    .grow(1.0)
                    .on_press(|s: &mut Lyra, tx: &mut Tx| {
                        open_coffee(tx);
                        s.close_support_prompt();
                    }),
            )
            .child(
                secondary_btn("ask-later", None, tr!("support.later"), t)
                    .h(38.0)
                    .fill(Color::TRANSPARENT)
                    .border(0.0, Color::TRANSPARENT)
                    .on_press(Lyra::close_support_prompt),
            );
        sheet.w(LETTER_W).child(art).child(headline).child(
            col()
                .w_full()
                .px(if roomy { 34.0 } else { 26.0 })
                .pt(gap)
                .pb(if roomy { 24.0 } else { 16.0 })
                .gap(gap * 1.7)
                .child(words)
                .child(buttons),
        )
    };
    let title = if s.upi_open {
        tr!("support.upi_scan")
    } else {
        tr!("support.ask")
    };
    let letter = kit::modal_panel(
        sheet,
        "ask-sheet",
        title,
        win_h,
        t,
        Lyra::close_support_prompt,
    );
    let layers = if t.reduced_motion {
        vec![letter]
    } else {
        let stage = s.support_stage();
        let open = stage == Stage::Open;
        // Small enough to lie inside the envelope.
        let letter = letter
            .scale(if open { 1.0 } else { 0.33 })
            .scale_motion(Spring::new(0.6, 0.2).delay(GROW));
        let back = moves(
            el().child(letter),
            open,
            [0.0, 0.0],
            [0.0, RISE_BY],
            Spring::new(0.6, 0.1).delay(GROW),
        );
        let out = moves(
            el().child(back),
            open,
            [0.0, 0.0],
            [0.0, -RISE_BY],
            Curve::tween(RISE_TIME, Easing::EASE_OUT).delay(RISE),
        );
        vec![
            confetti(open),
            envelope("ask-envelope", false, stage, win_h),
            lands(out, stage, win_h),
            envelope("ask-envelope-front", true, stage, win_h),
        ]
    };
    kit::modal_layers("ask-overlay", "ask-scrim", layers, app)
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use crate::app::{Lyra, Page, Saved};
    use crate::backend::Backend;

    #[test]
    fn the_upi_code_opens_from_settings_and_closes_with_them() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.find("support-coffee").is_some());
        assert!(rt.find("upi-popover").is_none());

        rt.click("support-upi");
        rt.frame(0.5);
        assert!(rt.find("upi-code").is_some());
        rt.click("upi-copy");
        rt.frame(0.2);
        assert!(rt.state.toast.is_some());

        rt.update(|s, _| s.go(Page::Home));
        rt.frame(0.5);
        assert!(!rt.state.upi_open);
    }

    #[test]
    fn an_update_asks_once_and_later_closes_it() {
        let updated = Saved {
            last_version: Some("0.0.1".into()),
            ..Saved::default()
        };
        let mut app = Lyra::new(Backend::mock(), updated);
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, crate::ui::view, (560.0, 520.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.state.has_open_modal());
        rt.update(|s, _| s.unseal_support_prompt());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.1);
        }
        // All of it fits the smallest window, first the letter and then the code.
        for key in ["ask-upi", "ask-coffee", "ask-later"] {
            let [x, y, w, h] = rt.presented(key).unwrap().0;
            assert!(
                x >= 20.0 && x + w <= 540.0 && y + h <= 496.0,
                "{key}: {x} {y} {w} {h}"
            );
        }
        rt.click("ask-upi");
        rt.frame(0.5);
        assert!(rt.find("upi-popover").is_none(), "the code is in the sheet");
        for key in ["upi-code", "upi-copy", "ask-done"] {
            let [_, y, _, h] = rt.presented(key).unwrap().0;
            assert!(y >= 0.0 && y + h <= 520.0, "{key}");
        }
        rt.click("ask-done");
        rt.frame(0.5);
        assert!(!rt.state.has_open_modal());

        let first = Lyra::new(Backend::mock(), Saved::default());
        assert!(!first.has_open_modal());
    }
}
