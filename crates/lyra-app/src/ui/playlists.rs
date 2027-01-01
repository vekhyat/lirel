//! Sidebar playlist pins and order: an Apple Music-style Pins section, cover art, and
//! drag or menu reordering. Favorite Songs / Favourite Songs is an Apple-managed library
//! playlist: it gets a star instead of cover art, and it is never deleted or renamed.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use lyra_core::{Playlist, PlaylistFolder};
use rune::{
    Color, Cursor, Drag, El, Phase, PopupItem, PopupMenu, Transition, Tx, col, el, row, text,
};

use crate::app::{LibTab, Lyra, Page, PlaylistDrag, PlaylistMenu};
use crate::icons;
use crate::smart_playlist::{RuleField, SmartPlaylist};
use crate::theme::{self, Theme};

use super::kit::{self, ChildOpt, ic};
use super::{ActiveSelection, section_header, sidebar_selection_pill};

const ART: f32 = 22.0;
const ART_R: f32 = 5.0;
const ROW_H: f32 = 30.0;
/// Row height plus the list's 1 pt gap. Drag steps are measured in this stride.
const STRIDE: f32 = 31.0;
pub(super) const REORDER_SLOP: f32 = 6.0;

pub(super) fn is_drag_armed(d: &PlaylistDrag) -> bool {
    d.applied != 0 || d.dy.abs() >= REORDER_SLOP
}

static FAVORITE_STAR: rune::Icon = rune::Icon {
    name: "favorite-songs",
    view: 24.0,
    body: r#"<path d="M12 2.7c.28 0 .53.16.66.41l2.55 5.18 5.72.83c.62.09.87.86.42 1.3l-4.14 4.03.98 5.7c.1.62-.55 1.09-1.1.8L12 18.25 7.01 20.95c-.55.29-1.2-.18-1.1-.8l.98-5.7-4.14-4.03c-.45-.44-.2-1.21.42-1.3l5.72-.83 2.55-5.18c.13-.25.38-.41.66-.41z" fill="currentColor"/>"#,
};

struct Line {
    id: &'static str,
    title: &'static str,
    enabled: bool,
}

pub use crate::app::is_favorite_songs;

fn menu_lines(pinned: bool, index: usize, len: usize, can_delete: bool) -> Vec<Line> {
    let mut lines = vec![
        Line {
            id: "pin",
            title: if pinned {
                tr!("action.unpin")
            } else {
                tr!("action.pin")
            },
            enabled: true,
        },
        Line {
            id: "up",
            title: tr!("action.move_up"),
            enabled: index > 0,
        },
        Line {
            id: "down",
            title: tr!("action.move_down"),
            enabled: index + 1 < len,
        },
    ];
    if can_delete {
        lines.push(Line {
            id: "delete",
            title: tr!("action.delete_playlist"),
            enabled: true,
        });
    }
    lines
}

fn section_place(s: &Lyra, id: &str) -> (usize, usize) {
    let want_pinned = s.is_playlist_pinned(id);
    let ids = s.playlist_section_ids(want_pinned);
    match ids.iter().position(|p| p == id) {
        Some(i) => (i, ids.len()),
        None => (0, 1),
    }
}

fn apply_menu(s: &mut Lyra, id: &str, action: &str) {
    s.playlist_menu = None;
    match action {
        "pin" => s.toggle_playlist_pin(id),
        "up" => s.move_playlist(id, -1),
        "down" => s.move_playlist(id, 1),
        "delete" => s.open_delete_playlist(id),
        _ => {}
    }
}

fn open_menu(s: &mut Lyra, tx: &mut Tx, id: &str, anchor: String) {
    let (index, len) = section_place(s, id);
    let lines = menu_lines(
        s.is_playlist_pinned(id),
        index,
        len,
        s.can_delete_playlist(id),
    );
    if rune::popup_menu_supported() {
        let mut menu = PopupMenu::new();
        for line in lines {
            menu = menu.item(PopupItem::new(line.id, line.title).enabled(line.enabled));
        }
        let id = id.to_string();
        tx.popup_menu(menu, anchor, move |s: &mut Lyra, picked, _| {
            if let Some(action) = picked {
                apply_menu(s, &id, action);
            }
        });
        return;
    }
    s.playlist_menu = Some(PlaylistMenu {
        id: id.to_string(),
        anchor,
    });
    tx.focus("pl-menu-pin", true);
}

/// Quiet right-aligned circular action button in the `Playlists` sidebar header.
fn section_action_btn(
    key: &str,
    icon: &'static rune::Icon,
    icon_size: f32,
    title: &str,
    t: Theme,
    on_press: impl Fn(&mut Lyra, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .size(22.0, 22.0)
        .radius(11.0)
        .center()
        .role("button")
        .label(title)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover_group()
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.92)
        .motion(theme::SNAP)
        .on_press(on_press)
        .child(ic(icon, icon_size, t.text3).group_color(t.text))
}

fn smart_playlist_icon(sp: &SmartPlaylist) -> &'static rune::Icon {
    if sp.rules.is_empty() {
        return &icons::SLIDERS;
    }
    if sp.rules.iter().all(|r| r.field == RuleField::DateAddedDays) {
        return &icons::CLOCK;
    }
    if sp
        .rules
        .iter()
        .all(|r| matches!(r.field, RuleField::Lossless | RuleField::HiResLossless))
    {
        return &icons::WAVE;
    }
    if sp.rules.iter().all(|r| r.field == RuleField::DolbyAtmos) {
        return &icons::DOLBY;
    }
    if sp.rules.iter().all(|r| r.field == RuleField::Favorite) {
        return &icons::STAR;
    }
    &icons::SLIDERS
}

fn smart_playlist_row(
    s: &Lyra,
    sp: &SmartPlaylist,
    selection: &mut ActiveSelection,
    t: Theme,
) -> El {
    let on = matches!(&s.page, Page::SmartPlaylist(cur) if cur == &sp.id);
    let claimed = selection.claim(on);
    let pill = on.then(|| sidebar_selection_pill(8.0, claimed, t));
    let id = sp.id.clone();
    let tile_bg = if on {
        t.accent
    } else if t.dark {
        Color::WHITE.alpha(0.075)
    } else {
        Color::BLACK.alpha(0.055)
    };
    let badge = el()
        .size(ART, ART)
        .radius(ART_R)
        .continuous_corners()
        .clip_rounded(ART_R)
        .fill(tile_bg)
        .border(t.hair, if on { Color::TRANSPARENT } else { t.art_border })
        .center()
        .child(ic(
            smart_playlist_icon(sp),
            12.0,
            if on { Color::WHITE } else { t.accent_text },
        ));

    row()
        .key(format!("smart-pl-{}", sp.id))
        .w_full()
        .h(ROW_H)
        .px(6.0)
        .gap(7.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .role("tab")
        .label(sp.shown_name())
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
            s.go(Page::SmartPlaylist(id.clone()));
        })
        .child_opt(pill)
        .child(el().key("art").a11y_hidden().child(badge))
        .child(
            text(sp.shown_name())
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

/// Sidebar Pins and unified Playlists sections (including nested Apple Music folders and
/// Smart Playlists). Folders are read-only browsing; pins stay in their own section.
pub(super) fn sections(s: &Lyra, selection: &mut ActiveSelection, t: Theme) -> Option<El> {
    let has_library = s.lib_playlists.ready().is_some();
    if !has_library && s.smart_playlists.is_empty() {
        return None;
    }
    let ordered = if has_library {
        s.ordered_playlists()
    } else {
        Vec::new()
    };
    let show_folders = has_library && s.has_playlist_folders();
    let filed: HashSet<&str> = if show_folders {
        s.filed_playlist_ids()
    } else {
        HashSet::new()
    };
    let mut pinned_rows = Vec::new();
    let mut rest_rows = Vec::with_capacity(ordered.len());
    for p in ordered {
        if s.is_playlist_pinned(&p.id) {
            pinned_rows.push(p);
        } else if !show_folders || !filed.contains(p.id.as_str()) {
            rest_rows.push(p);
        }
    }
    preview_drag_order(s, &mut pinned_rows);
    preview_drag_order(s, &mut rest_rows);
    // Keep Pins and Playlists rows in one column so pinning, unpinning, and menu reordering glide
    // smoothly on the sidebar's inherited layout spring without per-row matched-geometry overhead.
    let mut list = col().key("sec-pl-block").w_full().gap(1.0);
    if !pinned_rows.is_empty() {
        let (fade_in, fade_out) = theme::quick_fade();
        list = list.child(
            section_header("sec-pins", tr!("player.pins"), 12.0, t)
                .transition(Transition::opacity())
                .transition_opacity_motion(fade_in, fade_out),
        );
        for (i, p) in pinned_rows.iter().enumerate() {
            list = list.child(playlist_row(s, p, i, pinned_rows.len(), 0.0, selection, t));
        }
    }
    list = list.child(playlists_header(s, selection, t));
    if show_folders && let Some(folders) = s.playlist_folders.ready() {
        let by_id: HashMap<&str, &Playlist> = s
            .lib_playlists
            .ready()
            .into_iter()
            .flatten()
            .map(|playlist| (playlist.id.as_str(), playlist))
            .collect();
        let mut seen = HashSet::new();
        let mut folder_rows = Vec::new();
        sidebar_folder_rows(
            s,
            folders,
            None,
            0,
            &mut seen,
            &by_id,
            selection,
            t,
            &mut folder_rows,
        );
        for row in folder_rows {
            list = list.child(row);
        }
    }
    for (i, p) in rest_rows.iter().enumerate() {
        list = list.child(playlist_row(s, p, i, rest_rows.len(), 0.0, selection, t));
    }
    for (i, sp) in s.smart_playlists.iter().enumerate() {
        if !sp.id.is_empty() && s.smart_playlists[..i].iter().any(|prev| prev.id == sp.id) {
            continue;
        }
        list = list.child(smart_playlist_row(s, sp, selection, t));
    }
    Some(list)
}

fn playlists_header(s: &Lyra, selection: &mut ActiveSelection, t: Theme) -> El {
    let on = s.page == Page::Library(LibTab::Playlists);
    let claimed = selection.claim(on);
    let pill = on.then(|| sidebar_selection_pill(6.0, claimed, t));
    let title_btn = row()
        .key("nav-playlists")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(22.0)
        .px(4.0)
        .gap(3.0)
        .center_y()
        .radius(6.0)
        .continuous_corners()
        .role("tab")
        .label(tr!("label.playlists"))
        .checked(on)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover_group()
        .hover(if on {
            Color::TRANSPARENT
        } else {
            t.glass.hover
        })
        .press(t.press)
        .motion(theme::SNAP)
        .on_press(|s: &mut Lyra| {
            s.sidebar_overlay = false;
            s.go(Page::Library(LibTab::Playlists));
        })
        .child_opt(pill)
        .child(
            text(tr!("label.playlists"))
                .key("label")
                .font(theme::SIDEBAR_SECTION)
                .color(if on { t.accent_text } else { t.text3 })
                .group_color(if on { t.accent_text } else { t.text })
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            (if on {
                ic(&icons::CHEVRON_RIGHT, 11.0, t.accent_text).a11y_hidden()
            } else {
                ic(&icons::CHEVRON_RIGHT, 11.0, t.text2)
                    .group_opacity(0.0, 1.0)
                    .a11y_hidden()
            })
            .key("chevron"),
        );

    let actions = row()
        .gap(2.0)
        .center_y()
        .child(section_action_btn(
            "new-smart-playlist",
            &icons::SLIDERS,
            12.0,
            tr!("action.new_smart_playlist"),
            t,
            |s: &mut Lyra, tx: &mut Tx| {
                s.sidebar_overlay = false;
                s.open_new_smart_playlist_editor();
                tx.focus("sp-name-input", true);
            },
        ))
        .child(section_action_btn(
            "playlist-add",
            &icons::PLUS,
            12.5,
            tr!("action.new_playlist"),
            t,
            |s: &mut Lyra, tx: &mut Tx| {
                s.sidebar_overlay = false;
                s.open_new_playlist(Vec::new());
                tx.focus("new-playlist-name", true);
            },
        ));
    row()
        .key("sec-pl")
        .w_full()
        .pt(12.0)
        .pb(2.0)
        .pl(2.0)
        .pr(6.0)
        .child(
            row()
                .w_full()
                .h(22.0)
                .gap(4.0)
                .center_y()
                .child(title_btn)
                .child(actions),
        )
}

fn folder_display_name(folder: &PlaylistFolder) -> String {
    let name = folder.name.trim();
    if name.is_empty() {
        tr!("folder.untitled").to_string()
    } else {
        name.to_string()
    }
}

fn sidebar_folder_row(folder: &PlaylistFolder, depth: usize, open: bool, t: Theme) -> El {
    let name = folder_display_name(folder);
    let label = if open {
        tr!("folder.collapse", folder = name.clone())
    } else {
        tr!("folder.expand", folder = name.clone())
    };
    let id = folder.id.clone();
    row()
        .key(format!("nav-folder-{}", folder.id))
        .w_full()
        .h(ROW_H)
        .pl(6.0 + depth as f32 * 12.0)
        .pr(6.0)
        .gap(5.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .role("button")
        .label(&label)
        .checked(open)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.glass.hover)
        .press(t.press)
        .motion(theme::SNAP)
        .on_press(move |s: &mut Lyra| s.toggle_playlist_folder(&id))
        .child(ic(
            if open {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            },
            11.0,
            t.text3,
        ))
        .child(ic(&icons::FOLDER, 14.0, t.text3))
        .child(
            text(name)
                .key("label")
                .font(theme::SIDEBAR_ITEM)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
}

fn sidebar_folder_message(id: &str, depth: usize, message: &str, t: Theme) -> El {
    text(message)
        .key(format!("nav-folder-empty-{id}"))
        .pl(24.0 + depth as f32 * 12.0)
        .pr(6.0)
        .h(22.0)
        .font(theme::SMALL)
        .color(t.text3)
        .truncate()
}

#[allow(clippy::too_many_arguments)]
fn sidebar_folder_rows(
    s: &Lyra,
    folders: &[PlaylistFolder],
    parent: Option<&str>,
    depth: usize,
    seen: &mut HashSet<String>,
    by_id: &HashMap<&str, &Playlist>,
    selection: &mut ActiveSelection,
    t: Theme,
    out: &mut Vec<El>,
) {
    if depth >= 64 {
        return;
    }
    for folder in folders {
        if folder.parent.as_deref() != parent || folder.id.trim().is_empty() {
            continue;
        }
        if !seen.insert(folder.id.clone()) {
            continue;
        }
        let open = s.is_playlist_folder_open(&folder.id);
        out.push(sidebar_folder_row(folder, depth, open, t));
        if !open {
            continue;
        }
        let before = out.len();
        sidebar_folder_rows(
            s,
            folders,
            Some(&folder.id),
            depth + 1,
            seen,
            by_id,
            selection,
            t,
            out,
        );
        let mut had_playlist = false;
        let mut had_pinned = false;
        for id in &folder.playlists {
            if s.is_playlist_pinned(id) {
                had_pinned = true;
                continue;
            }
            let Some(playlist) = by_id.get(id.as_str()) else {
                continue;
            };
            had_playlist = true;
            out.push(playlist_row(
                s,
                playlist,
                0,
                1,
                (depth + 1) as f32 * 12.0,
                selection,
                t,
            ));
        }
        if out.len() == before && !had_playlist {
            let message = if had_pinned {
                tr!("folder.pinned_only")
            } else {
                tr!("folder.empty")
            };
            out.push(sidebar_folder_message(&folder.id, depth, message, t));
        }
    }
}

fn playlist_row(
    s: &Lyra,
    p: &Playlist,
    index: usize,
    len: usize,
    indent: f32,
    selection: &mut ActiveSelection,
    t: Theme,
) -> El {
    let id: Rc<str> = Rc::from(p.id.as_str());
    let on = matches!(&s.page, Page::Playlist(cur) if cur == &p.id);
    let claimed = selection.claim(on);
    let row_key = format!("nav-pl-{}", p.id);
    let more_key = format!("nav-pl-{}-more", p.id);
    let menu_open = s.playlist_menu.as_ref().is_some_and(|m| m.id == p.id);
    let drag = s.playlist_drag.as_ref().filter(|d| d.id == p.id);
    let armed = drag.is_some_and(is_drag_armed);
    let lift = drag
        .filter(|_| armed)
        .map_or(0.0, |d| d.dy - d.applied as f32 * STRIDE);
    // Keep the dragged row's active backdrop static while lifted/raised so drag offsets
    // and reorders never fight a matched-geometry flight.
    let pill = on.then(|| sidebar_selection_pill(8.0, claimed && !armed, t));

    let mark = if is_favorite_songs(p) {
        el().size(ART, ART)
            .radius(ART_R)
            .continuous_corners()
            .clip_rounded(ART_R)
            .fill(Color::srgb(0xFA2D48))
            .border(t.hair, t.art_border)
            .center()
            .child(ic(&FAVORITE_STAR, 12.5, Color::WHITE))
    } else {
        kit::artwork(s, p.artwork.as_ref(), ART, ART, ART_R, t)
    };

    let open_id = Rc::clone(&id);
    let more_anchor = more_key.clone();
    let mut more = el()
        .key(more_key)
        .size(22.0, 22.0)
        .radius(11.0)
        .center()
        .role("button")
        .label(tr!("player.playlist_more", title = p.title))
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.glass.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra, tx: &mut Tx| {
            open_menu(s, tx, &open_id, more_anchor.clone());
        })
        .child(ic(&icons::MORE, 13.0, t.text2));
    more = if menu_open {
        more.opacity(1.0)
    } else {
        more.group_opacity(0.0, 1.0)
    };

    let nav_id = Rc::clone(&id);
    let drag_id = Rc::clone(&id);
    let menu_anchor = row_key.clone();
    let mut row = row()
        .key(row_key)
        .w_full()
        .h(ROW_H)
        .pl(6.0 + indent)
        .pr(6.0)
        .gap(7.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .role("tab")
        .label(&p.title)
        .checked(on)
        .focusable(true)
        .cursor(if armed {
            Cursor::Grabbing
        } else {
            Cursor::Grab
        })
        .hover(if on {
            Color::TRANSPARENT
        } else {
            t.glass.hover
        })
        .press(t.press)
        .click_slop(REORDER_SLOP)
        .on_press(move |s: &mut Lyra| {
            s.playlist_menu = None;
            s.sidebar_overlay = false;
            s.go(Page::Playlist(nav_id.to_string()));
        })
        .on_secondary_press(move |s: &mut Lyra, _press, tx: &mut Tx| {
            open_menu(s, tx, &id, menu_anchor.clone());
        })
        .on_drag(move |s: &mut Lyra, d: &mut Drag, tx: &mut Tx| {
            drag_row(s, &drag_id, index, len, d, tx);
        })
        .child_opt(pill)
        .child(el().key("art").a11y_hidden().child(mark))
        .child(
            text(&p.title)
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
        .child(more);
    if armed {
        row = row.offset(0.0, lift).raise().offset_motion(theme::SNAP);
    }
    row
}

fn preview_drag_order<'a>(s: &Lyra, rows: &mut Vec<&'a Playlist>) {
    let Some(drag) = s.playlist_drag.as_ref() else {
        return;
    };
    if drag.applied == 0 {
        return;
    }
    let Some(from) = rows.iter().position(|p| p.id == drag.id) else {
        return;
    };
    let to = (drag.origin + drag.applied).clamp(0, rows.len().saturating_sub(1) as i32) as usize;
    if from == to || to > rows.len() - 1 {
        return;
    }
    let row = rows.remove(from);
    rows.insert(to, row);
}

fn drag_row(s: &mut Lyra, id: &str, index: usize, len: usize, d: &mut Drag, tx: &mut Tx) {
    match d.phase {
        Phase::Down => {
            s.playlist_drag = Some(PlaylistDrag {
                id: id.to_string(),
                origin: index as i32,
                applied: 0,
                dy: 0.0,
            });
        }
        Phase::Move => {
            let Some(drag) = s.playlist_drag.as_mut().filter(|drag| drag.id == id) else {
                return;
            };
            drag.dy = d.dy;
            if !is_drag_armed(drag) {
                return;
            }
            tx.instant();
            let max = len.saturating_sub(1) as i32;
            // Preview the target slot without mutating pins, playlist order, or the server.
            drag.applied = ((d.dy / STRIDE).round() as i32).clamp(-drag.origin, max - drag.origin);
        }
        Phase::Up => {
            if let Some(drag) = s.playlist_drag.take() {
                if is_drag_armed(&drag) {
                    tx.instant();
                }
                if !d.cancelled() && drag.applied != 0 {
                    s.move_playlist(&drag.id, drag.applied);
                }
            }
        }
    }
}

/// In-app menu (Linux and other hosts without a native pop-up). Mounted outside the
/// sidebar clip, hanging from the row or the "…" button that opened it.
pub fn menu(s: &Lyra, m: &PlaylistMenu, t: Theme) -> El {
    let (index, len) = section_place(s, &m.id);
    let lines = menu_lines(
        s.is_playlist_pinned(&m.id),
        index,
        len,
        s.can_delete_playlist(&m.id),
    );
    let id: Rc<str> = Rc::from(m.id.as_str());
    let mut list = col().key("pl-menu-items").w(188.0).px(5.0).py(5.0);
    for line in lines {
        if line.id == "up" {
            list = list.child(kit::padded_divider(8.0, 4.0, t.sep, t).key("pl-menu-sep"));
        }
        let id = Rc::clone(&id);
        let action = line.id;
        list = list.child(kit::menu_row(
            &format!("pl-menu-{}", line.id),
            line.title,
            line.enabled,
            28.0,
            None,
            t,
            move |s: &mut Lyra, _| apply_menu(s, &id, action),
        ));
    }
    kit::menu_popover(
        list,
        "pl-menu",
        Some(tr!("label.playlist_options")),
        m.anchor.clone(),
        t,
        |s| s.playlist_menu = None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(title: &str, library: bool) -> Playlist {
        Playlist {
            title: title.into(),
            is_library: library,
            ..Playlist::default()
        }
    }

    #[test]
    fn favorite_songs_matches_either_spelling_and_the_library_flag() {
        assert!(is_favorite_songs(&pl("Favorite Songs", true)));
        assert!(is_favorite_songs(&pl("Favourite Songs", true)));
        assert!(is_favorite_songs(&pl("  favorite songs  ", true)));
        assert!(!is_favorite_songs(&pl("Favorite Songs", false)));
        assert!(!is_favorite_songs(&pl("Favourites Mix", true)));
        assert!(!is_favorite_songs(&pl("My Favorite Songs", true)));
    }

    #[test]
    fn menu_offers_pin_move_and_delete_only_for_editable_playlists() {
        for (pinned, index, len) in [(false, 1, 3), (true, 0, 2), (true, 1, 1)] {
            let lines = menu_lines(pinned, index, len, false);
            let ids: Vec<_> = lines.iter().map(|l| l.id).collect();
            assert_eq!(ids, ["pin", "up", "down"]);
            assert_eq!(lines[0].title, if pinned { "Unpin" } else { "Pin" });
            assert_eq!(lines[1].enabled, index > 0);
            assert_eq!(lines[2].enabled, index + 1 < len);
            let deletable = menu_lines(pinned, index, len, true);
            let ids: Vec<_> = deletable.iter().map(|l| l.id).collect();
            assert_eq!(ids, ["pin", "up", "down", "delete"]);
            assert_eq!(deletable[3].title, "Delete Playlist…");
            assert!(deletable[3].enabled);
            assert!(!ids.contains(&"rename"));
        }
    }

    #[test]
    fn clicking_playlists_sidebar_header_opens_overview_with_view_toggle() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("nav-playlists").is_some());
        assert!(rt.find("new-smart-playlist").is_some());
        assert!(rt.find("playlist-add").is_some());

        rt.click("nav-playlists");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Library(LibTab::Playlists));
        assert!(rt.find("playlists-view-toggle").is_some());
        assert!(rt.find("playlists-view-grid").is_some());
        assert!(rt.find("playlists-view-list").is_some());

        // Action buttons on the right of the header remain independently clickable.
        rt.click("playlist-add");
        rt.frame(0.1);
        assert!(rt.state.new_playlist.is_some());
        assert!(rt.find("new-playlist-close").is_some());
        rt.click("new-playlist-close");
        rt.frame(0.1);
        assert!(rt.state.new_playlist.is_none());
    }

    #[test]
    fn sidebar_selection_flows_across_playlists_header_pins_and_smart_playlists_and_deduplicates() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.toggle_playlist_pin("pl-0");
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }

        let rect_of = |rt: &Runtime<Lyra>, key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing {key}"))
                .0
        };
        let live_sidebar_pills = |rt: &Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .filter(|e| {
                    !e.exiting
                        && e.key.as_deref() == Some("pill")
                        && e.path.starts_with("root/sidebar/")
                })
                .count()
        };

        // Home -> pinned playlist glides smoothly (playlist click must not suppress animation).
        let home = rect_of(&rt, "nav-home");
        let pins_hdr = rect_of(&rt, "sec-pins");
        let pl_hdr = rect_of(&rt, "sec-pl");
        let pl0 = rect_of(&rt, "sec-pl-block/nav-pl-pl-0");
        assert!(pins_hdr[1] < pl0[1] && pl0[1] < pl_hdr[1]);
        rt.click("nav-pl-pl-0");
        rt.frame(0.06);
        let mid_pl0 = rect_of(&rt, "sec-pl-block/nav-pl-pl-0/pill");
        assert!(
            home[1] < mid_pl0[1] && mid_pl0[1] < pl0[1],
            "pill should glide into pinned playlist: home={home:?}, mid={mid_pl0:?}, pl0={pl0:?}"
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert_eq!(live_sidebar_pills(&rt), 1);
        assert!(!rt.frame(0.02));

        // Pinned playlist -> Playlists header button morphs smoothly.
        let hdr = rect_of(&rt, "nav-playlists");
        rt.click("nav-playlists");
        rt.frame(0.06);
        let mid_hdr = rect_of(&rt, "nav-playlists/pill");
        assert!(
            pl0[1] < mid_hdr[1] && mid_hdr[1] < hdr[1],
            "pill should glide into nav-playlists: pl0={pl0:?}, mid={mid_hdr:?}, hdr={hdr:?}"
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let landed_hdr = rect_of(&rt, "nav-playlists/pill");
        assert!((landed_hdr[3] - hdr[3]).abs() < 1.5);

        // Playlists header -> unpinned playlist pl-1, then pin pl-1 while active.
        rt.click("nav-pl-pl-1");
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let pl1_unpinned = rect_of(&rt, "sec-pl-block/nav-pl-pl-1");
        rt.update(|s, _| s.toggle_playlist_pin("pl-1"));
        rt.frame(0.0);
        rt.frame(0.06);
        let mid_row = rect_of(&rt, "sec-pl-block/nav-pl-pl-1");
        let mid_pin = rect_of(&rt, "sec-pl-block/nav-pl-pl-1/pill");
        assert!(
            (mid_pin[1] - mid_row[1]).abs() < 1.5,
            "active pill should ride with gliding row: row={mid_row:?}, pill={mid_pin:?}"
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let pl1_pinned = rect_of(&rt, "sec-pl-block/nav-pl-pl-1");
        assert!(
            pl1_pinned[1] < mid_row[1] && mid_row[1] < pl1_unpinned[1],
            "pinning active playlist should glide row from Playlists ({pl1_unpinned:?}) to Pins ({pl1_pinned:?}), got {mid_row:?}"
        );
        assert!(
            pl1_pinned[1] < mid_pin[1] && mid_pin[1] < pl1_unpinned[1],
            "pinning active playlist should glide pill from Playlists ({pl1_unpinned:?}) to Pins ({pl1_pinned:?}), got {mid_pin:?}"
        );
        assert_eq!(live_sidebar_pills(&rt), 1);

        // Duplicate pinned and smart-playlist IDs never create duplicate live pills.
        rt.update(|s, _| {
            s.pinned_playlists.push("pl-1".into());
            if let Some(first) = s.smart_playlists.first().cloned() {
                s.smart_playlists.push(first);
            }
        });
        rt.frame(0.02);
        assert_eq!(live_sidebar_pills(&rt), 1);
        rt.click("smart-pl-smart-recent-30");
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert_eq!(live_sidebar_pills(&rt), 1);
        assert!(!rt.frame(0.02));
    }

    #[test]
    fn dragging_active_playlist_row_keeps_selection_stable_and_resumes_continuity_after_drop() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Playlist("pl-0".into()));
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }

        let start_row = rt.presented("nav-pl-pl-0").expect("pl-0").0;
        let (cx, cy) = (start_row[0] + 40.0, start_row[1] + start_row[3] * 0.5);

        rt.pointer_down(cx, cy);
        rt.frame(0.016);
        assert!(
            rt.state
                .playlist_drag
                .as_ref()
                .is_some_and(|d| !is_drag_armed(d)),
            "pointer down before slop should not arm drag"
        );

        let drop_y = cy + STRIDE + 8.0;
        rt.pointer_move(cx, drop_y);
        rt.frame(0.016);
        assert!(
            rt.state.playlist_drag.as_ref().is_some_and(is_drag_armed),
            "drag past slop should arm"
        );
        let dragged_row = rt.presented("nav-pl-pl-0").expect("dragged pl-0").0;
        let dragged_pill = rt.presented("nav-pl-pl-0/pill").expect("dragged pill").0;
        assert!(
            (dragged_pill[1] - dragged_row[1]).abs() < 1.5,
            "active pill must stay locked to dragged row: pill={dragged_pill:?} vs row={dragged_row:?}"
        );

        rt.pointer_up(cx, drop_y);
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert!(rt.state.playlist_drag.is_none());
        let dropped_row = rt.presented("nav-pl-pl-0").expect("dropped pl-0").0;
        assert!(
            dropped_row[1] > start_row[1] + STRIDE * 0.5,
            "pl-0 should have moved down: start={start_row:?} -> dropped={dropped_row:?}"
        );
        let dropped_pill = rt.presented("nav-pl-pl-0/pill").expect("dropped pill").0;
        assert!((dropped_pill[1] - dropped_row[1]).abs() < 1.5);
        assert!(!rt.frame(0.02), "dropped row must settle idle");

        // After drop, clicking nav-home smoothly glides the pill back up from the dropped position.
        let home = rt.presented("nav-home").expect("nav-home").0;
        rt.click("nav-home");
        rt.frame(0.06);
        let mid_home = rt.presented("nav-home/pill").expect("returning pill").0;
        assert!(
            home[1] < mid_home[1] && mid_home[1] < dropped_row[1],
            "pill should glide from dropped pl-0 ({dropped_row:?}) to nav-home ({home:?}), got {mid_home:?}"
        );
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02));
    }

    /// Opens the playlist's "…" menu and picks `action`, in the system's menu on macOS and
    /// Windows and in Lirel's own elsewhere. Ends one frame after the pick.
    fn pick_from_menu(rt: &mut rune::Runtime<Lyra>, playlist: &str, action: &str) {
        rt.click(&format!("nav-pl-{playlist}-more"));
        rt.frame(0.05);
        if rune::popup_menu_supported() {
            assert!(rt.state.playlist_menu.is_none(), "two menus opened");
            rt.resolve_popup(Some(action))
                .unwrap_or_else(|e| panic!("cannot pick {action:?} for {playlist}: {e}"));
            rt.frame(1.0 / 60.0);
        } else {
            rt.click(&format!("pl-menu-{action}"));
        }
    }

    #[test]
    fn pinned_playlist_drag_previews_and_commits_one_final_move_or_cancels_without_write() {
        use std::sync::Arc;

        use crate::app::{Load, Saved};
        use crate::backend::Backend;
        use lyra_core::Catalog;
        use lyra_core::mock::MockCatalog;
        use rune::{Env, Runtime};

        let mock = Arc::new(MockCatalog::default());
        let mut be = Backend::mock();
        be.catalog = mock.clone();
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.boot();
        app.lib_playlists = Load::Ready(mock.library_playlists().unwrap());
        app.toggle_playlist_pin("pl-0");
        app.toggle_playlist_pin("pl-1");
        app.toggle_playlist_pin("pl-2");
        assert_eq!(app.pinned_playlists, ["pl-0", "pl-1", "pl-2"]);

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }
        let before = rt.state.pinned_playlists.clone();
        let writes = mock.playlist_pin_moves();
        let start = rt.presented("nav-pl-pl-2").expect("pl-2").0;
        let (cx, cy) = (start[0] + 40.0, start[1] + start[3] * 0.5);
        rt.pointer_down(cx, cy);
        rt.frame(0.016);
        for dy in [-STRIDE - 4.0, -STRIDE * 2.0 - 4.0] {
            rt.pointer_move(cx, cy + dy);
            rt.frame(0.016);
            assert_eq!(
                rt.state.pinned_playlists, before,
                "crossing a slot during drag must only preview"
            );
            assert_eq!(
                mock.playlist_pin_moves(),
                writes,
                "no server write before release"
            );
        }
        assert!(
            rt.state
                .playlist_drag
                .as_ref()
                .is_some_and(|d| d.applied == -2)
        );
        // Preview places the dragged row above the other two pinned rows.
        let preview_2 = rt.presented("nav-pl-pl-2").expect("preview pl-2").0;
        let preview_0 = rt.presented("nav-pl-pl-0").expect("preview pl-0").0;
        assert!(preview_2[1] < preview_0[1]);

        rt.pointer_up(cx, cy - STRIDE * 2.0 - 4.0);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(rt.state.playlist_drag.is_none());
        assert_eq!(
            mock.playlist_pin_moves(),
            writes + 1,
            "a multi-slot drag commits one final account move"
        );
        assert_eq!(rt.state.pinned_playlists, ["pl-2", "pl-0", "pl-1"]);
        assert_eq!(
            mock.library_pins()
                .unwrap()
                .iter()
                .filter(|p| p.kind == lyra_core::LibraryPinKind::Playlist)
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["pl-2", "pl-0", "pl-1"]
        );

        // Cancelling a multi-slot drag writes nothing and restores the original order.
        let moves = mock.playlist_pin_moves();
        let before = rt.state.pinned_playlists.clone();
        let start = rt.presented("nav-pl-pl-0").expect("pl-0").0;
        let (cx, cy) = (start[0] + 40.0, start[1] + start[3] * 0.5);
        rt.pointer_down(cx, cy);
        rt.frame(0.016);
        for dy in [STRIDE + 4.0, STRIDE * 2.0 + 4.0] {
            rt.pointer_move(cx, cy + dy);
            rt.frame(0.016);
        }
        assert_eq!(mock.playlist_pin_moves(), moves);
        rt.cancel_pointer();
        for _ in 0..20 {
            rt.frame(0.02);
        }
        assert!(rt.state.playlist_drag.is_none());
        assert_eq!(
            mock.playlist_pin_moves(),
            moves,
            "cancel must not write a rollback move"
        );
        assert_eq!(rt.state.pinned_playlists, before);
    }

    #[test]
    fn unfiled_playlist_drag_and_menu_skip_hidden_folder_slots() {
        use crate::app::{Load, Saved};
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.lib_playlists = Load::Ready(
            [("a", "Alpha"), ("f", "Filed"), ("b", "Beta")]
                .map(|(id, title)| Playlist {
                    id: id.into(),
                    title: title.into(),
                    is_library: true,
                    ..Playlist::default()
                })
                .to_vec(),
        );
        app.playlist_folders = Load::Ready(vec![PlaylistFolder {
            id: "folder".into(),
            name: "Folder".into(),
            parent: None,
            playlists: vec!["f".into()],
        }]);
        assert_eq!(section_place(&app, "b"), (1, 2));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(0.02);
        }
        let start_a = rt.presented("nav-pl-a").expect("alpha").0;
        let start_b = rt.presented("nav-pl-b").expect("beta").0;
        let (cx, cy) = (start_b[0] + 40.0, start_b[1] + start_b[3] * 0.5);
        rt.pointer_down(cx, cy);
        rt.frame(0.016);
        rt.pointer_move(cx, cy - STRIDE - 4.0);
        rt.frame(0.016);
        // The dragged row moves above A without using the hidden filed slot.
        let dragged_b = rt.presented("nav-pl-b").expect("dragged beta").0;
        let dragged_a = rt.presented("nav-pl-a").expect("dragged alpha").0;
        assert!(dragged_b[1] < dragged_a[1]);
        rt.pointer_up(cx, cy - STRIDE - 4.0);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert_eq!(rt.state.playlist_section_ids(false), ["b", "a"]);
        assert_eq!(
            rt.state
                .ordered_playlists()
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["b", "f", "a"],
            "hidden filed playlist keeps its slot"
        );
        let dropped_b = rt.presented("nav-pl-b").expect("beta").0;
        assert!(dropped_b[1] < start_b[1] && (dropped_b[1] - start_a[1]).abs() < 2.0);
    }

    #[test]
    fn sidebar_playlist_pin_unpin_move_glide_while_drag_tracks_pointer_and_long_list_stays_idle() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime, WheelEvent};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..40 {
            rt.frame(0.02);
        }

        let rect_of = |rt: &Runtime<Lyra>, key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing {key}"))
                .0
        };

        // 1. Pinning an INACTIVE playlist glides the row itself from Playlists up into Pins.
        let pl1_before = rect_of(&rt, "nav-pl-pl-1");
        pick_from_menu(&mut rt, "pl-1", "pin");
        rt.frame(0.06);
        let mid_pin = rect_of(&rt, "nav-pl-pl-1");
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let pl1_pinned = rect_of(&rt, "nav-pl-pl-1");
        assert!(
            pl1_pinned[1] < mid_pin[1] && mid_pin[1] < pl1_before[1],
            "inactive pinned row must glide upward: before={pl1_before:?}, mid={mid_pin:?}, pinned={pl1_pinned:?}"
        );
        assert!(!rt.frame(0.02), "sidebar must settle idle after pin");

        // 2. Unpinning glides the row smoothly back down into Playlists.
        pick_from_menu(&mut rt, "pl-1", "pin");
        rt.frame(0.06);
        let mid_unpin = rect_of(&rt, "nav-pl-pl-1");
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let pl1_unpinned = rect_of(&rt, "nav-pl-pl-1");
        assert!(
            pl1_pinned[1] < mid_unpin[1] && mid_unpin[1] < pl1_unpinned[1],
            "unpinned row must glide downward: pinned={pl1_pinned:?}, mid={mid_unpin:?}, unpinned={pl1_unpinned:?}"
        );

        // 3. Menu Move Down glides swapped rows smoothly.
        let pl0_before = rect_of(&rt, "nav-pl-pl-0");
        pick_from_menu(&mut rt, "pl-0", "down");
        rt.frame(0.06);
        let mid_down = rect_of(&rt, "nav-pl-pl-0");
        for _ in 0..80 {
            rt.frame(0.02);
        }
        let pl0_after = rect_of(&rt, "nav-pl-pl-0");
        assert!(
            pl0_before[1] < mid_down[1] && mid_down[1] < pl0_after[1],
            "Move Down must glide row: before={pl0_before:?}, mid={mid_down:?}, after={pl0_after:?}"
        );

        // 4. Dragging stays 1:1 locked on the pointer across slot crossings.
        let start = rect_of(&rt, "nav-pl-pl-1");
        let (cx, cy) = (start[0] + 40.0, start[1] + start[3] * 0.5);
        rt.pointer_down(cx, cy);
        rt.frame(0.016);
        for dy in [12.0, STRIDE + 8.0, STRIDE * 2.0 + 4.0] {
            rt.pointer_move(cx, cy + dy);
            rt.frame(0.016);
            let now = rect_of(&rt, "nav-pl-pl-1");
            assert!(
                (now[1] - (start[1] + dy)).abs() < 0.75,
                "dragged row drifted from pointer at dy={dy}: start={start:?}, now={now:?}"
            );
        }
        rt.pointer_up(cx, cy + STRIDE * 2.0 + 4.0);
        for _ in 0..80 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02));

        // 5. Reduce Motion lands pin immediately with zero travel.
        rt.update(|s, _| s.reduce_motion = true);
        rt.frame(0.02);
        let before_rm = rect_of(&rt, "nav-pl-pl-1");
        rt.update(|s, _| s.toggle_playlist_pin("pl-1"));
        rt.frame(0.016);
        let at_rm = rect_of(&rt, "nav-pl-pl-1");
        for _ in 0..40 {
            rt.frame(0.02);
        }
        let settled_rm = rect_of(&rt, "nav-pl-pl-1");
        assert!(settled_rm[1] < before_rm[1] - 10.0);
        assert!(
            (at_rm[1] - settled_rm[1]).abs() < 0.5,
            "Reduce Motion must land pin immediately: at_rm={at_rm:?}, settled={settled_rm:?}"
        );

        // 6. Long sidebar (200 playlists) stays idle at rest and triggers zero rebuilds when scrolling.
        rt.update(|s, _| {
            s.reduce_motion = false;
            s.lib_playlists = crate::app::Load::Ready(
                (0..200)
                    .map(|i| Playlist {
                        id: format!("p.long-{i:03}"),
                        title: format!("Long Playlist {i:03}"),
                        is_library: true,
                        ..Playlist::default()
                    })
                    .collect(),
            );
        });
        for _ in 0..60 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02), "200-playlist sidebar must rest idle");
        let sb = rect_of(&rt, "sidebar-scroll");
        let rebuilds0 = rt.stats.rebuilds;
        for _ in 0..60 {
            rt.wheel_event(
                WheelEvent::new(0.0, -18.0)
                    .at(sb[0] + sb[2] * 0.5, sb[1] + sb[3] * 0.5)
                    .precise(true),
            );
            rt.frame(1.0 / 120.0);
        }
        assert_eq!(
            rt.stats.rebuilds, rebuilds0,
            "scrolling 200-playlist sidebar at 120 Hz must trigger zero rebuilds"
        );
    }
}
