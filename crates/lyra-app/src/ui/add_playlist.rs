//! Add to Playlist: user library playlists, newest first, with pins kept in
//! front. Playlists Apple marks `canEdit: false` stay in the list and do not
//! accept songs. Favorite Songs is one of those even when `canEdit` is missing
//! or true: it is Apple's own list.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use lyra_core::{Playlist, Track};
use rune::{GrowthSpec, VirtualFill, col, text};

use crate::app::Lyra;
use crate::theme::{self, Theme};

use super::kit;
use super::playlists::is_favorite_songs;

/// The in-app Add to Playlist menu and the songs it will append.
#[derive(Clone, Debug)]
pub struct AddPlaylistMenu {
    pub anchor: String,
    pub tracks: Vec<Track>,
}

pub struct AddRow {
    pub id: String,
    pub title: String,
    pub enabled: bool,
}

/// Whether songs can be appended. Favorite Songs is excluded by name as well
/// as by `canEdit`, and a row still waiting on create is not a real id yet.
pub fn can_add(playlist: &Playlist) -> bool {
    playlist.is_library
        && playlist.can_edit
        && !playlist.id.starts_with("pending-playlist-")
        && !is_favorite_songs(playlist)
}

/// "Add to New Playlist…" when several songs are going in, "New Playlist…" for one.
pub fn new_playlist_label(count: usize) -> &'static str {
    if count > 1 {
        tr!("action.add_to_new_playlist")
    } else {
        tr!("action.new_playlist_menu")
    }
}

struct AddMenuModel {
    indices: Arc<[usize]>,
    generation: u64,
}

pub(crate) struct AddMenuCache {
    order_revision: u64,
    count: Option<usize>,
    lib_gen: u64,
    pin_revision: u64,
    pinned: Vec<String>,
    model: Arc<AddMenuModel>,
}

impl AddMenuCache {
    fn matches(&self, s: &Lyra, lib_gen: u64, pin_revision: u64) -> bool {
        self.order_revision == s.playlist_order_cache.borrow().revision
            && self.count == s.lib_playlists.ready().map(Vec::len)
            && self.lib_gen == lib_gen
            && self.pin_revision == pin_revision
            && self.pinned.as_slice() == s.pinned_playlists.as_slice()
    }
}

fn sorted_indices(list: &[Playlist], pinned: &[String]) -> Vec<usize> {
    let pin_pos: HashMap<&str, usize> = pinned
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut indexed: Vec<(usize, &Playlist)> = list
        .iter()
        .enumerate()
        .filter(|(_, playlist)| playlist.is_library && !playlist.id.is_empty())
        .collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        match (pin_pos.get(a.id.as_str()), pin_pos.get(b.id.as_str())) {
            (Some(pa), Some(pb)) => pa.cmp(pb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.date_added.cmp(&a.date_added).then_with(|| ia.cmp(ib)),
        }
    });
    indexed.into_iter().map(|(i, _)| i).collect()
}

fn menu_model(s: &Lyra) -> Arc<AddMenuModel> {
    let lib_gen = s.lib_view_cache.borrow().generation();
    let pin_revision = s.pin_revision;
    let mut slot = s.add_menu_cache.borrow_mut();
    if let Some(cache) = slot.as_ref()
        && cache.matches(s, lib_gen, pin_revision)
    {
        return Arc::clone(&cache.model);
    }
    let generation = slot
        .as_ref()
        .map_or(0, |cache| cache.model.generation)
        .wrapping_add(1);
    let indices = s
        .lib_playlists
        .ready()
        .map_or_else(Vec::new, |list| sorted_indices(list, &s.pinned_playlists));
    let model = Arc::new(AddMenuModel {
        indices: indices.into(),
        generation,
    });
    *slot = Some(AddMenuCache {
        order_revision: s.playlist_order_cache.borrow().revision,
        count: s.lib_playlists.ready().map(Vec::len),
        lib_gen,
        pin_revision,
        pinned: s.pinned_playlists.clone(),
        model: Arc::clone(&model),
    });
    model
}

/// Pins in pin order, then the other library playlists newest `dateAdded` first.
/// Playlists with no date stay in library order after the dated ones.
pub fn rows(s: &Lyra) -> Vec<AddRow> {
    let Some(list) = s.lib_playlists.ready() else {
        return Vec::new();
    };
    let model = menu_model(s);
    model
        .indices
        .iter()
        .filter_map(|&idx| list.get(idx))
        .map(|playlist| AddRow {
            id: playlist.id.clone(),
            title: playlist.title.clone(),
            enabled: can_add(playlist),
        })
        .collect()
}

/// The in-app menu. Native menus use the same rows as a submenu.
pub fn menu(s: &Lyra, open: &AddPlaylistMenu, t: Theme) -> rune::El {
    let mut list = col()
        .key("add-pl-items")
        .w(260.0)
        .max_h(440.0)
        .px(5.0)
        .py(5.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text(tr!("action.add_to_playlist"))
                .key("add-pl-title")
                .font(theme::TINY)
                .color(t.text3)
                .px(10.0)
                .pt(4.0)
                .pb(6.0),
        )
        .child(kit::menu_row(
            "add-pl-new",
            new_playlist_label(open.tracks.len()),
            true,
            28.0,
            None,
            t,
            move |s: &mut Lyra, _| {
                let tracks = s.add_playlist.take().map(|m| m.tracks).unwrap_or_default();
                s.open_new_playlist(tracks);
            },
        ));
    let model = menu_model(s);
    let count = model.indices.len();
    if count > 0 {
        list = list.child(kit::padded_divider(8.0, 4.0, t.sep, t).key("add-pl-sep"));
        let generation = model.generation;
        let key_indices = Arc::clone(&model.indices);
        let row_indices = Arc::clone(&model.indices);
        let rows = col()
            .key("add-pl-rows")
            .w_full()
            .growth(GrowthSpec::default())
            .virtual_rows_key_with(
                count,
                28.0,
                move |s: &Lyra, i, emit| {
                    let playlist = key_indices
                        .get(i)
                        .and_then(|&idx| s.lib_playlists.ready()?.get(idx));
                    match playlist {
                        Some(playlist) => {
                            super::emit_key(&["add-pl-", playlist.id.as_str()], emit);
                        }
                        None => emit(&format!("add-pl-missing-{i}")),
                    }
                },
                move |s: &Lyra, i| {
                    let Some(playlist) = row_indices
                        .get(i)
                        .and_then(|&idx| s.lib_playlists.ready()?.get(idx))
                    else {
                        return rune::el();
                    };
                    let id: Rc<str> = Rc::from(playlist.id.as_str());
                    let key = format!("add-pl-{}", playlist.id);
                    kit::menu_row(
                        &key,
                        &playlist.title,
                        can_add(playlist),
                        28.0,
                        None,
                        t,
                        move |s: &mut Lyra, _| {
                            let tracks =
                                s.add_playlist.take().map(|m| m.tracks).unwrap_or_default();
                            s.add_tracks_to_playlist(&id, tracks);
                        },
                    )
                },
            )
            .virtual_rows_version((crate::i18n::revision(), generation))
            .virtual_overscan(1.0, 0.5)
            .virtual_fill(VirtualFill::Lazy);
        list = list.child(rows);
    }
    kit::menu_popover(
        list,
        "add-pl",
        Some(tr!("action.add_to_playlist")),
        open.anchor.clone(),
        t,
        Lyra::close_add_playlist,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Load, Lyra, Saved};
    use crate::backend::Backend;
    use lyra_core::Playlist;

    fn playlist(id: &str, title: &str, can_edit: bool, date: Option<&str>) -> Playlist {
        Playlist {
            id: id.into(),
            title: title.into(),
            is_library: true,
            can_edit,
            date_added: date.map(str::to_string),
            ..Playlist::default()
        }
    }

    #[test]
    fn rows_pin_first_then_newest_and_disable_what_cannot_be_edited() {
        // The synthetic IDs below exist only in this local library fixture.
        let mut backend = Backend::mock();
        let local = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        local.set_library_pins_supported(false);
        backend.catalog = local;
        let mut lyra = Lyra::new(backend, Saved::default());
        lyra.lib_playlists = Load::Ready(vec![
            playlist("old", "Older", true, Some("2024-01-01T00:00:00Z")),
            playlist("mine", "Mine", true, Some("2026-02-01T00:00:00Z")),
            playlist("chill", "Piano Chill", false, Some("2026-12-01T00:00:00Z")),
            playlist("fav", "Favorite Songs", true, Some("2026-08-01T00:00:00Z")),
            playlist("cat", "Catalog Mix", true, Some("2026-12-02T00:00:00Z")),
            playlist("pending-playlist-1", "Still Saving", true, None),
        ]);
        if let Load::Ready(list) = &mut lyra.lib_playlists {
            list[4].is_library = false;
        }
        lyra.toggle_playlist_pin("old");
        let got: Vec<_> = rows(&lyra)
            .into_iter()
            .map(|row| (row.title, row.enabled))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Older".into(), true),
                ("Piano Chill".into(), false),
                ("Favorite Songs".into(), false),
                ("Mine".into(), true),
                ("Still Saving".into(), false),
            ]
        );
        assert!(got.iter().all(|(title, _)| title != "Catalog Mix"));
    }

    #[test]
    fn new_playlist_label_names_the_multi_song_action() {
        assert_eq!(new_playlist_label(0), "New Playlist…");
        assert_eq!(new_playlist_label(1), "New Playlist…");
        assert_eq!(new_playlist_label(2), "Add to New Playlist…");
        assert_eq!(new_playlist_label(12), "Add to New Playlist…");
    }

    #[test]
    fn rows_cache_reuses_sorted_indices_and_invalidates_on_revision_change() {
        let mut backend = Backend::mock();
        let local = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        local.set_library_pins_supported(false);
        backend.catalog = local;
        let mut lyra = Lyra::new(backend, Saved::default());
        lyra.lib_playlists = Load::Ready(
            (0..300)
                .map(|i| {
                    playlist(
                        &format!("pl-{i:03}"),
                        &format!("Playlist {i:03}"),
                        true,
                        Some("2026-01-01T00:00:00Z"),
                    )
                })
                .collect(),
        );
        let first = rows(&lyra);
        assert_eq!(first.len(), 300);
        assert_eq!(first[0].id, "pl-000");
        let again = rows(&lyra);
        assert_eq!(again[0].id, "pl-000");
        // Same-length in-place date edit: revision clear must reorder rows.
        if let Load::Ready(list) = &mut lyra.lib_playlists {
            list[135].date_added = Some("2027-01-01T00:00:00Z".into());
        }
        lyra.lib_view_cache.get_mut().clear();
        let updated = rows(&lyra);
        assert_eq!(updated[0].id, "pl-135");
        assert_eq!(updated[1].id, "pl-000");
    }
}
