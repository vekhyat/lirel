//! The window shell: content fills the window and scrolls under floating Liquid Glass chrome
//! (inset sidebar, back/forward capsules, player capsule, lyrics/queue inspector).

pub mod add_playlist;
pub(crate) mod artist;
mod automix;
mod browse;
pub mod caption;
#[cfg(test)]
mod continuity_tests;
mod delete_playlist;
mod downloads;
mod duplicates;
pub mod first_run;
pub mod font_menu;
mod info;
mod kit;
pub(crate) mod library;
pub mod lyrics;
pub mod lyrics_options;
pub(crate) mod marquee;
pub mod menu;
pub mod mini;
pub mod new_playlist;
mod pages;
mod player;
mod playlists;
mod radio;
mod scrobble;
mod settings;
mod smart_playlist;
mod sound;
mod support;
pub(crate) mod videos;

use std::hash::{Hash, Hasher};

use rune::{
    Align, Color, Cursor, Curve, Cx, Easing, El, Side, Transition, col, el, memo, row, text,
};

use crate::app::gestures::Surface;
use crate::app::{LibTab, Lyra, Page, Panel, SidebarLogo};
use crate::i18n;
use crate::icons;
use crate::theme::{self, Theme};
use kit::{ChildOpt, Tint, button_box, glass, glass_btn, ic, icon_btn, pin_fill};

pub const SIDEBAR_W: f32 = 228.0;
pub const INSET: f32 = 10.0;
pub const TOP: f32 = 52.0;
pub const BAR_H: f32 = 60.0;
pub const PANEL_R: f32 = 18.0;
pub const INSPECTOR_W: f32 = 320.0;
pub const SIDEBAR_OVERLAY_W: f32 = 740.0;
pub const BOTTOM_CLEAR: f32 = BAR_H + INSET * 2.0 + 48.0;

pub fn inspector_width(win_w: f32, sidebar_docked: bool) -> f32 {
    let frac = if sidebar_docked && win_w < 920.0 {
        0.36
    } else {
        0.45
    };
    (win_w * frac)
        .clamp(240.0, INSPECTOR_W)
        .min((win_w - INSET * 2.0).max(200.0))
}

struct ShellLayout {
    sidebar_w: f32,
    lead: f32,
    bar_lead: f32,
    overlay_mode: bool,
    sidebar_visible: bool,
    sidebar_docked: bool,
}

fn shell_layout(width: f32, open: bool, overlay_open: bool) -> ShellLayout {
    let overlay_mode = width < SIDEBAR_OVERLAY_W;
    let sidebar_w = if overlay_mode {
        220.0f32.min((width - INSET * 2.0).max(166.0))
    } else {
        (width * 0.24).clamp(166.0, SIDEBAR_W)
    };
    let sidebar_visible = if overlay_mode { overlay_open } else { open };
    let sidebar_docked = !overlay_mode && open;
    let lead = if sidebar_docked {
        INSET + sidebar_w
    } else {
        0.0
    };
    let bar_lead = if width - lead < 820.0 { 0.0 } else { lead };
    ShellLayout {
        sidebar_w,
        lead,
        bar_lead,
        overlay_mode,
        sidebar_visible,
        sidebar_docked,
    }
}

pub fn view(s: &Lyra, cx: &mut Cx<Lyra>) -> El {
    cx.zoom(s.zoom_scale());
    s.system_reduced_motion.set(cx.system_reduced_motion());
    if s.reduce_motion {
        cx.reduced_motion(true);
    }
    let dark = s.appearance.is_dark(cx.system_dark());
    let mut t = s.active_theme(dark, cx.env().scale);
    if s.reduce_transparency || cx.system_reduced_transparency() {
        t = t.solid_chrome();
    }
    t.reduced_motion = cx.is_reduced_motion();
    t.glass_plain = !s.mini.active
        && ((s.fullscreen && !s.fullscreen_landed) || (!s.fullscreen && !s.fullscreen_departed));
    cx.focus_ring(2.0, 2.0, t.accent.alpha(0.60));
    if s.focus_preview {
        cx.force_focus_rings();
    }
    let (w, h) = cx.window_size();
    let size = (w, h);
    let scale = cx.env().scale;
    let language = i18n::revision();
    let size_changed = s.window_size.replace(size) != size;
    let scale_changed = s.ui_scale.replace(scale).to_bits() != scale.to_bits();
    let language_changed = s.window_language.replace(language) != language;
    if size_changed || scale_changed || language_changed {
        s.lyrics_prep.set(true);
    }
    let insets = frame_insets(s, cx);
    let chrome_lead = leading_inset(insets.leading, cx.titlebar_inset());
    // Rune drew its own frame for this window (`Titlebar::own_frame`, or a compositor that draws
    // none), not the desktop's titlebar. On KDE Plasma, Breeze buttons stand in for Rune's
    // (`Titlebar::controls(false)` zeroes its insets).
    let own_frame = insets.height > 0.0;
    let breeze_frame = s.frame_launch.kde && own_frame;
    let breeze = breeze_frame && !s.mini.active && !cx.is_full_screen();
    let maximized = cx.is_maximized();
    let shown = caption::shown(cx.window_actions());
    // Room the window's buttons take at the trailing edge of the top bar and of full-screen Now
    // Playing's.
    let (top_trail, chrome_trail) = if breeze {
        (
            caption::width(caption::Place::TopBar, shown.len()),
            caption::width(caption::Place::NowPlaying, shown.len()),
        )
    } else {
        (insets.trailing, insets.trailing)
    };
    let caption = |place: caption::Place, backdrop: bool| {
        breeze.then(|| {
            let t = if place == caption::Place::NowPlaying {
                // Full-screen Now Playing's chrome is always the dark glass (`fs_top_bar`).
                kit::over_art(s, t)
            } else {
                t
            };
            caption::buttons(s, place, &shown, maximized, backdrop, t)
        })
    };

    let root = el()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.bg)
        // Use a rectangular clip rather than `clip_rounded(0.0)`: raised chrome
        // children reopen ancestor rounded-clip layers, which would isolate
        // their `backdrop_blur` from the window content behind them.
        .clip_soft(0.0)
        .on_button(|s: &mut Lyra, button, _| crate::keys::on_button(s, button));
    if s.mini.active {
        cx.set_titlebar(rune::Titlebar::new(28.0).controls(false));
        return overlays(root.child(mini::view(s, w, h, t)), s, w, h, false, false, t);
    }
    cx.set_titlebar(rune::Titlebar::new(TOP).controls(!breeze_frame));
    if first_run::shows(s) {
        let root = root.child(first_run::view(s, t)).child(
            el().key("drag")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(TOP)
                .window_drag(),
        );
        return with_caption(root, caption(caption::Place::TopBar, false));
    }
    if s.fullscreen {
        // Full-screen Now Playing always paints a dark blurred artwork backdrop.
        cx.caption_color(Color::WHITE);
        if s.fullscreen_covered {
            let fs = player::fullscreen(s, w, h, chrome_lead, chrome_trail, cx.env().scale, t);
            return with_caption(
                overlays(root.child(fs), s, w, h, false, false, t),
                caption(caption::Place::NowPlaying, false),
            );
        }
    }

    let sh = shell_layout(w, s.sidebar_open, s.sidebar_overlay);
    let show_inspector = s.panel != Panel::None && !(sh.overlay_mode && sh.sidebar_visible);
    let panel_w = if show_inspector {
        inspector_width(w, sh.sidebar_docked)
    } else {
        0.0
    };
    let content = kit::pulled(pin_fill(el().key("content")), s, Surface::History, 52.0, t)
        .on_wheel(Surface::History.wheel());
    // Rune can replace the root fill with a render-target clear. On Windows the clear can
    // appear black during scrolling, so paint the canvas underneath the moving page too.
    #[cfg(windows)]
    let content = content.fill(t.bg);
    let row_dragging = s.row_drag.is_some();
    // Under the full-screen wash the shell stays in normal order so the wash paints over
    // every part of it; raised chrome would otherwise show through while closing.
    let shell_flat = s.fullscreen || !s.fullscreen_departed;
    let raise_shell = |el: El| if shell_flat { el } else { el.raise() };
    let mut top_bar = raise_shell(top_controls(s, w, &sh, panel_w, chrome_lead, t));
    let mut drag_strip = el()
        .key("drag")
        .pin(Some(sh.lead), Some(0.0), Some(0.0), None)
        .h(TOP)
        .motion(theme::GLIDE)
        .window_drag();
    if row_dragging || s.fullscreen {
        top_bar = top_bar.inert();
        drag_strip = drag_strip.inert();
    }
    // Under the Apple-style play bar, the side panel runs full height whenever the remaining
    // space between sidebar and panel still fits the bar's output/panel toggles.
    let bar_trail = if show_inspector
        && s.playbar_style == crate::app::PlaybarStyle::MacOs
        && w - sh.bar_lead - (panel_w + INSET) - INSET * 2.0 >= player::MACOS_BAR_MIN_W
    {
        INSET + panel_w
    } else {
        0.0
    };
    // Lift the gap mask along with the glass so page flights stay behind both. The shade of
    // the narrow-window sidebar darkens it with the page.
    let mut bottom_mask =
        raise_shell(player::floating_bottom_mask(sh.bar_lead, bar_trail, t).motion(theme::GLIDE));
    if row_dragging || s.fullscreen {
        bottom_mask = bottom_mask.inert();
    }
    let page = content
        // The fullscreen wash fades over the page until it covers it.
        .mount_whole()
        .transition(Transition::none())
        .motion(theme::GLIDE)
        .child(pages::page(
            s,
            w - sh.lead,
            sh.lead,
            sh.sidebar_docked,
            panel_w,
            own_frame,
            t,
        ));
    let page = if s.fullscreen { page.inert() } else { page };
    let mut root = root
        .child(page)
        .child(drag_strip)
        // Floating Liquid Glass chrome stays raised above `content` so Rune's
        // shared-element artwork flights (which lift above normal siblings in
        // tree order) glide underneath the bar, sidebar, controls and inspector.
        .child(top_bar)
        .child(bottom_mask);
    if sh.overlay_mode && sh.sidebar_visible {
        let (fade_in, fade_out) = theme::quick_fade();
        let sb_right = INSET + sh.sidebar_w;
        let sb_bottom = if sh.bar_lead == 0.0 {
            player::bar_clear_bottom(s.playbar_style)
        } else {
            INSET
        };
        let dismiss = |key: &str, area: El| {
            let area = area
                .key(key)
                .transition(Transition::none())
                .on_press(|s: &mut Lyra| s.sidebar_overlay = false);
            let area = if shell_flat { area } else { area.raise() };
            if s.fullscreen { area.inert() } else { area }
        };
        let scrim = pin_fill(el().key("sidebar-scrim-fill"))
            .fill(Color::BLACK.alpha(0.32))
            .transition(Transition::opacity())
            .transition_opacity_motion(fade_in, fade_out)
            .a11y_hidden();
        let scrim = if shell_flat { scrim } else { scrim.raise() };
        root = root
            .child(if s.fullscreen { scrim.inert() } else { scrim })
            // Four non-overlapping hitboxes framing the floating sidebar so every darkened
            // pixel outside the sidebar and play bar dismisses the overlay without placing an
            // interactive target underneath the sidebar or the top-left window traffic lights.
            .child(dismiss(
                "sidebar-scrim",
                el().pin(Some(sb_right), Some(0.0), Some(0.0), Some(0.0)),
            ))
            .child(dismiss(
                "sidebar-scrim-top",
                el().pin(Some(0.0), Some(0.0), None, None)
                    .w(sb_right)
                    .h(INSET),
            ))
            .child(dismiss(
                "sidebar-scrim-left",
                el().pin(Some(0.0), Some(INSET), None, Some(sb_bottom))
                    .w(INSET),
            ))
            .child(dismiss(
                "sidebar-scrim-bottom",
                el().pin(Some(0.0), None, None, Some(0.0))
                    .w(sb_right)
                    .h(sb_bottom),
            ));
    }
    if sh.sidebar_visible {
        let ver = sidebar_version(
            s,
            chrome_lead,
            sh.sidebar_w,
            sh.overlay_mode,
            sh.bar_lead == 0.0,
            t,
        );
        let sidebar = memo("sidebar", ver, || {
            let content = sidebar(
                s,
                chrome_lead,
                sh.sidebar_w,
                sh.overlay_mode,
                sh.bar_lead == 0.0,
                t,
            );
            kit::pulled(content, s, Surface::Sidebar, 56.0, t).on_wheel(Surface::Sidebar.wheel())
        });
        let sidebar = raise_shell(sidebar);
        root = root.child(if s.fullscreen {
            sidebar.inert()
        } else {
            sidebar
        });
    }
    let panel_full_height = bar_trail > 0.0;
    let bar_w = w - sh.bar_lead - bar_trail - INSET * 2.0;
    let bar_has_quality = match s.playbar_style {
        crate::app::PlaybarStyle::Floating => bar_w >= 720.0,
        crate::app::PlaybarStyle::MacOs => bar_w >= player::MACOS_QUALITY_MIN_W,
    };
    // The window buttons' glass, where they sit over the page rather than over the sidebar's or
    // the inspector's glass. Rune draws its own buttons over the whole view.
    let round_glass = |room: f32, leading: bool| {
        let over_glass = if leading {
            sh.sidebar_visible
        } else {
            show_inspector
        };
        (cfg!(target_os = "linux") && own_frame && !breeze && room > 0.0 && !over_glass)
            .then(|| raise_shell(caption::round_backdrop(s, room, leading, t)))
    };
    let play_bar = player::bar(s, sh.bar_lead, bar_trail, bar_w, t)
        .wheel_scrolls("scroll")
        .on_wheel(Surface::Player.wheel());
    let mut play_bar = raise_shell(play_bar);
    if row_dragging || s.fullscreen {
        play_bar = play_bar.inert();
    }
    root = root
        .child_opt(show_inspector.then(|| {
            let inspector = player::inspector(s, panel_w, top_trail, panel_full_height, t)
                .on_wheel(Surface::Inspector.wheel());
            let inspector = raise_shell(inspector);
            if s.fullscreen {
                inspector.inert()
            } else {
                inspector
            }
        }))
        // The panel changes height while the capsule changes width. Keep its controls exposed.
        .child(play_bar)
        .child_opt(round_glass(insets.leading, true))
        .child_opt(round_glass(insets.trailing, false));
    let fullscreen = player::fullscreen(s, w, h, chrome_lead, chrome_trail, cx.env().scale, t);
    let root = root.child(fullscreen);
    if s.fullscreen {
        return with_caption(
            overlays(root, s, w, h, false, false, t),
            caption(caption::Place::NowPlaying, false),
        );
    }
    with_caption(
        overlays(root, s, w, h, bar_has_quality, sh.sidebar_docked, t),
        caption(caption::Place::TopBar, !show_inspector),
    )
}

/// What the window's own controls take of the top bar, or what a headless scene previews
/// (`Lyra::frame_preview`).
fn frame_insets(s: &Lyra, cx: &Cx<Lyra>) -> rune::ChromeInsets {
    let mut insets = cx.chrome_insets();
    if let Some(trailing) = s.frame_preview {
        insets.trailing = trailing;
        insets.height = TOP;
    }
    insets
}

/// Breeze window buttons over everything else, as Rune draws its own caption buttons.
fn with_caption(root: El, caption: Option<El>) -> El {
    match caption {
        Some(buttons) => root.child(buttons.raise()),
        None => root,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SidebarArt {
    library: (u64, u64),
    artwork: u64,
    count: usize,
    signature: u64,
}

fn sidebar_playlist_signature(s: &Lyra) -> Option<u64> {
    let list = s.lib_playlists.ready()?;
    let library = (
        s.lib_view_cache.borrow().generation(),
        s.playlist_order_cache.borrow().revision,
    );
    let artwork = s.art.revision();
    if let Some(last) = s.sidebar_art.get()
        && last.library == library
        && last.artwork == artwork
        && last.count == list.len()
    {
        return Some(last.signature);
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for p in list {
        (
            &p.id,
            &p.title,
            p.is_library,
            p.artwork.as_ref().map(|a| (&a.url_template, &a.bg_color)),
            s.art.get(p.artwork.as_ref()).map(|a| a.px.size()),
        )
            .hash(&mut hash);
    }
    let signature = hash.finish();
    s.sidebar_art.set(Some(SidebarArt {
        library,
        artwork,
        count: list.len(),
        signature,
    }));
    Some(signature)
}

fn sidebar_version(
    s: &Lyra,
    leading: f32,
    width: f32,
    overlay: bool,
    above_bar: bool,
    t: Theme,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    i18n::revision().hash(&mut h);
    let sidebar_pull = if t.reduced_motion {
        0.0_f32
    } else {
        let dx = s.gestures.pull(Surface::Sidebar);
        if dx < 0.0 { dx } else { 0.0 }
    };
    sidebar_pull.to_bits().hash(&mut h);
    (
        leading.to_bits(),
        width.to_bits(),
        overlay,
        above_bar,
        t.dark,
        t.hair.to_bits(),
        t.glass.solid,
        t.reduced_motion,
        s.accent,
        s.custom_theme.as_deref(),
        s.sidebar_logo as u8,
        s.playbar_style as u8,
    )
        .hash(&mut h);
    (
        kit::color_bits(t.bg),
        kit::color_bits(t.text),
        kit::color_bits(t.accent),
        kit::color_bits(t.accent_text),
        kit::color_bits(t.glass.panel),
        kit::color_bits(t.glass.opaque),
        kit::color_bits(t.glass.sel),
        t.glass_plain && !overlay,
    )
        .hash(&mut h);
    let inline_ghost = s.inline_completion_suffix();
    // Detail pages have no selected sidebar row. Moving between them preserves the same menu.
    match &s.page {
        Page::Album(_) | Page::Artist(_) | Page::Genre(_) => None,
        page => Some(std::mem::discriminant(page)),
    }
    .hash(&mut h);
    match &s.page {
        Page::Library(tab) => std::mem::discriminant(tab).hash(&mut h),
        Page::Playlist(id) | Page::SmartPlaylist(id) => id.hash(&mut h),
        _ => {}
    }
    (
        &s.smart_playlists,
        &s.pinned_playlists,
        s.pin_revision,
        s.playlist_folder_revision(),
        &s.playlist_order,
        sidebar_playlist_signature(s),
    )
        .hash(&mut h);
    (
        &s.query,
        s.search_focused,
        inline_ghost.as_deref(),
        s.playlist_menu.as_ref().map(|m| (&m.id, &m.anchor)),
        s.playlist_drag
            .as_ref()
            .filter(|d| playlists::is_drag_armed(d))
            .map(|d| (&d.id, d.origin, d.applied, d.dy.to_bits())),
    )
        .hash(&mut h);
    h.finish()
}

/// Writes `parts` joined into a stack buffer so virtual row keys avoid per-row heap work.
pub(super) fn emit_key(parts: &[&str], emit: &mut dyn FnMut(&str)) {
    let mut bytes = [0u8; 128];
    let mut len = 0;
    for part in parts {
        if part.len() > bytes.len() - len {
            emit(&parts.concat());
            return;
        }
        bytes[len..len + part.len()].copy_from_slice(part.as_bytes());
        len += part.len();
    }
    emit(std::str::from_utf8(&bytes[..len]).expect("concatenated UTF-8 strings"));
}

fn search_overlay(s: &Lyra, win_w: f32, sidebar_docked: bool, t: Theme) -> Option<El> {
    if s.page != Page::Search
        || !s.search_focused
        || s.fullscreen
        || s.mini.active
        || s.has_open_modal()
        || !s.suggestions_visible()
    {
        return None;
    }
    let anchor = if sidebar_docked {
        "sidebar-search-box"
    } else {
        "search-field"
    };
    let panel_w = if sidebar_docked {
        368.0_f32.min((win_w - INSET * 2.0).max(220.0))
    } else {
        540.0_f32.min((win_w - 40.0).max(220.0))
    };
    Some(
        browse::suggestion_panel(s, sidebar_docked, t)
            .w(panel_w)
            .anchored(anchor.to_string(), Side::Bottom, Align::Start, 6.0)
            .raise(),
    )
}

#[allow(clippy::too_many_arguments)]
fn overlays(
    root: El,
    s: &Lyra,
    w: f32,
    h: f32,
    bar_has_quality: bool,
    sidebar_docked: bool,
    t: Theme,
) -> El {
    let show_pl_menu = (s.sidebar_open || s.sidebar_overlay) && !s.fullscreen && !s.mini.active;
    let show_quality_popover = s.quality_popover_open
        && s.quality.is_some()
        && !s.mini.active
        && (s.fullscreen || bar_has_quality);
    root.child_opt(search_overlay(s, w, sidebar_docked, t))
        .child_opt(library::sort_popover(s, t).map(El::raise))
        .child_opt(pages::playlist_sort_popover(s, t).map(El::raise))
        .child_opt(
            show_pl_menu
                .then_some(s.playlist_menu.as_ref())
                .flatten()
                .map(|m| playlists::menu(s, m, t).raise()),
        )
        .child_opt(s.menu.as_ref().map(|m| menu::popover(s, m, t).raise()))
        .child_opt(
            s.output_picker_open
                .then(|| sound::output_popover(s, t).raise()),
        )
        .child_opt(lyrics_options::popover(s, t).map(El::raise))
        .child_opt(font_menu::popover(s, t).map(El::raise))
        .child_opt(show_quality_popover.then(|| {
            sound::quality_popover(s, t)
                .on_unmount(|s: &mut Lyra, tx| {
                    s.close_quality_popover();
                    tx.live_only();
                })
                .raise()
        }))
        .child_opt(
            s.eq_open
                .then(|| sound::equalizer_sheet(s, w, h, t).raise()),
        )
        .child_opt(
            s.info_sheet
                .as_ref()
                .map(|sh| info::info_sheet(s, sh, w, h, t).raise()),
        )
        .child_opt(
            s.duplicates
                .as_ref()
                .map(|d| duplicates::sheet(s, d, w, h, t).raise()),
        )
        .child_opt(
            s.delete_playlist_prompt
                .as_ref()
                .map(|p| delete_playlist::sheet(s, p, w, h, t).raise()),
        )
        .child_opt(
            s.add_playlist
                .as_ref()
                .map(|add| add_playlist::menu(s, add, t).raise()),
        )
        .child_opt(
            s.new_playlist
                .as_ref()
                .map(|ed| new_playlist::sheet(s, ed, w, h, t).raise()),
        )
        .child_opt(
            s.smart_playlist_editor
                .as_ref()
                .map(|ed| smart_playlist::editor_sheet(s, ed, w, h, t).raise()),
        )
        .child_opt(if s.asks_for_support() {
            Some(support::prompt(s, h, t).raise())
        } else {
            s.upi_open.then(|| support::upi_popover(t).raise())
        })
        .child_opt(s.toast.as_ref().map(|toast| {
            let slot = if s.mini.active && h < 120.0 {
                // MiniPlayer strip (84 px tall): center vertically over the strip so the toast
                // is never pushed off-screen above y = 0.
                pin_fill(el())
            } else {
                let bottom = if s.mini.active {
                    10.0
                } else if s.fullscreen {
                    20.0
                } else {
                    player::bar_clear_bottom(s.playbar_style) - 4.0
                };
                el().pin(Some(0.0), None, Some(0.0), Some(bottom))
            };
            let capsule = kit::toast_capsule(&toast.text, toast.kind, toast.action, w, t);
            kit::toast_slot(slot, capsule).raise()
        }))
}

/// Room for the window buttons at the top left.
///
/// Native macOS reports `insets.leading > 0.0`; native Linux reports `0.0`, so the sidebar and
/// the top bars start at the window's edge. Headless Rune simulates macOS traffic lights in
/// `cx.titlebar_inset()` on every platform. Only `--chrome` draws them, so without it a
/// screenshot keeps the spacing of a real Linux window.
fn leading_inset(insets_leading: f32, simulated: f32) -> f32 {
    if insets_leading > 0.0 {
        insets_leading
    } else if rune::is_headless() && std::env::args().any(|a| a == "--chrome") {
        simulated
    } else {
        0.0
    }
}

fn top_controls(
    s: &Lyra,
    width: f32,
    shell: &ShellLayout,
    panel_w: f32,
    chrome_lead: f32,
    t: Theme,
) -> El {
    let docked = shell.sidebar_docked;
    let overlay = shell.overlay_mode;
    let avail_w = width - shell.lead;
    let disabled_ink = t.text3.alpha(if t.dark { 0.36 } else { 0.38 });
    let nav_btn = |key: &str, i: &'static rune::Icon, title: &str, on: bool| {
        let direction = if key == "back" { 1.0 } else { -1.0 };
        let pull = (s.gestures.pull(Surface::History) * direction).max(0.0);
        button_box(key, 36.0, 34.0, 0.0, title)
            .disabled(!on)
            .fill(if on {
                t.accent.alpha(pull * 0.24)
            } else {
                Color::TRANSPARENT
            })
            .hover(if on {
                t.glass.hover
            } else {
                Color::TRANSPARENT
            })
            .press_scale(0.94)
            .motion(theme::SNAP)
            .child(ic(i, 15.0, if on { t.text } else { disabled_ink }))
    };
    let nav = glass(
        row()
            .key("nav-capsule")
            .h(34.0)
            .clip_rounded(17.0)
            .center_y()
            .child(
                nav_btn("back", &icons::BACK, tr!("action.back"), !s.back.is_empty())
                    .on_press(|s: &mut Lyra| s.go_back()),
            )
            .child(kit::v_sep(16.0, t.sep, t))
            .child(
                nav_btn(
                    "forward",
                    &icons::FORWARD,
                    tr!("action.forward"),
                    !s.fwd.is_empty(),
                )
                .on_press(|s: &mut Lyra| s.go_forward()),
            ),
        17.0,
        Tint::Button,
        t,
    );
    let (fade_in, fade_out) = theme::quick_fade();
    let mut left = row().key("top-left").gap(8.0).center_y();
    if !docked {
        let btn_in = Transition::scale(0.92)
            .combined(Transition::offset(-12.0, 0.0))
            .combined(Transition::opacity());
        let btn_out = Transition::scale(0.92)
            .combined(Transition::offset(-14.0, 0.0))
            .combined(Transition::opacity());
        let btn_tr = Transition::asymmetric(btn_in, btn_out);
        let fast_out = Curve::tween(0.09, Easing::EASE_OUT);
        left = left
            .child(
                glass_btn(
                    "toggle-sidebar",
                    &icons::SIDEBAR,
                    tr!("window.show_sidebar"),
                    t,
                )
                .transition(btn_tr)
                .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
                .transition_opacity_motion(fade_in, fast_out)
                .on_press(move |s: &mut Lyra| {
                    if overlay {
                        s.sidebar_overlay = true;
                        s.panel = Panel::None;
                    } else {
                        s.sidebar_open = true;
                        s.save_soon();
                    }
                }),
            )
            .child(
                glass_btn("top-search", &icons::SEARCH, tr!("action.search"), t)
                    .transition(btn_tr)
                    .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
                    .transition_opacity_motion(fade_in, fast_out)
                    .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                        s.go(Page::Search);
                        tx.focus("search-input", true);
                    }),
            );
    }
    let offline_pill = s.offline_mode.then(|| {
        let pill = row()
            .key("top-offline-pill")
            .h(34.0)
            .px(11.0)
            .gap(6.0)
            .center_y()
            .role("button")
            .label(tr!("downloads.offline_mode"))
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(t.glass.hover)
            .press(t.press)
            .press_scale(0.96)
            .motion(theme::SNAP)
            .on_press(|s: &mut Lyra| {
                s.sidebar_overlay = false;
                s.go(Page::Library(LibTab::Downloaded));
            })
            .child(el().size(7.0, 7.0).radius(3.5).fill(t.amber).a11y_hidden())
            .child(kit::label(
                tr!("window.offline_badge"),
                theme::SMALL_STRONG,
                t.text,
            ));
        glass(pill, 17.0, Tint::Button, t)
            .transition(Transition::scale(0.94).combined(Transition::opacity()))
            .transition_motion(theme::SNAP, theme::GLIDE_EXIT)
            .transition_opacity_motion(fade_in, fade_out)
    });
    let page_pad = if avail_w < 700.0 { 20.0 } else { 32.0 };
    let leading = if docked {
        shell.lead + page_pad
    } else {
        (chrome_lead + 8.0).max(INSET + 8.0)
    };
    // Leave the page padding and navigation fixed when an inspector opens.
    let nav = left.child(nav).child_opt(offline_pill);
    let nav_w = 72.0 + t.hair + 8.0 + if docked { 0.0 } else { 2.0 * (34.0 + 8.0) };
    let trailing = if panel_w > 0.0 {
        panel_w + INSET + 8.0
    } else {
        84.0
    };
    let room = width - leading - nav_w - trailing - if s.offline_mode { 150.0 } else { 0.0 };
    row()
        .key("top-controls")
        .pin(Some(leading), Some(INSET), None, None)
        .h(34.0)
        .center_y()
        .motion(theme::GLIDE)
        .child(nav.child_opt(artist::pill(s, room, t)))
}

const BROWSE_NAV: [(&str, rune_i18n::Key, &rune::Icon, Page); 3] = [
    ("nav-home", msg!("nav.home"), &icons::HOME, Page::Home),
    ("nav-new", msg!("nav.new"), &icons::STAR, Page::Browse),
    ("nav-radio", msg!("nav.radio"), &icons::RADIO, Page::Radio),
];

const LIBRARY_NAV: [(&str, rune_i18n::Key, &rune::Icon, Page); 6] = [
    (
        "nav-recent",
        msg!("nav.recently_added"),
        &icons::CLOCK,
        Page::Library(LibTab::Recent),
    ),
    (
        "nav-artists",
        msg!("nav.artists"),
        &icons::ARTIST,
        Page::Library(LibTab::Artists),
    ),
    (
        "nav-albums",
        msg!("nav.albums"),
        &icons::ALBUM,
        Page::Library(LibTab::Albums),
    ),
    (
        "nav-songs",
        msg!("nav.songs"),
        &icons::NOTE,
        Page::Library(LibTab::Songs),
    ),
    (
        "nav-made",
        msg!("nav.made_for_you"),
        &icons::MADE,
        Page::Library(LibTab::MadeForYou),
    ),
    (
        "nav-downloaded",
        msg!("nav.downloaded"),
        &icons::DOWNLOAD,
        Page::Library(LibTab::Downloaded),
    ),
];

pub(super) const SIDEBAR_SLOT: f32 = 22.0;
const SIDEBAR_SELECTION_ID: &str = "sidebar-selection";

/// Guards sidebar selection pill ownership so at most one active row emits the shared
/// matched-geometry ID per frame, even if playlist or smart-playlist data has duplicates.
pub(super) struct ActiveSelection {
    claimed: bool,
}

impl ActiveSelection {
    fn new() -> Self {
        Self { claimed: false }
    }

    pub(super) fn claim(&mut self, active: bool) -> bool {
        if active && !self.claimed {
            self.claimed = true;
            true
        } else {
            false
        }
    }
}

fn active_row_rim(t: Theme) -> Color {
    if t.dark {
        Color::WHITE.alpha(0.09)
    } else {
        Color::BLACK.alpha(0.075)
    }
}

/// Active sidebar selection indicator placed behind a row's icon and label.
///
/// When `matched` is true, the pill participates in Rune's in-place matched geometry
/// (`theme::TAB_SLIDE`), flowing cleanly across destinations while respecting scroll clips
/// and tree paint order. When `matched` is false (e.g., while a playlist row is actively
/// drag-lifted or if duplicate entries appear), it paints the same tokens statically.
pub(super) fn sidebar_selection_pill(radius: f32, matched: bool, t: Theme) -> El {
    let base = if matched {
        kit::sliding_pill(SIDEBAR_SELECTION_ID, radius)
    } else {
        pin_fill(el().key("pill"))
            .radius(radius)
            .continuous_corners()
            .a11y_hidden()
    };
    base.fill(t.glass.sel).border(t.hair, active_row_rim(t))
}

fn nav_row(
    s: &Lyra,
    key: &str,
    title: &str,
    icon_: &'static rune::Icon,
    page: Page,
    selection: &mut ActiveSelection,
    t: Theme,
) -> El {
    let on = s.page == page;
    let claimed = selection.claim(on);
    let pill = on.then(|| sidebar_selection_pill(8.0, claimed, t));
    row()
        .key(key)
        .w_full()
        .h(32.0)
        .px(6.0)
        .gap(7.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .role("tab")
        .label(title)
        .checked(on)
        .focusable(true)
        .hover(if on {
            Color::TRANSPARENT
        } else {
            t.glass.hover
        })
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.sidebar_overlay = false;
            s.go(page.clone());
        })
        .child_opt(pill)
        .child(
            el().size(SIDEBAR_SLOT, SIDEBAR_SLOT)
                .center()
                .a11y_hidden()
                .child(ic(icon_, 15.5, t.accent_text)),
        )
        .child(
            text(title)
                .key("label")
                .font(if on {
                    theme::SIDEBAR_ITEM_ON
                } else {
                    theme::SIDEBAR_ITEM
                })
                .color(t.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
}

pub(super) fn section_header(key: &str, title: &str, top_pad: f32, t: Theme) -> El {
    section_header_with_action(key, title, top_pad, None, t)
}

pub(super) fn section_header_with_action(
    key: &str,
    title: &str,
    top_pad: f32,
    action: Option<El>,
    t: Theme,
) -> El {
    row().key(key).w_full().pt(top_pad).pb(2.0).px(6.0).child(
        row()
            .w_full()
            .h(22.0)
            .gap(4.0)
            .center_y()
            .child(
                text(title)
                    .font(theme::SIDEBAR_SECTION)
                    .color(t.text3)
                    .grow(1.0)
                    .shrink()
                    .truncate(),
            )
            .child_opt(action),
    )
}

const SEARCH_INSET: f32 = 10.0;
const SEARCH_HEIGHT: f32 = 32.0;
const SEARCH_RADIUS: f32 = PANEL_R - SEARCH_INSET;

fn sidebar_search(s: &Lyra, primary_key: bool, t: Theme) -> El {
    let has_query = !s.query.text.trim().is_empty();
    let on_page = s.page == Page::Search;
    let fill = if s.search_focused || on_page {
        if t.dark {
            Color::WHITE.alpha(0.095)
        } else {
            Color::BLACK.alpha(0.06)
        }
    } else if t.dark {
        Color::BLACK.alpha(0.20)
    } else {
        Color::BLACK.alpha(0.045)
    };
    let border = if s.search_focused {
        (1.5, t.accent.alpha(0.85))
    } else {
        (t.hair, t.sep)
    };
    let input = kit::search_input(
        if primary_key {
            "search-input"
        } else {
            "sidebar-search"
        },
        &s.query,
        theme::SMALL,
        tr!("action.search"),
        tr!("action.search"),
        t.text2,
        t,
        |s: &mut Lyra| &mut s.query,
    )
    .on_input_change(|s: &mut Lyra, _| {
        s.go(Page::Search);
        s.on_query_changed();
    })
    .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| {
        s.go(Page::Search);
        s.search_now(true);
        tx.blur();
    })
    .on_focus_change(move |s: &mut Lyra, f: bool, tx: &mut rune::Tx| {
        if f {
            let from_overlay = !primary_key && s.sidebar_overlay;
            s.go(Page::Search);
            s.on_search_focus_change(true);
            if from_overlay {
                // Closing the narrow sidebar overlay unmounts `"sidebar-search"`;
                // move focus straight into the Search page's `"search-input"`.
                tx.focus("search-input", false);
            }
        } else if primary_key || s.page != Page::Search {
            s.on_search_focus_change(false);
        }
    });
    let ghost = primary_key.then(|| s.inline_completion_suffix()).flatten();
    let wrapped_input = kit::ghost_input(input, &s.query.text, ghost.as_deref(), theme::SMALL, t);
    let clear = has_query.then(|| {
        button_box(
            "sidebar-search-clear",
            24.0,
            24.0,
            0.0,
            tr!("action.clear_search"),
        )
        .focusable(false)
        .preserve_focus_on_press(true)
        .cursor(Cursor::Pointer)
        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
            let stay_focused = s.page == Page::Search;
            s.clear_search_query();
            if stay_focused {
                s.on_search_focus_change(true);
                tx.focus("search-input", false);
            }
        })
        .child(
            el().size(18.0, 18.0)
                .radius(9.0)
                .center()
                .hover(t.glass.hover)
                .child(ic(&icons::CLOSE, 10.5, t.text3)),
        )
    });
    kit::search_box(
        "sidebar-search-box",
        SEARCH_HEIGHT,
        9.0,
        7.0,
        SEARCH_RADIUS,
        fill,
        border,
        13.5,
        if s.search_focused || on_page {
            t.accent_text
        } else {
            t.text3
        },
        wrapped_input,
        clear,
    )
    .on_key_preview(|s: &mut Lyra, e, tx| s.on_search_input_key(e, tx))
    .continuous_corners()
    .motion(theme::SNAP)
}

fn sidebar(s: &Lyra, leading: f32, width: f32, overlay: bool, above_bar: bool, t: Theme) -> El {
    // The overlaid sidebar sits on page content, so it keeps its frosted backdrop even while
    // the rest of the shell draws plain glass through the full-screen flight.
    let mut t = t;
    if overlay && t.glass_plain {
        t.glass_plain = false;
    }
    let toggle = icon_btn(
        "toggle-sidebar",
        &icons::SIDEBAR,
        16.0,
        t.text2,
        tr!("window.hide_sidebar"),
        t,
    )
    .on_press(move |s: &mut Lyra| {
        if overlay {
            s.sidebar_overlay = false;
        } else {
            s.sidebar_open = false;
            s.save_soon();
        }
    });
    let search = sidebar_search(s, !overlay, t);
    let local_lead = if leading > 0.0 {
        (leading - INSET + 8.0).max(0.0)
    } else {
        0.0
    };
    let header = if s.sidebar_logo == SidebarLogo::None {
        row()
            .key("sidebar-head")
            .w_full()
            .h(SEARCH_HEIGHT + 2.0 * SEARCH_INSET)
            .pl(local_lead.max(SEARCH_INSET))
            .pr(8.0)
            .center_y()
            .gap(6.0)
            .child(el().grow(1.0).shrink().min_w(0.0).child(search))
            .child(toggle)
    } else {
        let (mark, title, padding, max_scale) = if s.sidebar_logo == SidebarLogo::Lyra {
            (&icons::LYRA_WORDMARK, "Lirel", 0.0, 0.68)
        } else {
            (&icons::APPLE_MUSIC_WORDMARK, "Apple Music", 4.0, 0.66)
        };
        let inset = local_lead.max(14.0);
        let scale = ((width - inset - 42.0).max(0.0) / (mark.view - 2.0 * padding)).min(max_scale);
        let left = if local_lead > 0.0 {
            local_lead
        } else {
            inset - padding * scale
        };
        let size = mark.view * scale;
        let wordmark = el()
            .key("sidebar-wordmark")
            .label(title)
            .size(size, 35.0 * scale)
            .clip_rounded(0.0)
            .offset(
                0.0,
                if s.sidebar_logo == SidebarLogo::Lyra {
                    1.0
                } else {
                    0.0
                },
            )
            .child(ic(mark, size, t.text).absolute(0.0, 0.0).a11y_hidden());
        col()
            .w_full()
            .child(
                row()
                    .key("sidebar-head")
                    .h(42.0)
                    .w_full()
                    .pl(left)
                    .pr(8.0)
                    .center_y()
                    .window_drag()
                    .child(wordmark)
                    .child(el().grow(1.0))
                    .child(toggle),
            )
            .child(
                el().key("sidebar-search-wrap")
                    .w_full()
                    .px(SEARCH_INSET)
                    .pb(SEARCH_INSET)
                    .child(search),
            )
    };

    let mut selection = ActiveSelection::new();
    let mut list = col().key("nav").w_full().gap(1.0).px(10.0);
    for (k, lbl, i, p) in BROWSE_NAV {
        list = list.child(nav_row(s, k, i18n::text(lbl), i, p, &mut selection, t));
    }
    list = list.child(section_header("sec-lib", tr!("nav.library"), 12.0, t));
    for (k, lbl, i, p) in LIBRARY_NAV {
        list = list.child(nav_row(s, k, i18n::text(lbl), i, p, &mut selection, t));
    }
    let playlists = playlists::sections(s, &mut selection, t);
    let body = col()
        .key("sidebar-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        // Clip below the header so selection flights between scrolled items and footer Settings
        // never paint over the wordmark or search bar.
        .clip_soft(0.0)
        .child(kit::scroll_col("sidebar-scroll", 32.0).child(list.child_opt(playlists).pb(6.0)))
        .child(
            col()
                .key("sidebar-foot")
                .w_full()
                .px(10.0)
                .child(
                    el().key("sidebar-foot-sep")
                        .w_full()
                        .h(t.hair)
                        .fill(t.sep)
                        .a11y_hidden(),
                )
                .child(el().w_full().pt(7.0).pb(8.0).child(nav_row(
                    s,
                    "nav-settings",
                    tr!("nav.settings"),
                    &icons::SETTINGS,
                    Page::Settings,
                    &mut selection,
                    t,
                ))),
        );
    let inner = col()
        .key("sidebar-inner")
        .w(width)
        .h_full()
        .child(header)
        .child(body);
    let (fade_in, _) = theme::quick_fade();
    glass(
        el().key("sidebar")
            .pin(
                Some(INSET),
                Some(INSET),
                None,
                Some(if above_bar {
                    player::bar_clear_bottom(s.playbar_style)
                } else {
                    INSET
                }),
            )
            .w(width)
            .clip_rounded(PANEL_R)
            .transition(
                Transition::offset(-(width + INSET * 2.0), 0.0).combined(Transition::opacity()),
            )
            .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
            .transition_opacity_motion(fade_in, theme::GLIDE_EXIT)
            .motion(theme::GLIDE)
            .child(inner),
        PANEL_R,
        Tint::Panel,
        t,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use lyra_core::{PlayerState, Track};
    use rune::{Env, Runtime};

    fn zoom_test_track() -> Track {
        Track {
            id: "t1".into(),
            title: "Signal".into(),
            artist: "Neon Tides".into(),
            album: "Midnight Arcade".into(),
            artist_id: Some("artist-2".into()),
            album_id: Some("album-0".into()),
            duration_ms: 180_000,
            ..Default::default()
        }
    }

    #[test]
    fn global_zoom_drives_cx_zoom_hit_testing_and_compact_fullscreen_modes() {
        let saved = Saved {
            zoom_percent: 200,
            ..Saved::default()
        };
        let mut app = Lyra::new(Backend::mock(), saved);
        app.sync = true;
        app.now = Some(zoom_test_track());
        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.zoom(), 2.0);
        assert_eq!(rt.window_viewport(), (1440.0, 900.0));
        assert_eq!(rt.viewport(), (720.0, 450.0));
        assert_eq!(rt.state.window_size.get(), (720.0, 450.0));

        // Hit testing at 200% reaches the links inside the scaled player bar.
        rt.click("bar-artist-link");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));

        rt.update(|s, tx| s.set_zoom_percent(100, tx));
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.zoom(), 1.0);
        assert_eq!(rt.viewport(), (1440.0, 900.0));

        // High-DPI scale multiplies zoom, and full-screen controls stay hit-testable.
        let mut dpi = Lyra::new(
            Backend::mock(),
            Saved {
                zoom_percent: 125,
                ..Saved::default()
            },
        );
        dpi.sync = true;
        dpi.fullscreen = true;
        dpi.now = Some(zoom_test_track());
        let mut rt = Runtime::new(dpi, view, (1440.0, 900.0), Env::new(true, 1.5));
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.zoom(), 1.25);
        assert!((rt.env().scale - 1.875).abs() < 1e-4);
        assert!(rt.find("fs-artist-link").is_some());
        rt.click("fs-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));

        // At the minimum window size and 200% zoom, the shell keeps a usable 420x360 view.
        let min = crate::app::window_min_size(None, 200);
        assert_eq!(min, (840.0, 720.0));
        let mut compact = Lyra::new(
            Backend::mock(),
            Saved {
                zoom_percent: 200,
                ..Saved::default()
            },
        );
        compact.sync = true;
        compact.now = Some(zoom_test_track());
        let mut rt = Runtime::new(compact, view, min, Env::default());
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.viewport(), (420.0, 360.0));
        for key in [
            "player",
            "bar-meta",
            "play-pause",
            "toggle-sidebar",
            "top-search",
        ] {
            let [x, y, w, h] = rt
                .presented(key)
                .unwrap_or_else(|| panic!("missing {key} at compact 200% zoom"))
                .0;
            assert!(
                x >= -0.5 && y >= -0.5 && x + w <= 420.5 && y + h <= 360.5,
                "{key} outside compact 420x360 view: {:?}",
                [x, y, w, h]
            );
        }

        // A scaled 1280x680 logical work area caps the 200% minimum height to fit while
        // preserving full zoom and keeping the compact shell controls reachable.
        let mut bounded = Lyra::new(
            Backend::mock(),
            Saved {
                zoom_percent: 200,
                ..Saved::default()
            },
        );
        bounded.sync = true;
        bounded.now = Some(zoom_test_track());
        let mut tx = rune::Tx::default();
        bounded.set_window_work_area(Some((1280.0, 680.0)), &mut tx);
        let bounded_min = bounded.window_min_size();
        assert_eq!(bounded_min, (840.0, 680.0));
        assert!(bounded_min.0 <= 1280.0 && bounded_min.1 <= 680.0);
        let mut rt = Runtime::new(bounded, view, bounded_min, Env::default());
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(
            rt.zoom(),
            2.0,
            "work-area cap must not reduce interface zoom"
        );
        assert_eq!(rt.viewport(), (420.0, 340.0));
        for key in [
            "player",
            "bar-meta",
            "play-pause",
            "toggle-sidebar",
            "top-search",
        ] {
            let [x, y, w, h] = rt
                .presented(key)
                .unwrap_or_else(|| panic!("missing {key} at work-area-capped 200% zoom"))
                .0;
            assert!(
                x >= -0.5 && y >= -0.5 && x + w <= 420.5 && y + h <= 340.5,
                "{key} outside work-area-capped 420x340 view: {:?}",
                [x, y, w, h]
            );
        }

        // MiniPlayer keeps its designed view size by scaling the window with zoom.
        let mut mini = Lyra::new(
            Backend::mock(),
            Saved {
                zoom_percent: 200,
                miniplayer: true,
                ..Saved::default()
            },
        );
        mini.sync = true;
        mini.now = Some(zoom_test_track());
        let mut rt = Runtime::new(
            mini,
            view,
            crate::app::scaled_size(crate::ui::mini::SQUARE_SIZE, 200),
            Env::default(),
        );
        rt.frame(0.0);
        rt.frame(0.0);
        assert_eq!(rt.zoom(), 2.0);
        assert_eq!(rt.viewport(), crate::ui::mini::SQUARE_SIZE);
        assert!(rt.find("mini-square").is_some());
    }

    #[test]
    fn marquee_scrolls_only_overflowing_playing_titles_and_resets_on_title_or_width() {
        let long = "An Extremely Long Song Title That Cannot Fit In The Playback Bar At All";
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.home = crate::app::Load::Ready(Vec::new());
        app.status.state = PlayerState::Playing;
        app.now = Some(Track {
            title: long.into(),
            ..zoom_test_track()
        });
        let mut rt = Runtime::new(app, view, (1000.0, 760.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.0);
        rt.frame(0.0);
        let marquee_key = |rt: &Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .find(|e| {
                    !e.exiting
                        && e.key
                            .as_deref()
                            .is_some_and(|k| k.starts_with("marquee-bar-"))
                })
                .and_then(|e| e.key)
        };
        let first_key = marquee_key(&rt).expect("overflowing playing title scrolls");
        assert!(rt.animating(), "marquee loop keeps motion active");
        assert!(rt.state.marquee_widths[0] > 0.0);

        // Rune cools a dropped periodic loop's amplitude on a short spring before its track
        // settles; advance past that cooling, then require the title to be fully idle.
        let settle = |rt: &mut Runtime<Lyra>| {
            for _ in 0..120 {
                if !rt.animating() {
                    return;
                }
                rt.frame(0.02);
            }
        };

        // Paused playback stops the loop and removes its wakeups.
        rt.update(|s, _| s.status.state = PlayerState::Paused);
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_none());
        settle(&mut rt);
        assert!(!rt.animating(), "paused title must settle idle");

        // Playing again resumes; title change resets the sliding row key.
        rt.update(|s, _| s.status.state = PlayerState::Playing);
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_some());
        rt.update(|s, _| {
            s.now.as_mut().unwrap().title = format!("{long} (Extended Live Remaster Edition)");
        });
        rt.frame(0.1);
        let second_key = marquee_key(&rt).expect("new overflowing title scrolls");
        assert_ne!(second_key, first_key, "title change resets marquee phase");

        // Width change also resets the phase.
        rt.set_viewport((760.0, 760.0), 1.0);
        rt.frame(0.0);
        rt.frame(0.0);
        rt.frame(0.0);
        let third_key = marquee_key(&rt).expect("still overflowing after resize");
        assert_ne!(third_key, second_key, "width change resets marquee phase");

        // Unfocused, hidden and reduce-motion states schedule no marquee.
        rt.update(|s, tx| s.set_window_focused(false, tx));
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_none());
        rt.update(|s, tx| s.set_window_focused(true, tx));
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_some());
        rt.update(|s, _| s.window_visible = false);
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_none());
        rt.update(|s, _| s.window_visible = true);
        rt.frame(0.1);
        rt.update(|s, _| s.reduce_motion = true);
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_none());
        settle(&mut rt);
        assert!(!rt.animating());
        rt.update(|s, _| s.reduce_motion = false);
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_some());

        // Rune's effective OS reduced-motion setting also stops the loop and leaves a
        // start-aligned ellipsis, just like the app preference.
        rt.set_system_reduced_motion(true);
        rt.frame(0.1);
        assert!(
            marquee_key(&rt).is_none(),
            "OS reduced motion must stop the marquee loop"
        );
        let static_title = rt
            .elements()
            .into_iter()
            .find(|e| !e.exiting && e.key.as_deref() == Some("marquee-static-bar"))
            .expect("reduced-motion title uses the static ellipsis path");
        assert!(static_title.truncate && static_title.text_cut);
        let shown = rt
            .element_details("marquee-static-bar")
            .and_then(|d| d.displayed_text().map(str::to_owned))
            .expect("static title displayed text");
        assert!(
            shown.starts_with("An Extremely"),
            "start-aligned title must keep its beginning, got {shown:?}"
        );
        assert!(
            shown.ends_with('…'),
            "start-aligned overflow must end with an ellipsis, got {shown:?}"
        );
        settle(&mut rt);
        assert!(!rt.animating(), "OS reduced motion leaves no active frames");
        rt.set_system_reduced_motion(false);
        rt.frame(0.1);
        assert!(
            marquee_key(&rt).is_some(),
            "clearing OS reduced motion resumes the loop"
        );

        // A fitting title never mounts the loop or requests animation frames.
        rt.update(|s, _| {
            s.now.as_mut().unwrap().title = "Short".into();
        });
        rt.frame(0.1);
        assert!(marquee_key(&rt).is_none(), "fitting title stays static");
        settle(&mut rt);
        assert!(!rt.animating());
    }

    #[test]
    fn fitting_title_measurement_does_not_rebuild_the_view() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.home = crate::app::Load::Ready(Vec::new());
        app.status.state = PlayerState::Playing;
        app.now = Some(Track {
            title: "Short".into(),
            ..zoom_test_track()
        });
        let mut rt = Runtime::new(app, view, (1000.0, 760.0), Env::default());
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.marquee_widths[0] > 0.5,
            "the fitting title reports its measured viewport width"
        );
        let rebuilds = rt.stats.rebuilds;
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "a fitting title's layout report must not schedule another view commit"
        );
        assert!(rt.elements().into_iter().all(|e| {
            e.key
                .as_deref()
                .is_none_or(|key| !key.starts_with("marquee-bar-"))
        }));
    }

    #[test]
    fn marquee_mounts_in_fullscreen_and_both_miniplayer_layouts() {
        let long = "An Extremely Long Song Title That Cannot Fit In Any Now Playing Surface At All";
        for (slot, fullscreen, mini, size) in [
            ("fullscreen", true, false, (1440.0, 900.0)),
            ("mini-square", false, true, mini::SQUARE_SIZE),
            ("mini-strip", false, true, mini::STRIP_SIZE),
        ] {
            let saved = Saved {
                miniplayer: mini,
                miniplayer_style: if slot == "mini-strip" {
                    mini::MiniStyle::Strip
                } else {
                    mini::MiniStyle::Square
                },
                ..Saved::default()
            };
            let mut app = Lyra::new(Backend::mock(), saved);
            app.sync = true;
            app.home = crate::app::Load::Ready(Vec::new());
            app.fullscreen = fullscreen;
            app.status.state = PlayerState::Playing;
            app.now = Some(Track {
                title: long.into(),
                ..zoom_test_track()
            });
            let mut rt = Runtime::new(app, view, size, Env::default());
            for _ in 0..3 {
                rt.frame(0.0);
            }
            let prefix = format!("marquee-{slot}-");
            let key = rt
                .elements()
                .into_iter()
                .find(|e| !e.exiting && e.key.as_deref().is_some_and(|k| k.starts_with(&prefix)))
                .and_then(|e| e.key);
            assert!(
                key.is_some(),
                "{slot}: overflowing playing title must scroll"
            );
            assert!(rt.animating(), "{slot}: marquee loop keeps motion active");
        }
    }

    #[cfg(windows)]
    #[test]
    fn light_pages_paint_the_canvas_even_when_the_root_clear_is_lost() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for theme in ["midnight", "catppuccin-latte"] {
            rt.update(|s, tx| s.select_custom_theme(Some(theme.into()), tx));
            for _ in 0..30 {
                rt.frame(0.02);
            }
        }
        let latte = Color::srgb(0xEFF1F5);
        let expected = if rt.srgb_blend() {
            latte.premul_srgb(1.0)
        } else {
            latte.premul(1.0)
        };
        let check_canvas = |rt: &Runtime<Lyra>| {
            // Rune may omit the first rectangle when it matches the render target clear.
            // The page still needs an opaque background behind the scrolled cards and text.
            assert!(
                rt.instances().iter().skip(1).any(|i| {
                    i.kind() == Some(rune::render::Kind::Rect)
                        && i.rect == [0.0, 0.0, 1280.0, 800.0]
                        && i.fill
                            .iter()
                            .zip(expected)
                            .all(|(a, b)| (a - b).abs() < 0.001)
                }),
                "missing light canvas on {:?}",
                rt.state.page
            );
        };
        rt.wheel_event(rune::WheelEvent::new(0.0, -240.0).at(850.0, 400.0));
        for _ in 0..10 {
            rt.frame(0.016);
            check_canvas(&rt);
        }
        assert!(rt.scroll_offset_f64("scroll").is_some_and(|p| p.1 > 0.0));
        rt.update(|s, _| s.go(Page::Home));
        rt.frame(0.016);
        check_canvas(&rt);
    }

    #[test]
    fn collapsed_sidebar_unmounts_and_remounts_on_toggle() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("sidebar").is_some());
        rt.click("toggle-sidebar");
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(!rt.state.sidebar_open);
        assert!(rt.find("sidebar").is_none());
        rt.click("toggle-sidebar");
        rt.frame(0.02);
        assert!(rt.state.sidebar_open);
        assert!(rt.find("sidebar").is_some());
    }

    #[test]
    fn album_back_transition_artwork_stays_under_playing_bar() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        // Window height 900 puts the third Home shelf ("New releases") artwork
        // (~745..921) half-visible above and half-under the floating player bar (~830..890).
        let mut rt = Runtime::new(app, view, (1280.0, 900.0), Env::default());
        for _ in 0..40 {
            rt.frame(0.02);
        }

        let player_rect = rt.presented("player").expect("player bar mounted").0;
        let card_key = "card-shelf-new-album-9";
        let card_rect = rt.presented(card_key).expect("lower-shelf album card").0;
        let card_bottom = card_rect[1] + card_rect[3];
        assert!(
            card_rect[1] < player_rect[1] && card_bottom > player_rect[1],
            "test setup: card {card_rect:?} should be partially under player bar {player_rect:?}",
        );

        let rects_overlap = |a: [f32; 4], b: [f32; 4]| {
            a[0] < b[0] + b[2] && a[0] + a[2] > b[0] && a[1] < b[1] + b[3] && a[1] + a[3] > b[1]
        };
        let rect_matches = |a: [f32; 4], b: [f32; 4]| {
            (a[0] - b[0]).abs() < 2.0
                && (a[1] - b[1]).abs() < 2.0
                && (a[2] - b[2]).abs() < 2.0
                && (a[3] - b[3]).abs() < 2.0
        };

        // Click the visible top portion of the card to open the album page.
        rt.pointer_down(card_rect[0] + 40.0, card_rect[1] + 20.0);
        rt.pointer_up(card_rect[0] + 40.0, card_rect[1] + 20.0);
        rt.frame(0.02);
        assert!(matches!(rt.state.page, Page::Album(_)));

        // Verify Home -> Album forward takeoff also stays under the player bar.
        let hero_takeoff = rt.presented("hero-art").expect("hero art flying").0;
        assert!(
            rects_overlap(hero_takeoff, player_rect),
            "expected forward takeoff {hero_takeoff:?} to still overlap player bar {player_rect:?}",
        );
        let above_player_forward = rt.drawn_above("player");
        assert!(
            above_player_forward.is_empty(),
            "forward album artwork flight must stay under player bar, got {above_player_forward:?}",
        );
        assert!(
            rt.drawn_above("hero-art")
                .iter()
                .any(|occ| rect_matches(occ.rect, player_rect)),
            "player bar must paint above overlapping forward hero-art takeoff",
        );
        assert!(
            rt.drawn_above("hero-art")
                .iter()
                .any(|occ| { occ.rect[1] > player_rect[1] && occ.rect[1] + occ.rect[3] >= 899.0 }),
            "the gap below the bar must cover the hero-art takeoff",
        );

        // Settle on the Album page, record hero-art resting y, then press Back to return to Home.
        for _ in 0..60 {
            rt.frame(0.02);
        }
        let hero_rest = rt.presented("hero-art").expect("settled hero art").0;
        assert!(
            hero_rest[1] < 200.0,
            "hero art should rest near top of album page, got {hero_rest:?}",
        );

        rt.click("back");
        rt.frame(0.0);
        assert_eq!(rt.state.page, Page::Home);

        let art_path = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("art") && e.path.contains(card_key) && !e.exiting)
            .expect("returning Home card artwork")
            .path;

        let mut saw_mid_flight_travel = false;
        let mut saw_mid_flight_overlap = false;
        let mut elapsed = 0.0f64;
        while elapsed < 0.40 {
            rt.frame(0.02);
            elapsed += 0.02;
            let (art_rect, _) = rt.presented(&art_path).expect("flying card art");
            let player_now = rt.presented("player").expect("player bar").0;

            if art_rect[1] > hero_rest[1] + 20.0 && art_rect[1] < card_rect[1] - 20.0 {
                saw_mid_flight_travel = true;
            }

            // At every frame of the Back transition, nothing from content may draw over chrome.
            for chrome_key in ["player", "sidebar", "top-controls"] {
                let above_chrome = rt.drawn_above(chrome_key);
                assert!(
                    above_chrome.is_empty(),
                    "t={elapsed:.2}s: flying album artwork drew over {chrome_key}: {above_chrome:?}",
                );
            }

            if rects_overlap(art_rect, player_now) && elapsed >= 0.04 {
                saw_mid_flight_overlap = true;
                let above_art = rt.drawn_above(&art_path);
                assert!(
                    above_art
                        .iter()
                        .any(|occ| rect_matches(occ.rect, player_now)),
                    "t={elapsed:.2}s: player bar {player_now:?} must paint above overlapping flying artwork {art_rect:?}, drawn_above={above_art:?}",
                );
            }
        }
        assert!(
            saw_mid_flight_travel,
            "expected returning artwork to smoothly fly from hero y={} down to card y={}",
            hero_rest[1], card_rect[1],
        );
        assert!(
            saw_mid_flight_overlap,
            "expected returning artwork flight to overlap player bar during t=0.04..0.40s",
        );

        let player_info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("player"))
            .expect("player element info");
        assert!(
            player_info.backdrop_blur > 0.0,
            "raised player bar must keep Liquid Glass backdrop blur active",
        );
    }

    #[test]
    fn overlays_paint_above_raised_player_bar_and_fullscreen_flight_settles() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1280.0, 900.0), Env::default());
        for _ in 0..10 {
            rt.frame(0.02);
        }

        // Modal sheets (scrim + sheet) must still paint above the raised player bar.
        rt.update(|s, _| s.eq_open = true);
        rt.frame(0.02);
        rt.frame(0.02);
        assert!(
            !rt.drawn_above("player").is_empty(),
            "open modal sheet scrim must paint above the raised player bar",
        );
        rt.update(|s, _| s.close_equalizer());
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(rt.drawn_above("player").is_empty());

        // Anchored player menu popover must still paint above the raised player bar.
        rt.click("bar-more");
        rt.frame(0.02);
        rt.frame(0.02);
        assert!(rt.find("menu").is_some(), "bar-more popover mounted");
        let menu_rect = rt.presented("menu").expect("menu rect").0;
        let player_rect = rt.presented("player").expect("player rect").0;
        if menu_rect[1] + menu_rect[3] > player_rect[1] {
            assert!(
                !rt.drawn_above("player").is_empty(),
                "anchored popover overlapping player bar must paint above it",
            );
        }
        rt.update(|s, _| s.menu = None);
        for _ in 0..20 {
            rt.frame(0.02);
        }

        // Opening and closing Fullscreen Now Playing with NP_ART flight settles cleanly.
        rt.update(|s, _| {
            s.play_album("album-0", crate::queue::Start::Play);
            s.open_fullscreen();
        });
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(rt.state.fullscreen);
        assert!(rt.find("fs-art").is_some());

        rt.update(|s, _| s.fullscreen = false);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(!rt.state.fullscreen);
        assert!(rt.find("player").is_some());
        assert!(rt.drawn_above("player").is_empty());
    }

    #[test]
    fn covers_and_messages_move_when_no_click_caused_the_change() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.play_album("album-0", crate::queue::Start::Play);
        let mut rt = Runtime::new(app, view, (1280.0, 900.0), Env::default());
        for _ in 0..20 {
            rt.frame(0.02);
        }
        // `(staying, leaving)` elements whose key starts with `key`.
        let count = |rt: &Runtime<Lyra>, key: &str| {
            let found: Vec<bool> = rt
                .elements()
                .iter()
                .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with(key)))
                .map(|e| e.exiting)
                .collect();
            let leaving = found.iter().filter(|exiting| **exiting).count();
            (found.len() - leaving, leaving)
        };
        assert_eq!(count(&rt, "cover-"), (1, 0));

        rt.update(|s, tx| {
            let shown = s.shown();
            s.play_album("album-1", crate::queue::Start::Play);
            s.show_info_toast("Next album");
            s.animate_since(shown, tx);
        });
        rt.frame(0.02);
        rt.frame(0.02);
        assert_eq!(count(&rt, "cover-"), (1, 1), "the old cover fades off");
        assert_eq!(count(&rt, "toast-slot"), (1, 0));
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert_eq!(count(&rt, "cover-"), (1, 0));

        rt.update(|s, tx| {
            let shown = s.shown();
            s.toast = None;
            s.animate_since(shown, tx);
        });
        rt.frame(0.02);
        rt.frame(0.02);
        assert_eq!(count(&rt, "toast-slot"), (0, 1), "the message fades out");
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert_eq!(count(&rt, "toast-slot"), (0, 0));
    }

    #[test]
    fn sidebar_rows_share_label_column_and_footer_separator() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);

        assert!(rt.find("sec-lib").is_some());
        assert!(rt.find("sec-smart-pl").is_none());
        assert!(rt.find("sec-pl").is_some());
        assert!(rt.find("new-smart-playlist").is_some());
        assert!(rt.find("playlist-add").is_some());
        assert!(rt.find("sidebar-foot-sep").is_some());

        // New Smart Playlist & New Playlist buttons sit side-by-side in the Playlists header
        // with identical circular 22×22 geometry.
        let smart_add = rt.presented("new-smart-playlist").unwrap().0;
        let pl_add = rt.presented("playlist-add").unwrap().0;
        assert!((smart_add[2] - 22.0).abs() < 0.5 && (smart_add[3] - 22.0).abs() < 0.5);
        assert!((pl_add[2] - 22.0).abs() < 0.5 && (pl_add[3] - 22.0).abs() < 0.5);
        assert!(
            (smart_add[1] - pl_add[1]).abs() < 0.5,
            "Playlists header action buttons should share the same vertical y alignment: {smart_add:?} vs {pl_add:?}"
        );

        // Optical column alignment: Browse, Library, Smart Playlists, Playlists, and Settings labels
        // all start along the exact same horizontal x coordinate.
        let label_x = |row_key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("label") && e.path.contains(row_key))
                .unwrap_or_else(|| panic!("missing label inside {row_key}"))
                .rect[0]
        };
        let home_x = label_x("nav-home");
        for row_key in [
            "nav-recent",
            "smart-pl-smart-recent-30",
            "nav-pl-pl-0",
            "nav-settings",
        ] {
            let x = label_x(row_key);
            assert!(
                (x - home_x).abs() < 0.5,
                "row `{row_key}` label x={x} should align optically with nav-home x={home_x}"
            );
        }
    }

    #[test]
    fn sidebar_wordmark_honors_leading_traffic_light_inset() {
        for size in [(1440.0, 900.0), (760.0, 1000.0)] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            let mut rt = Runtime::new(app, view, size, Env::default());
            rt.frame(0.0);

            let linux_rect = rt.presented("sidebar-wordmark").unwrap().0;
            assert!(
                linux_rect[0] < 30.0,
                "Linux leading=0 should keep wordmark flush-left at {size:?}, got {linux_rect:?}"
            );

            let mut insets = rune::ChromeInsets::default();
            insets.leading = 76.0;
            insets.height = TOP;
            rt.set_chrome_insets(insets);
            for _ in 0..30 {
                rt.frame(0.05);
            }
            let mac_rect = rt.presented("sidebar-wordmark").unwrap().0;
            assert!(
                mac_rect[0] >= 80.0,
                "macOS leading=76 must keep wordmark clear of traffic-light 4pt zone (>=80) at {size:?}, got {mac_rect:?}"
            );
        }
    }

    #[test]
    fn sidebar_search_clear_stays_on_current_artist_page() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Search);
        app.query = rune::TextEdit::new("neon");
        app.on_query_changed();
        app.go(Page::Artist("artist-0".into()));

        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));
        assert!(rt.find("sidebar-search-clear").is_some());

        rt.click("sidebar-search-clear");
        rt.frame(0.1);

        assert_eq!(
            rt.state.page,
            Page::Artist("artist-0".into()),
            "clearing sidebar search must not hijack navigation away from the current Artist page"
        );
        assert!(rt.state.query.text.is_empty());
        assert!(rt.find("sidebar-search-clear").is_none());
    }

    #[test]
    fn offline_mode_shows_persistent_pill_that_navigates_to_downloaded() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.offline_mode = true;

        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("top-offline-pill").is_some());
        rt.click("top-offline-pill");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Library(LibTab::Downloaded));
    }

    #[test]
    fn toast_kinds_wrap_within_narrow_windows_and_stay_visible_in_miniplayer_strip() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.show_error_toast(
            "Could not connect to Apple Music right now. Check your network connection and try again shortly.",
        );

        // 1. Narrow 560x520 window: error toast uses alert role and stays within window width.
        let mut rt = Runtime::new(app, view, (560.0, 520.0), Env::default());
        rt.frame(0.0);
        let toast = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("toast"))
            .expect("error toast mounted");
        assert_eq!(toast.role, "alert");
        assert!(
            toast.rect[0] >= 0.0 && toast.rect[0] + toast.rect[2] <= 560.0,
            "toast overflowed 560px window: {:?}",
            toast.rect
        );
        assert!(
            toast.rect[2] <= 441.0,
            "toast exceeded 440px cap: {:?}",
            toast.rect
        );

        // 2. MiniPlayer strip mode (340x84): toast stays completely inside 0..84 vertically!
        rt.update(|s, _| {
            s.mini.active = true;
            s.mini.style = crate::ui::mini::MiniStyle::Strip;
            s.show_info_toast("Live radio isn't playable yet.");
        });
        let mut strip_rt = Runtime::new(rt.state, view, (340.0, 84.0), Env::default());
        strip_rt.frame(0.0);
        let strip_toast = strip_rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("toast"))
            .expect("strip toast mounted");
        assert_eq!(strip_toast.role, "status");
        assert!(
            strip_toast.rect[1] >= 0.0 && strip_toast.rect[1] + strip_toast.rect[3] <= 84.0,
            "toast must stay inside 84px MiniPlayer strip, got {:?}",
            strip_toast.rect
        );
    }

    #[test]
    fn narrow_sidebar_overlay_closes_on_playlist_click_and_hands_search_focus_to_search_input() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.sidebar_overlay = true;

        let mut rt = Runtime::new(app, view, (640.0, 600.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("sidebar").is_some());
        assert!(rt.find("nav-pl-pl-0").is_some());

        // Clicking a playlist in narrow overlay closes the overlay and opens the playlist.
        rt.click("nav-pl-pl-0");
        rt.frame(0.1);
        assert!(!rt.state.sidebar_overlay);
        assert_eq!(rt.state.page, Page::Playlist("pl-0".into()));

        // Focusing search inside the narrow overlay closes it, navigates to Search, and focuses
        // the Search page's primary `search-input`.
        rt.update(|s, _| s.sidebar_overlay = true);
        rt.frame(0.1);
        assert!(rt.find("sidebar-search").is_some());
        rt.click("sidebar-search");
        rt.frame(0.1);
        rt.frame(0.1);
        assert!(!rt.state.sidebar_overlay);
        assert_eq!(rt.state.page, Page::Search);
        assert!(rt.state.search_focused);
        assert!(rt.find("search-input").is_some());
    }

    #[test]
    fn sidebar_selection_flows_in_place_across_destinations_and_settles_idle() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }

        let rect_of = |rt: &Runtime<Lyra>, key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing {key}"))
                .0
        };
        let near = |a: [f32; 4], b: [f32; 4], ctx: &str| {
            assert!(
                a.into_iter().zip(b).all(|(x, y)| (x - y).abs() < 1.5),
                "{ctx}: {a:?} vs {b:?}"
            );
        };

        let home = rect_of(&rt, "nav-home");
        let songs = rect_of(&rt, "nav-songs");
        let settings = rect_of(&rt, "nav-settings");
        near(rect_of(&rt, "nav-home/pill"), home, "initial home pill");

        // Scrollable -> scrollable destination flows smoothly in place without moving rows
        // or lifting above sidebar/player chrome.
        rt.click("nav-songs");
        rt.frame(0.06);
        let mid_songs = rect_of(&rt, "nav-songs/pill");
        assert!(
            home[1] < mid_songs[1] && mid_songs[1] < songs[1],
            "pill should glide between nav-home ({home:?}) and nav-songs ({songs:?}), got {mid_songs:?}"
        );
        near(rect_of(&rt, "nav-home"), home, "nav-home stays put");
        near(rect_of(&rt, "nav-songs"), songs, "nav-songs stays put");
        assert!(rt.drawn_above("sidebar").is_empty());
        assert!(rt.drawn_above("player").is_empty());
        for _ in 0..80 {
            rt.frame(0.02);
        }
        near(rect_of(&rt, "nav-songs/pill"), songs, "settled songs pill");
        assert!(
            !rt.frame(0.02),
            "settled sidebar selection must do no idle work"
        );

        // Scrollable -> footer Settings flows cleanly and settles idle.
        rt.click("nav-settings");
        rt.frame(0.06);
        let mid_settings = rect_of(&rt, "nav-settings/pill");
        assert!(
            songs[1] < mid_settings[1] && mid_settings[1] < settings[1],
            "pill should glide from nav-songs ({songs:?}) to nav-settings ({settings:?}), got {mid_settings:?}"
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        near(
            rect_of(&rt, "nav-settings/pill"),
            settings,
            "settled settings pill",
        );
        assert!(
            !rt.frame(0.02),
            "settled settings selection must do no idle work"
        );

        // Footer Settings -> scrollable Home glides smoothly back into sidebar-scroll.
        rt.click("nav-home");
        rt.frame(0.06);
        let mid_back = rect_of(&rt, "nav-home/pill");
        assert!(
            home[1] < mid_back[1] && mid_back[1] < settings[1],
            "pill should glide from nav-settings ({settings:?}) back to nav-home ({home:?}), got {mid_back:?}"
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        near(rect_of(&rt, "nav-home/pill"), home, "returned home pill");
        assert!(!rt.frame(0.02), "returned selection must settle idle");

        // Navigating to a non-sidebar destination clears the pill without idle work.
        rt.update(|s, _| s.go(Page::Album("album-0".into())));
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let live_sidebar_pills = rt
            .elements()
            .into_iter()
            .filter(|e| {
                !e.exiting
                    && e.key.as_deref() == Some("pill")
                    && e.path.starts_with("root/sidebar/")
            })
            .count();
        assert_eq!(live_sidebar_pills, 0);
        assert!(!rt.frame(0.02));
    }

    #[test]
    fn sidebar_selection_honors_reduced_motion_and_scroll_clipping() {
        // 1. Reduced motion lands selection immediately without mid-flight travel and
        // participates in sidebar memoization versioning.
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.reduce_motion = true;
        let t_normal = app.active_theme(true, 1.0);
        let mut t_reduced = t_normal;
        t_reduced.reduced_motion = true;
        assert_ne!(
            sidebar_version(&app, 0.0, SIDEBAR_W, false, false, t_normal),
            sidebar_version(&app, 0.0, SIDEBAR_W, false, false, t_reduced),
            "sidebar_version must invalidate when reduced_motion changes"
        );

        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.02);
        let songs = rt.presented("nav-songs").expect("nav-songs").0;
        rt.click("nav-songs");
        rt.frame(0.02);
        let pill = rt.presented("nav-songs/pill").expect("reduced pill").0;
        assert!(
            (pill[1] - songs[1]).abs() < 1.0,
            "reduced motion must skip mid-flight travel: pill={pill:?} vs songs={songs:?}"
        );

        // 2. When the active row is scrolled above sidebar-scroll, flying to footer Settings
        // stays clipped below the sidebar header (never crossing search or wordmark).
        let mut scrolled_app = Lyra::new(Backend::mock(), Saved::default());
        scrolled_app.sync = true;
        scrolled_app.boot();
        if let crate::app::Load::Ready(list) = &mut scrolled_app.lib_playlists {
            for i in 10..30 {
                list.push(lyra_core::Playlist {
                    id: format!("pl-extra-{i}"),
                    title: format!("Extra Playlist {i}"),
                    is_library: true,
                    ..lyra_core::Playlist::default()
                });
            }
        }
        let mut srt = Runtime::new(scrolled_app, view, (1280.0, 520.0), Env::default());
        srt.frame(0.0);
        for _ in 0..20 {
            srt.frame(0.02);
        }
        let scroll_rect = srt.presented("sidebar-scroll").expect("sidebar-scroll").0;
        let body_top = srt.presented("sidebar-body").expect("sidebar-body").0[1];
        for _ in 0..8 {
            srt.wheel_event(
                rune::WheelEvent::new(0.0, -120.0).at(scroll_rect[0] + 40.0, scroll_rect[1] + 40.0),
            );
            srt.frame(0.02);
        }
        for _ in 0..20 {
            srt.frame(0.02);
        }
        assert!(
            srt.scroll_offset_f64("sidebar-scroll")
                .is_some_and(|p| p.1 > 60.0),
            "expected sidebar-scroll to scroll past top items"
        );

        srt.click("nav-settings");
        for step in 0..15 {
            srt.frame(0.02);
            if let Some(pill_el) = srt.elements().into_iter().find(|e| {
                !e.exiting
                    && e.key.as_deref() == Some("pill")
                    && e.path.ends_with("nav-settings/pill")
            }) && pill_el.visible[3] > 0.5
            {
                assert!(
                    pill_el.visible[1] >= body_top - 0.5,
                    "step {step}: flying pill visible {:?} crossed above sidebar-body top {body_top}",
                    pill_el.visible
                );
            }
        }
        for _ in 0..40 {
            srt.frame(0.02);
        }
        let settings_rect = srt.presented("nav-settings").expect("nav-settings").0;
        let landed = srt.presented("nav-settings/pill").expect("landed pill").0;
        assert!((landed[1] - settings_rect[1]).abs() < 1.5);
    }

    #[test]
    fn narrow_sidebar_shade_reaches_the_bottom_edge() {
        for appearance in [crate::app::Appearance::Light, crate::app::Appearance::Dark] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.appearance = appearance;
            let mut rt = Runtime::new(app, view, (640.0, 600.0), Env::default());
            for _ in 0..30 {
                rt.frame(0.02);
            }
            rt.click("toggle-sidebar");
            for delta in [0.03, 0.6] {
                rt.frame(delta);
                let (shade, opacity) = rt.presented("sidebar-scrim-fill").expect("shade");
                assert!(opacity > 0.0);
                assert_eq!(shade[1] + shade[3], 600.0);
                let above = rt.drawn_above("sidebar-scrim-fill");
                assert!(
                    above.iter().all(|o| o.rect[1] + o.rect[3] < 599.0),
                    "a strip above the shade at the bottom edge: {above:?}"
                );
            }
        }
    }

    #[test]
    fn narrow_sidebar_overlay_scrim_fades_and_clears_hitbox_without_idle_work() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (640.0, 600.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(rt.find("sidebar").is_none());
        assert!(rt.find("sidebar-scrim").is_none());

        // Open narrow overlay sidebar: scrim fill fades in while hitbox mounts immediately.
        rt.click("toggle-sidebar");
        rt.frame(0.03);
        assert!(rt.state.sidebar_overlay);
        assert!(rt.find("sidebar-scrim").is_some());
        let scrim_in = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("sidebar-scrim-fill") && !e.exiting)
            .expect("scrim fill entering");
        assert!(
            scrim_in.opacity > 0.0 && scrim_in.opacity < 1.0,
            "scrim fill should fade in smoothly, got {}",
            scrim_in.opacity
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let scrim_rest = rt
            .presented("sidebar-scrim-fill")
            .expect("settled scrim fill")
            .1;
        assert!((scrim_rest - 1.0).abs() < 0.02);
        assert!(!rt.frame(0.02), "open narrow overlay must settle idle");

        // Dismiss via scrim hitbox: hitbox drops immediately while fill fades out inert.
        rt.click("sidebar-scrim");
        rt.frame(0.03);
        assert!(!rt.state.sidebar_overlay);
        assert!(
            rt.elements()
                .into_iter()
                .all(|e| e.key.as_deref() != Some("sidebar-scrim")),
            "scrim hitbox must unmount immediately on close"
        );
        let scrim_out = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("sidebar-scrim-fill"))
            .expect("scrim fill fading out");
        assert!(scrim_out.exiting && scrim_out.inert);
        assert!(
            scrim_out.opacity > 0.0 && scrim_out.opacity < 1.0,
            "scrim fill should fade out smoothly, got {}",
            scrim_out.opacity
        );

        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert!(rt.find("sidebar").is_none());
        assert!(
            rt.elements()
                .into_iter()
                .all(|e| e.key.as_deref() != Some("sidebar-scrim-fill"))
        );
        assert!(!rt.frame(0.02), "closed narrow overlay must settle idle");
    }

    #[test]
    fn sidebar_memo_reuses_flattened_span_at_rest_and_follows_swipe() {
        use rune::{GesturePhase, WheelEvent};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        // Text visits count the whole window. Keep the main pane static so lazy
        // Home cards cannot change that count between the cold and cached frames.
        app.home = crate::app::Load::Ready(Vec::new());
        if let crate::app::Load::Ready(list) = &mut app.lib_playlists {
            for i in 10..30 {
                list.push(lyra_core::Playlist {
                    id: format!("pl-memo-{i}"),
                    title: format!("Memo Playlist {i}"),
                    is_library: true,
                    ..lyra_core::Playlist::default()
                });
            }
        }
        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.verify_memos(rune::memo::MemoVerifyMode::STRICT);
        rt.frame(0.0);
        let initial_text_visited = rt.stats.layout_text_visited_nodes;
        for _ in 0..30 {
            rt.frame(0.02);
        }

        let sidebar_els: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting && e.path.starts_with("root/sidebar"))
            .collect();
        let sidebar_nodes = sidebar_els.len();
        let sidebar_visible_text = sidebar_els
            .iter()
            .filter(|e| e.text.is_some() && e.visible[3] > 0.0)
            .count();
        assert!(
            sidebar_nodes >= 40 && sidebar_visible_text >= 20,
            "expected populated sidebar subtree, got nodes={sidebar_nodes}, visible_text={sidebar_visible_text}"
        );
        let rest_x = rt.presented("sidebar").expect("sidebar").0[0];
        let rebuilds0 = rt.stats.rebuilds;

        // Unrelated state change triggers a view rebuild while sidebar inputs stay constant:
        // Rune must reuse the sidebar's flattened span rather than re-solving or re-laying
        // out its text nodes.
        rt.update(|s, _| s.volume = 0.42);
        rt.frame(0.016);
        assert_eq!(rt.stats.rebuilds, rebuilds0 + 1);
        assert!(
            rt.frame_cache_counts().memo_hits >= 1,
            "expected sidebar memo hit"
        );
        let stats = rt.stats;
        assert!(
            stats.layout_solver_visits < sidebar_nodes / 2,
            "sidebar flattened span must skip Taffy re-solve at rest: solver_visits={}, sidebar_nodes={}, stats={stats:?}",
            stats.layout_solver_visits,
            sidebar_nodes
        );
        assert!(
            stats.layout_text_visited_nodes + sidebar_visible_text <= initial_text_visited,
            "sidebar flattened span must skip sidebar text layout at rest: visited={}, visible_sidebar_text={sidebar_visible_text}, initial={initial_text_visited}",
            stats.layout_text_visited_nodes
        );
        assert!(rt.stale_memo_reuses().is_empty());

        // Left trackpad swipe over the sidebar updates sidebar_version and shifts the sidebar.
        let sb_rect = rt.presented("sidebar").expect("sidebar").0;
        let at = (sb_rect[0] + sb_rect[2] * 0.5, sb_rect[1] + 220.0);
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
        rt.frame(0.016);
        assert!(
            rt.frame_cache_counts().memo_misses >= 1,
            "swipe pull must invalidate sidebar_version"
        );
        let pulled_x = rt.presented("sidebar").expect("pulled sidebar").0[0];
        assert!(
            pulled_x < rest_x - 8.0,
            "sidebar must follow left swipe: rest_x={rest_x}, pulled_x={pulled_x}"
        );
        assert!(rt.stale_memo_reuses().is_empty());

        // Cancelling the swipe springs the sidebar back to rest and settles idle.
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(GesturePhase::Ended)
                .cancelled(true),
        );
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let settled_x = rt.presented("sidebar").expect("settled sidebar").0[0];
        assert!((settled_x - rest_x).abs() < 1.0, "{settled_x} vs {rest_x}");
        assert!(rt.state.sidebar_open);
        assert!(!rt.frame(0.02), "sidebar must settle idle after cancel");
    }

    #[test]
    fn narrow_sidebar_overlay_scrim_closes_from_every_darkened_pixel_outside_sidebar_and_bar() {
        use crate::app::PlaybarStyle;
        use crate::queue::Start;

        let click_at = |rt: &mut Runtime<Lyra>, x: f32, y: f32| {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.02);
        };
        let open_overlay = |rt: &mut Runtime<Lyra>| {
            if !rt.state.sidebar_overlay {
                rt.click("toggle-sidebar");
            }
            for _ in 0..50 {
                rt.frame(0.02);
            }
            assert!(rt.state.sidebar_overlay);
        };

        for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            app.playbar_style = style;
            app.load_album("album-0");
            app.play_album("album-0", Start::Track(0));
            let mut rt = Runtime::new(app, view, (640.0, 600.0), Env::default());
            rt.frame(0.0);
            for _ in 0..30 {
                rt.frame(0.02);
            }

            open_overlay(&mut rt);
            let sb = rt.presented("sidebar").expect("sidebar").0;
            let bar = rt.presented("player").expect("player bar").0;
            let bar_mid_y = bar[1] + bar[3] * 0.5;

            // Every darkened region outside the sidebar and play bar dismisses the overlay.
            let mut outside_points = vec![
                ("left of sidebar", (sb[0] * 0.5, sb[1] + 120.0)),
                ("above sidebar", (sb[0] + 40.0, sb[1] * 0.5)),
                ("right of sidebar", (sb[0] + sb[2] + 60.0, 260.0)),
                ("below play bar", (bar[0] + bar[2] * 0.5, 600.0 - 3.0)),
            ];
            if bar[0] > 4.0 {
                outside_points.push(("left of play bar", (bar[0] * 0.5, bar_mid_y)));
            }
            if bar[0] + bar[2] < 636.0 {
                outside_points.push((
                    "right of play bar",
                    ((bar[0] + bar[2] + 640.0) * 0.5, bar_mid_y),
                ));
            }
            if sb[1] + sb[3] + 2.0 < bar[1] {
                outside_points.push((
                    "gap below sidebar",
                    (sb[0] + 40.0, (sb[1] + sb[3] + bar[1]) * 0.5),
                ));
            }

            for (label, (x, y)) in outside_points {
                open_overlay(&mut rt);
                click_at(&mut rt, x, y);
                assert!(
                    !rt.state.sidebar_overlay,
                    "{style:?}: clicking {label} at ({x:.1}, {y:.1}) must close narrow overlay (sb={sb:?}, bar={bar:?})"
                );
            }

            // Clicks inside the play bar still reach playback controls without closing via scrim.
            open_overlay(&mut rt);
            // None of the scrim hitboxes may overlap the macOS traffic-light band inside the
            // sidebar header (`x = 16..76, y = 19..33` for `TOP = 52`).
            for key in [
                "sidebar-scrim",
                "sidebar-scrim-top",
                "sidebar-scrim-left",
                "sidebar-scrim-bottom",
            ] {
                let r = rt
                    .presented(key)
                    .unwrap_or_else(|| panic!("missing {key}"))
                    .0;
                let overlaps_lights =
                    r[0] < 76.0 && r[0] + r[2] > 16.0 && r[1] < 33.0 && r[1] + r[3] > 19.0;
                assert!(
                    !overlaps_lights,
                    "{style:?}: {key} rect {r:?} must not overlap the top-left traffic lights"
                );
            }
            let prev_state = rt.state.status.state;
            rt.click("play-pause");
            rt.frame(0.02);
            assert_ne!(
                rt.state.status.state, prev_state,
                "{style:?}: play bar controls must stay clickable above the scrim"
            );
            assert!(
                rt.state.sidebar_overlay,
                "{style:?}: clicking play bar must not fall through to scrim"
            );

            // Clicks inside the sidebar still hit sidebar controls directly.
            rt.click("nav-albums");
            rt.frame(0.02);
            assert_eq!(rt.state.page, Page::Library(crate::app::LibTab::Albums));
        }
    }
}

#[cfg(test)]
mod frame_tests {
    use rune::{ChromeInsets, Env, Runtime, WindowActions, WindowManagerState};

    use super::{INSET, TOP};
    use crate::app::{Lyra, Panel, Saved};
    use crate::backend::Backend;

    const W: f32 = 1280.0;

    fn lyra(kde: bool, panel: Panel) -> Lyra {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        s.frame_launch.kde = kde;
        s.frame_launch.forced = None;
        s.panel = panel;
        s
    }

    /// A window Rune framed itself, its buttons taking `trailing` points of the top bar.
    fn framed(s: Lyra, trailing: Option<f32>, actions: WindowActions) -> Runtime<Lyra> {
        let mut rt = Runtime::new(s, super::view, (W, 800.0), Env::default());
        if let Some(trailing) = trailing {
            let mut insets = ChromeInsets::default();
            insets.trailing = trailing;
            insets.height = TOP;
            rt.set_chrome_insets(insets);
        }
        rt.set_window_manager_state(WindowManagerState::default().with_actions(actions));
        rt.frame(0.0);
        rt.frame(0.016);
        rt
    }

    fn rect(rt: &Runtime<Lyra>, key: &str) -> Option<[f32; 4]> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .map(|e| e.rect)
    }

    fn labels(rt: &Runtime<Lyra>) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter(|e| e.path.contains("/breeze-caption/") && e.role == "button")
            .filter_map(|e| e.label)
            .collect()
    }

    fn clear_of(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] + a[2] <= b[0] || b[0] + b[2] <= a[0] || a[1] + a[3] <= b[1] || b[1] + b[3] <= a[1]
    }

    #[test]
    fn kde_draws_breeze_buttons_in_a_window_controls_group() {
        let rt = framed(lyra(true, Panel::None), Some(0.0), WindowActions::default());
        let group = rt.find_by_role("group", "Window controls").expect("group");
        assert_eq!(group.key.as_deref(), Some("breeze-caption"));
        assert_eq!(labels(&rt), ["Minimize", "Maximize", "Close"]);
    }

    #[test]
    fn breeze_buttons_follow_the_window_managers_actions() {
        let actions = WindowActions::default()
            .with_minimize(Some(false))
            .with_maximize(Some(false));
        let rt = framed(lyra(true, Panel::None), Some(0.0), actions);
        assert_eq!(labels(&rt), ["Close"]);
    }

    #[test]
    fn no_breeze_buttons_with_the_desktops_frame() {
        // KDE with "Draw Lyra's own window frame" off, Hyprland, Sway, niri, X11: no titlebar of
        // Rune's, so nothing of Lyra's own in the corner.
        for kde in [true, false] {
            let rt = framed(lyra(kde, Panel::Queue), None, WindowActions::default());
            assert!(rect(&rt, "breeze-caption").is_none());
            assert!(rect(&rt, "caption-backdrop").is_none());
        }
    }

    #[test]
    fn inspector_stays_full_height_clear_of_breeze_buttons() {
        let rt = framed(
            lyra(true, Panel::Queue),
            Some(0.0),
            WindowActions::default(),
        );
        let panel = rect(&rt, "inspector").expect("inspector");
        assert_eq!(panel[1], INSET);
        let caption = rect(&rt, "breeze-caption").expect("buttons");
        let close = rect(&rt, "close-drawer").expect("close");
        assert!(clear_of(caption, close), "{caption:?} vs {close:?}");
        // Over the panel's glass, the buttons need no capsule of their own.
        assert!(rect(&rt, "caption-backdrop").is_none());
    }

    #[test]
    fn inspector_header_clears_gnomes_close_button() {
        let room = 41.0;
        let rt = framed(
            lyra(false, Panel::Lyrics),
            Some(room),
            WindowActions::default(),
        );
        let panel = rect(&rt, "inspector").expect("inspector");
        assert_eq!(panel[1], INSET);
        let close = rect(&rt, "close-drawer").expect("close");
        assert!(close[0] + close[2] <= W - room, "{close:?}");
        assert!(rect(&rt, "breeze-caption").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rune_buttons_get_the_scroll_capsule_over_the_page() {
        let room = 41.0;
        let rt = framed(
            lyra(false, Panel::None),
            Some(room),
            WindowActions::default(),
        );
        let glass = rect(&rt, "caption-backdrop").expect("capsule");
        assert_eq!(glass[0] + glass[2], W - 7.0);
        assert_eq!(glass[2], room - 7.0);
        assert_eq!(glass[1] + glass[3] / 2.0, TOP / 2.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn settings_offers_the_frame_choice_only_where_it_does_something() {
        let settings = |kde, asked, trailing| {
            let mut s = lyra(kde, Panel::None);
            s.frame_launch.own_frame = asked;
            s.go(crate::app::Page::Settings);
            let rt = framed(s, trailing, WindowActions::default());
            rect(&rt, "own-frame-switch").is_some()
        };
        // Lyra's frame on KDE, and the desktop's frame anywhere.
        assert!(settings(true, true, Some(0.0)));
        assert!(settings(false, false, None));
        // GNOME: Rune draws a frame Lyra did not ask for, with nothing to go back to.
        assert!(!settings(false, false, Some(41.0)));
    }
}
