//! Sidebar playlist pinning, reordering, and per-playlist custom track order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use lyra_core::{Playlist, Track};
use rune::TextEdit;

use crate::queue::Start;
use crate::sort::{PlaylistSort, PlaylistsSort, PlaylistsViewMode};

use super::{Load, Lyra};

/// Cached sidebar playlist indices so unchanged frames avoid rebuilding HashMaps/HashSets.
#[derive(Default)]
pub(crate) struct PlaylistOrderCache {
    pub(crate) revision: u64,
    ptr: usize,
    len: usize,
    first_id: String,
    last_id: String,
    pinned: Vec<String>,
    order: Vec<String>,
    indices: Vec<usize>,
}

impl PlaylistOrderCache {
    pub fn clear(&mut self) {
        *self = Self {
            revision: self.revision.wrapping_add(1),
            ..Self::default()
        };
    }

    fn matches(&self, list: &[Playlist], pinned: &[String], order: &[String]) -> bool {
        self.ptr == list.as_ptr() as usize
            && self.len == list.len()
            && self.first_id == list.first().map_or("", |p| p.id.as_str())
            && self.last_id == list.last().map_or("", |p| p.id.as_str())
            && self.pinned == pinned
            && self.order == order
    }
}

/// Sidebar context menu for one playlist, anchored to a row or its "…" button.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaylistMenu {
    pub id: String,
    pub anchor: String,
}

/// A sidebar playlist row being dragged within its section (pins, or the unpinned list).
#[derive(Clone, Debug, PartialEq)]
pub struct PlaylistDrag {
    pub id: String,
    pub origin: i32,
    pub applied: i32,
    pub dy: f32,
}

/// See [`Playlist::is_favorite_songs`].
pub fn is_favorite_songs(p: &Playlist) -> bool {
    p.is_favorite_songs()
}

/// Puts `tracks` in a saved order of ids. Each id claims the next unclaimed copy of that song,
/// so duplicates keep their places; songs added since go last in Apple's order, and songs
/// removed since drop out.
pub fn apply_track_order(tracks: Vec<Track>, order: &[String]) -> Vec<Track> {
    if order.is_empty() || tracks.len() <= 1 {
        return tracks;
    }
    let mut rest: Vec<Option<Track>> = tracks.into_iter().map(Some).collect();
    let mut positions: HashMap<&str, VecDeque<usize>> = HashMap::with_capacity(rest.len());
    for (i, slot) in rest.iter().enumerate() {
        if let Some(t) = slot {
            positions.entry(t.id.as_str()).or_default().push_back(i);
        }
    }
    let claimed: Vec<usize> = order
        .iter()
        .filter_map(|id| positions.get_mut(id.as_str())?.pop_front())
        .collect();
    drop(positions);
    let mut out = Vec::with_capacity(rest.len());
    out.extend(claimed.into_iter().filter_map(|idx| rest[idx].take()));
    out.extend(rest.into_iter().flatten());
    out
}

fn shift_id(ids: &mut Vec<String>, id: &str, delta: i32) -> bool {
    let Some(from) = ids.iter().position(|p| p == id) else {
        return false;
    };
    let to = (from as i32 + delta).clamp(0, ids.len() as i32 - 1) as usize;
    if from == to {
        return false;
    }
    let item = ids.remove(from);
    ids.insert(to, item);
    true
}

impl Lyra {
    // ── Playlist order, sort, filter & view ─────────────────────────────────

    /// True when the inside-playlist view is currently filtered or sorted away from
    /// natural manual playlist order.
    pub fn is_playlist_view_transformed(&self) -> bool {
        !self.playlist_filter.text.trim().is_empty()
            || self.library_sort.playlist_tracks != PlaylistSort::Manual
            || self.library_sort.playlist_tracks_desc
    }

    /// Whether Lyra lets you reorder playlist `id`: your own editable library playlists,
    /// not Apple's catalogue playlists, read-only mixes, or Favourite Songs. Disabled while
    /// filtering/sorting, offline, or while a server save is in flight.
    pub fn can_reorder(&self, id: &str) -> bool {
        if self.offline_mode || self.is_playlist_view_transformed() {
            return false;
        }
        self.can_edit_playlist(id)
            && !self.is_playlist_write_pending(id)
            && self
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|p| p.tracks.len() > 1)
    }

    pub fn toggle_playlist_sort_menu(&mut self) {
        self.playlist_sort_open = !self.playlist_sort_open;
    }

    pub fn set_playlist_track_sort(&mut self, sort: PlaylistSort) {
        if self.library_sort.playlist_tracks == sort {
            self.library_sort.playlist_tracks_desc = !self.library_sort.playlist_tracks_desc;
        } else {
            self.library_sort.playlist_tracks = sort;
            self.library_sort.playlist_tracks_desc = sort.starts_descending();
        }
        self.playlist_sort_open = false;
        self.row_drag = None;
        self.save_soon();
    }

    pub fn clear_playlist_filter(&mut self) {
        self.playlist_filter = TextEdit::new("");
    }

    pub fn set_playlists_sort(&mut self, sort: PlaylistsSort) {
        if self.library_sort.playlists == sort {
            self.library_sort.playlists_desc = !self.library_sort.playlists_desc;
        } else {
            self.library_sort.playlists = sort;
            self.library_sort.playlists_desc = false;
        }
        self.sort_menu = None;
        self.save_soon();
    }

    pub fn set_playlists_view(&mut self, mode: PlaylistsViewMode) {
        if self.library_sort.playlists_view != mode {
            self.library_sort.playlists_view = mode;
            self.save_soon();
        }
    }

    /// Plays a playlist using the currently visible (sorted/filtered) track indices,
    /// starting at `start_pos` within `shown_indices`.
    /// The playlist's songs as its page shows them, sorted and filtered.
    pub fn shown_playlist_tracks(&self, id: &str, tracks: &[Track]) -> Arc<[usize]> {
        self.lib_view_cache.borrow_mut().playlist_tracks(
            id,
            tracks,
            self.library_sort.playlist_tracks,
            self.library_sort.playlist_tracks_desc,
            &self.playlist_filter.text,
        )
    }

    /// The songs of the library as Library > Songs shows them.
    pub fn shown_library_songs(&self, tracks: &[Track]) -> Arc<[usize]> {
        self.lib_view_cache.borrow_mut().tracks(
            tracks,
            self.library_sort.songs,
            self.library_sort.songs_desc,
            &self.song_filter.text,
        )
    }

    /// Play and Shuffle on the playlist's page: what it shows, in that order.
    pub fn play_shown_playlist(&mut self, id: &str, start: Start) {
        let Some(playlist) = self.playlists.get(id).and_then(Load::ready) else {
            return;
        };
        let tracks = self
            .shown_playlist_tracks(id, &playlist.tracks)
            .iter()
            .map(|&i| playlist.tracks[i].clone())
            .collect();
        self.queue_seq += 1;
        self.play_tracks(tracks, start);
    }

    pub fn play_playlist_filtered(&mut self, id: &str, shown_indices: &[usize], start_pos: usize) {
        let Some(p) = self.playlists.get(id).and_then(Load::ready) else {
            return;
        };
        let mut tracks = Vec::with_capacity(shown_indices.len());
        let mut target = None;
        for (pos, &idx) in shown_indices.iter().enumerate() {
            if let Some(tr) = p.tracks.get(idx) {
                if pos == start_pos {
                    target = Some(tracks.len());
                }
                tracks.push(tr.clone());
            }
        }
        let Some(start) = target else {
            return;
        };
        self.play_tracks(tracks, Start::Track(start));
    }

    pub fn has_custom_order(&self, id: &str) -> bool {
        self.track_order.contains_key(id)
    }

    /// Forgets Lyra's order for playlist `id` and reloads it in Apple Music's.
    pub fn reset_track_order(&mut self, id: &str) {
        if self.is_playlist_write_pending(id) {
            self.show_playlist_busy();
            return;
        }
        if self.track_order.remove(id).is_some() {
            self.playlists.remove(id);
            self.lib_view_cache.get_mut().clear();
            self.load_playlist(id);
            self.save_soon();
        }
    }

    // ── Playlist pins and order ─────────────────────────────────────────────

    /// Whether `id` is in the Pins section. Stale ids stay pinned until unpinned.
    pub fn is_playlist_pinned(&self, id: &str) -> bool {
        !self.pinned_playlists.is_empty() && self.pinned_playlists.iter().any(|p| p == id)
    }

    /// Pins `id` at the end of Pins, or unpins it. With account pins supported this
    /// writes to Apple's servers and reconciles against a fresh pins read; catalogs
    /// without pins keep the local-only preference.
    pub fn toggle_playlist_pin(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        if self.be.catalog.supports_library_pins() {
            if self.offline_mode {
                self.show_info_toast(tr!("toast.pins_offline"));
                return;
            }
            if !self.uses_server_pins() || !self.can_spawn() {
                return;
            }
            self.toggle_server_playlist_pin(id);
            return;
        }
        if self.is_playlist_pinned(id) {
            self.pinned_playlists.retain(|p| p != id);
        } else {
            self.pinned_playlists.push(id.to_string());
        }
        self.save_soon();
    }

    /// Moves `id` by `delta` places in its section. Negative is up, positive is down.
    /// Pinned playlists move on the account; unpinned playlists keep local order.
    /// Unknown ids and a zero delta do nothing.
    pub fn move_playlist(&mut self, id: &str, delta: i32) {
        let id = id.trim();
        if delta == 0 || id.is_empty() {
            return;
        }
        if self.is_playlist_pinned(id) {
            if self.be.catalog.supports_library_pins() {
                if self.offline_mode {
                    self.show_info_toast(tr!("toast.pins_offline"));
                    return;
                }
                if !self.uses_server_pins() || !self.can_spawn() {
                    return;
                }
                self.move_server_playlist_pin(id, delta);
                return;
            }
            if shift_id(&mut self.pinned_playlists, id, delta) {
                self.save_soon();
            }
            return;
        }
        let mut rest = self.playlist_section_ids(false);
        if !rest.iter().any(|p| p == id) || !shift_id(&mut rest, id, delta) {
            return;
        }
        self.write_visible_rest_order(&rest);
        self.save_soon();
    }

    /// Playlist ids shown in a sidebar section (pins, or unfiled unpinned playlists) in display
    /// order. Playlists filed in folders keep their hidden slots when visible rows move.
    pub fn playlist_section_ids(&self, pinned: bool) -> Vec<String> {
        let filed: HashSet<&str> = if !pinned && self.playlist_folders_shown() {
            self.filed_playlist_ids()
        } else {
            HashSet::new()
        };
        self.ordered_playlists()
            .into_iter()
            .filter(|p| self.is_playlist_pinned(&p.id) == pinned)
            .filter(|p| !filed.contains(p.id.as_str()))
            .map(|p| p.id.clone())
            .collect()
    }

    fn playlist_folders_shown(&self) -> bool {
        self.lib_playlists.ready().is_some() && self.has_playlist_folders()
    }

    /// Library playlists in sidebar order: pins first, then the user order, then any
    /// playlist not yet ordered. No id appears twice.
    pub fn ordered_playlists(&self) -> Vec<&Playlist> {
        let Some(list) = self.lib_playlists.ready() else {
            return Vec::new();
        };
        let mut cache = self.playlist_order_cache.borrow_mut();
        if !cache.matches(list, &self.pinned_playlists, &self.playlist_order) {
            let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(list.len());
            for (i, p) in list.iter().enumerate() {
                if !p.id.is_empty() {
                    by_id.entry(p.id.as_str()).or_insert(i);
                }
            }
            let mut indices = Vec::with_capacity(list.len());
            let mut seen: HashSet<&str> = HashSet::with_capacity(list.len());
            for id in self.pinned_playlists.iter().chain(&self.playlist_order) {
                if let Some(&i) = by_id.get(id.as_str())
                    && seen.insert(list[i].id.as_str())
                {
                    indices.push(i);
                }
            }
            for (i, p) in list.iter().enumerate() {
                if !p.id.is_empty() && seen.insert(p.id.as_str()) {
                    indices.push(i);
                }
            }
            *cache = PlaylistOrderCache {
                revision: cache.revision,
                ptr: list.as_ptr() as usize,
                len: list.len(),
                first_id: list.first().map_or_else(String::new, |p| p.id.clone()),
                last_id: list.last().map_or_else(String::new, |p| p.id.clone()),
                pinned: self.pinned_playlists.clone(),
                order: self.playlist_order.clone(),
                indices,
            };
        }
        cache.indices.iter().map(|&i| &list[i]).collect()
    }

    fn rest_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let all = self.playlist_order.iter().map(String::as_str).chain(
            self.lib_playlists
                .ready()
                .into_iter()
                .flatten()
                .map(|p| p.id.as_str()),
        );
        for id in all {
            if !id.is_empty() && !self.is_playlist_pinned(id) && seen.insert(id) {
                out.push(id.to_string());
            }
        }
        out
    }

    /// Applies `visible` order to the shown unpinned rows while leaving hidden folder-filed
    /// playlists (and any other hidden entries) in their existing slots.
    fn write_visible_rest_order(&mut self, visible: &[String]) {
        let current = self.rest_ids();
        let visible_set: HashSet<&str> = visible.iter().map(String::as_str).collect();
        let mut next_visible = visible.iter();
        let mut full = Vec::with_capacity(current.len().max(visible.len()));
        let mut placed = HashSet::new();
        for id in current {
            if visible_set.contains(id.as_str()) {
                if let Some(next) = next_visible.next()
                    && placed.insert(next.clone())
                {
                    full.push(next.clone());
                }
            } else if placed.insert(id.clone()) {
                full.push(id);
            }
        }
        for id in next_visible {
            if placed.insert(id.clone()) {
                full.push(id.clone());
            }
        }
        self.write_rest_order(&full);
    }

    /// Writes the unpinned sequence back into `playlist_order`, keeping pin slots.
    fn write_rest_order(&mut self, rest: &[String]) {
        let mut rest_iter = rest.iter();
        let mut next = Vec::with_capacity(self.playlist_order.len().max(rest.len()));
        let mut placed = HashSet::new();
        let mut push_unique = |id: &String| {
            if placed.insert(id.clone()) {
                next.push(id.clone());
            }
        };
        for id in &self.playlist_order {
            if self.is_playlist_pinned(id) {
                push_unique(id);
            } else if let Some(id) = rest_iter.next() {
                push_unique(id);
            }
        }
        for id in rest_iter.chain(&self.pinned_playlists) {
            push_unique(id);
        }
        self.playlist_order = next;
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::{Playlist, Track};

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn saved_order_keeps_duplicates_and_follows_refreshes() {
        let order: Vec<String> = ["c", "a", "gone", "a"].map(String::from).into();
        let fresh = vec![
            track("a", "first"),
            track("b", "new"),
            track("a", "second"),
            track("c", ""),
        ];
        let out = apply_track_order(fresh, &order);
        let got: Vec<_> = out
            .iter()
            .map(|t| (t.id.as_str(), t.title.as_str()))
            .collect();
        assert_eq!(
            got,
            [("c", ""), ("a", "first"), ("a", "second"), ("b", "new")]
        );
    }

    #[test]
    fn reorder_only_touches_your_playlists_and_drives_playback() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        let made =
            s.be.catalog
                .create_library_playlist(
                    "Mine",
                    None,
                    &[track("1", ""), track("2", ""), track("1", "")],
                )
                .unwrap();
        let id = made.id.clone();
        s.load_library_playlists();
        s.load_playlist(&id);
        s.move_playlist_track(&id, 0, 2);
        let ids = |s: &Lyra, id: &str| -> Vec<String> {
            s.playlists[id]
                .ready()
                .unwrap()
                .tracks
                .iter()
                .map(|t| t.id.clone())
                .collect()
        };
        assert_eq!(ids(&s, &id), ["2", "1", "1"]);
        assert_eq!(
            s.be.catalog
                .playlist(&id)
                .unwrap()
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["2", "1", "1"]
        );
        assert!(
            !s.has_custom_order(&id),
            "server-backed playlists do not keep a competing local order"
        );
        s.play_playlist(&id, crate::queue::Start::Play);
        assert_eq!(s.now.as_ref().map(|t| t.id.as_str()), Some("2"));

        // Favorite Songs and read-only mixes never reorder.
        s.load_playlist("pl-fav");
        let fav_before = ids(&s, "pl-fav");
        s.move_playlist_track("pl-fav", 0, 2);
        assert_eq!(ids(&s, "pl-fav"), fav_before);
        assert!(!s.can_reorder("pl-fav"));

        s.load_playlist("pl-3");
        let curated_before = ids(&s, "pl-3");
        s.move_playlist_track("pl-3", 0, 2);
        assert_eq!(ids(&s, "pl-3"), curated_before);
        assert!(!s.can_reorder("pl-3"));
    }

    #[test]
    fn legacy_local_order_is_pruned_for_editable_playlists() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        s.load_playlist("pl-0");
        s.track_order
            .insert("pl-0".into(), vec!["old".into(), "order".into()]);
        let mut fresh = s.be.catalog.playlist("pl-0").unwrap();
        let original: Vec<String> = fresh.tracks.iter().map(|t| t.id.clone()).collect();
        s.apply_saved_playlist_order("pl-0", &mut fresh);
        assert_eq!(
            fresh
                .tracks
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            original
        );
        assert!(!s.has_custom_order("pl-0"));
    }

    fn sample_playlist(id: &str, title: &str) -> Playlist {
        Playlist {
            id: id.into(),
            title: title.into(),
            is_library: true,
            ..Playlist::default()
        }
    }

    fn with_playlists(titles: &[(&str, &str)]) -> Lyra {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.lib_playlists = Load::Ready(
            titles
                .iter()
                .map(|(id, title)| sample_playlist(id, title))
                .collect(),
        );
        s
    }

    fn ids(s: &Lyra) -> Vec<&str> {
        s.ordered_playlists()
            .iter()
            .map(|p| p.id.as_str())
            .collect()
    }

    #[test]
    fn pins_lead_and_are_not_duplicated() {
        let mut s = with_playlists(&[
            ("a", "Alpha"),
            ("b", "Beta"),
            ("c", "Gamma"),
            ("fav", "Favorite Songs"),
        ]);
        s.toggle_playlist_pin("b");
        s.toggle_playlist_pin("fav");
        assert!(s.is_playlist_pinned("fav"));
        assert_eq!(ids(&s), ["b", "fav", "a", "c"]);
        s.toggle_playlist_pin("b");
        assert!(!s.is_playlist_pinned("b"));
        assert_eq!(ids(&s), ["fav", "a", "b", "c"]);
        s.toggle_playlist_pin("");
        assert_eq!(s.pinned_playlists, ["fav"]);
    }

    #[test]
    fn move_playlist_reorders_within_its_section_and_clamps() {
        let mut s = with_playlists(&[("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")]);
        s.move_playlist("c", -1);
        assert_eq!(ids(&s), ["a", "c", "b"]);
        s.move_playlist("a", -4);
        assert_eq!(ids(&s), ["a", "c", "b"]);
        s.move_playlist("missing", 1);
        s.move_playlist("b", 0);
        assert_eq!(ids(&s), ["a", "c", "b"]);

        s.toggle_playlist_pin("a");
        s.toggle_playlist_pin("c");
        s.move_playlist("a", 1);
        assert_eq!(s.pinned_playlists, ["c", "a"]);
        assert_eq!(ids(&s), ["c", "a", "b"]);
        s.move_playlist("c", -1);
        assert_eq!(s.pinned_playlists, ["c", "a"]);
    }

    #[test]
    fn moving_unfiled_playlists_skips_hidden_filed_slots() {
        use lyra_core::PlaylistFolder;

        let mut s = with_playlists(&[
            ("a", "Alpha"),
            ("f", "Filed"),
            ("b", "Beta"),
            ("g", "Filed Again"),
            ("c", "Gamma"),
        ]);
        s.playlist_folders = Load::Ready(vec![PlaylistFolder {
            id: "folder".into(),
            name: "Folder".into(),
            parent: None,
            playlists: vec!["f".into(), "g".into()],
        }]);
        assert_eq!(s.playlist_section_ids(false), ["a", "b", "c"]);
        assert_eq!(ids(&s), ["a", "f", "b", "g", "c"]);

        // Moving up skips the hidden filed slot: visible a b c -> a c b, filed slots stay put.
        s.move_playlist("c", -1);
        assert_eq!(s.playlist_section_ids(false), ["a", "c", "b"]);
        assert_eq!(ids(&s), ["a", "f", "c", "g", "b"]);

        // A multi-slot move reorders only visible rows and leaves both filed slots intact.
        s.move_playlist("b", -2);
        assert_eq!(s.playlist_section_ids(false), ["b", "a", "c"]);
        assert_eq!(ids(&s), ["b", "f", "a", "g", "c"]);
    }

    #[test]
    fn saved_order_survives_a_restart_and_new_playlists_append() {
        let saved = Saved {
            pinned_playlists: vec!["b".into()],
            playlist_order: vec!["c".into(), "a".into()],
            ..Saved::default()
        };
        let json = serde_json::to_string(&saved).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.pinned_playlists, ["b"]);
        assert_eq!(back.playlist_order, ["c", "a"]);
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert!(bare.pinned_playlists.is_empty());
        assert!(bare.playlist_order.is_empty());

        // Local-only catalogs keep saved pins across restarts.
        let mock = std::sync::Arc::new(lyra_core::mock::MockCatalog::default());
        mock.set_library_pins_supported(false);
        let mut be = Backend::mock();
        be.catalog = mock;
        let mut s = Lyra::new(be, saved.clone());
        s.sync = true;
        s.lib_playlists = Load::Ready(vec![
            sample_playlist("a", "Alpha"),
            sample_playlist("b", "Beta"),
            sample_playlist("c", "Gamma"),
            sample_playlist("d", "Delta"),
        ]);
        assert!(s.is_playlist_pinned("b"));
        assert_eq!(ids(&s), ["b", "c", "a", "d"]);

        // Server-backed account pins are never restored from disk before hydration.
        let mut s = Lyra::new(Backend::mock(), saved);
        s.sync = true;
        s.lib_playlists = Load::Ready(vec![
            sample_playlist("a", "Alpha"),
            sample_playlist("b", "Beta"),
            sample_playlist("c", "Gamma"),
            sample_playlist("d", "Delta"),
        ]);
        assert!(!s.is_playlist_pinned("b"));
        assert_eq!(ids(&s), ["c", "a", "b", "d"]);
    }

    #[test]
    fn reorder_disabled_when_filtered_or_sorted_and_filter_resets_on_playlist_change() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        let mine = Playlist {
            id: "p.mine".into(),
            title: "Mine".into(),
            is_library: true,
            can_edit: true,
            tracks: vec![track("1", "Zebra"), track("2", "Alpha"), track("3", "Beta")],
            ..Default::default()
        };
        s.playlists.insert(mine.id.clone(), Load::Ready(mine));
        s.go(crate::app::Page::Playlist("p.mine".into()));

        assert!(s.can_reorder("p.mine"));

        // Non-empty filter disables reorder
        s.playlist_filter = TextEdit::new("alpha");
        assert!(!s.can_reorder("p.mine"));
        s.clear_playlist_filter();
        assert!(s.can_reorder("p.mine"));

        // Non-manual sort disables reorder
        s.set_playlist_track_sort(PlaylistSort::Title);
        assert!(!s.can_reorder("p.mine"));
        assert!(!s.library_sort.playlist_tracks_desc);
        // Clicking active sort flips direction
        s.set_playlist_track_sort(PlaylistSort::Title);
        assert!(s.library_sort.playlist_tracks_desc);
        assert!(!s.can_reorder("p.mine"));

        // DateAdded starts descending
        s.set_playlist_track_sort(PlaylistSort::DateAdded);
        assert_eq!(s.library_sort.playlist_tracks, PlaylistSort::DateAdded);
        assert!(s.library_sort.playlist_tracks_desc);
        assert!(!s.can_reorder("p.mine"));

        // Returning to Manual asc re-enables reorder; Manual desc disables reorder
        s.set_playlist_track_sort(PlaylistSort::Manual);
        assert!(!s.library_sort.playlist_tracks_desc);
        assert!(s.can_reorder("p.mine"));
        s.set_playlist_track_sort(PlaylistSort::Manual);
        assert!(s.library_sort.playlist_tracks_desc);
        assert!(!s.can_reorder("p.mine"));
        s.set_playlist_track_sort(PlaylistSort::Manual);
        assert!(s.can_reorder("p.mine"));

        // play_playlist_filtered plays exact shown track and queues shown order
        s.play_playlist_filtered("p.mine", &[1, 2], 1);
        assert_eq!(s.now.as_ref().map(|t| t.id.as_str()), Some("3"));

        // Navigating to a different playlist resets playlist_filter
        s.playlist_filter = TextEdit::new("alpha");
        s.go(crate::app::Page::Playlist("p.mine".into()));
        assert_eq!(s.playlist_filter.text, "alpha");
        s.go(crate::app::Page::Playlist("p.other".into()));
        assert!(s.playlist_filter.text.is_empty());

        // Playlists page sort & view setters
        s.set_playlists_sort(PlaylistsSort::Title);
        assert_eq!(s.library_sort.playlists, PlaylistsSort::Title);
        assert!(!s.library_sort.playlists_desc);
        s.set_playlists_sort(PlaylistsSort::Title);
        assert!(s.library_sort.playlists_desc);
        s.set_playlists_view(PlaylistsViewMode::List);
        assert_eq!(s.library_sort.playlists_view, PlaylistsViewMode::List);
    }

    #[test]
    fn reset_track_order_waits_for_a_pending_playlist_write() {
        let mut s = with_playlists(&[("p.mine", "Mine")]);
        s.playlists.insert(
            "p.mine".into(),
            Load::Ready(Playlist {
                id: "p.mine".into(),
                title: "Mine".into(),
                is_library: true,
                can_edit: true,
                tracks: vec![track("1", "One"), track("2", "Two")],
                ..Default::default()
            }),
        );
        s.track_order
            .insert("p.mine".into(), vec!["2".into(), "1".into()]);
        let token = s.begin_playlist_write("p.mine").expect("write token");
        s.reset_track_order("p.mine");
        assert!(s.is_playlist_write_pending("p.mine"));
        assert!(s.has_custom_order("p.mine"));
        assert!(s.playlists["p.mine"].ready().is_some());
        assert_eq!(s.end_playlist_write("p.mine", token), Some(false));
        assert!(!s.is_playlist_write_pending("p.mine"));
    }
}
