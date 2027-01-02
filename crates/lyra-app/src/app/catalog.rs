//! Catalog, library, favorites, lyrics, and artwork loading.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use lyra_core::{
    Album, AlbumCore, AlbumDetails, Artist, Item, LibraryAdd, Lyrics, Playlist, RadioHome, Shelf,
    Track,
};

use super::{LibTab, Load, Lyra, Page, PendingPlay, apply_track_order, startup};
use crate::sort::{AlbumSort, ArtistSort, SongSort};

const PAGE_CACHE: usize = 24;
/// Screenful cap for eager artwork prefetch; offscreen covers load lazily via `on_visible`.
const ART_PREFETCH_CAP: usize = 24;
/// Cap for the in-memory popular track cache so very long sessions stay bounded.
const MAX_POPULAR_TRACKS: usize = 4_096;
/// `expanded_shelf` value when the artist page's Top Songs section is expanded.
const ARTIST_TOP_SONGS_SHELF: &str = "artist-top-songs";
/// Skip remote `/view/top-songs` fetch when an artist already holds at least this many top songs.
const ARTIST_TOP_SONGS_ENOUGH: usize = 25;

fn artist_top_songs_marker(artist_id: &str) -> String {
    format!("top-songs:{artist_id}")
}

pub(super) struct ArtistLoad {
    token: Arc<()>,
    summary_pending: bool,
    full_error: Option<String>,
}

/// Keep the rows already on screen in their order and refresh their details from the
/// complete response, appending any songs that were not in the summary.
fn merge_artist_songs(mut shown: Vec<Track>, full: Vec<Track>) -> Vec<Track> {
    let positions: HashMap<_, _> = shown
        .iter()
        .enumerate()
        .map(|(index, track)| (track.id.clone(), index))
        .collect();
    let mut seen: HashSet<_> = positions.keys().cloned().collect();
    for track in full {
        if let Some(&index) = positions.get(&track.id) {
            shown[index] = track;
        } else if seen.insert(track.id.clone()) {
            shown.push(track);
        }
    }
    shown
}

pub(crate) fn has_audio_traits(traits: lyra_core::AudioTraits) -> bool {
    traits.lossless || traits.hi_res_lossless || traits.atmos || traits.dolby_audio
}

fn merge_audio_traits(
    a: lyra_core::AudioTraits,
    b: lyra_core::AudioTraits,
) -> lyra_core::AudioTraits {
    lyra_core::AudioTraits {
        lossless: a.lossless || b.lossless,
        hi_res_lossless: a.hi_res_lossless || b.hi_res_lossless,
        atmos: a.atmos || b.atmos,
        dolby_audio: a.dolby_audio || b.dolby_audio,
    }
}

/// How long Apple's list may lack a song whose favourite state changed here. After that it
/// counts as changed on another device.
pub(super) const FAVORITE_SYNC_SECS: f64 = 300.0;

fn apply_popular_sets(
    album: &mut Album,
    ids: &HashSet<String>,
    keys: &HashSet<(String, String)>,
) -> bool {
    let mut changed = false;
    for tr in &mut album.tracks {
        if tr.popular {
            continue;
        }
        let id = tr.id.trim();
        let matched = (!id.is_empty() && ids.contains(id))
            || (!tr.is_music_video
                && crate::play_stats::normalized_track_key(&tr.title, &tr.artist)
                    .is_some_and(|key| keys.contains(&key)));
        if matched {
            tr.popular = true;
            changed = true;
        }
    }
    changed
}

/// Loading and Ready are kept. Idle and Failed run again the next time the page is opened,
/// so a dropped connection is not stuck until the process restarts.
fn load_kept<T>(load: &Load<T>) -> bool {
    matches!(load, Load::Loading | Load::Ready(_))
}

/// Lyrics kept in memory. Each transcript is the full TTML document, so this is capped.
const LYRIC_CAP: usize = 32;

fn library_prefix(kind: LibraryAdd) -> &'static str {
    match kind {
        LibraryAdd::Song => "song",
        LibraryAdd::Album => "album",
        LibraryAdd::Playlist => "playlist",
        LibraryAdd::MusicVideo => "music-video",
    }
}

fn library_mark(kind: LibraryAdd, id: &str) -> String {
    format!("{}:{}", library_prefix(kind), id.trim())
}

/// Zero-allocation lookup for small session sets (the common case), O(1) fallback for large sets.
fn has_library_mark(set: &HashSet<String>, kind: LibraryAdd, id: &str) -> bool {
    if set.is_empty() {
        return false;
    }
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    if set.len() <= 32 {
        let prefix = library_prefix(kind);
        let len = prefix.len() + 1 + id.len();
        set.iter().any(|entry| {
            entry.len() == len
                && entry.as_bytes()[prefix.len()] == b':'
                && entry.starts_with(prefix)
                && entry.ends_with(id)
        })
    } else {
        set.contains(&library_mark(kind, id))
    }
}

fn track_kind(track: &Track) -> LibraryAdd {
    if track.is_music_video {
        LibraryAdd::MusicVideo
    } else {
        LibraryAdd::Song
    }
}

fn page_has_id(page: &Page, id: &str) -> bool {
    matches!(page, Page::Album(p) | Page::Playlist(p) | Page::Artist(p) | Page::Genre(p) if p == id)
}

type PageSlot<'a, T> = (
    &'a mut HashMap<String, Load<T>>,
    &'a mut VecDeque<String>,
    &'a Page,
    &'a [Page],
    Option<&'a str>,
);

fn touch_lru<T>(
    map: &mut HashMap<String, Load<T>>,
    order: &mut VecDeque<String>,
    cap: usize,
    id: &str,
    protected: impl Fn(&str) -> bool,
) {
    order.retain(|key| key != id);
    order.push_back(id.to_string());
    let mut spun = 0;
    while order.len() > cap && spun <= order.len() {
        spun += 1;
        let Some(old) = order.pop_front() else {
            break;
        };
        if protected(&old) {
            order.push_back(old);
            if order.iter().all(|key| protected(key)) {
                break;
            }
            continue;
        }
        map.remove(&old);
    }
}

fn touch_page<T>(
    map: &mut HashMap<String, Load<T>>,
    order: &mut VecDeque<String>,
    id: &str,
    page: &Page,
    back: &[Page],
    extra: Option<&str>,
) {
    touch_lru(map, order, PAGE_CACHE, id, |k| {
        extra == Some(k) || page_has_id(page, k) || back.iter().any(|p| page_has_id(p, k))
    });
}

macro_rules! page_slot {
    ($map:ident, $lru:ident) => {
        |s: &mut Self| (&mut s.$map, &mut s.lrus.$lru, &s.page, &s.back, None)
    };
}

const OFFLINE_BROWSE_MSG: rune_i18n::Key = msg!("page.offline_browse");

impl Lyra {
    pub(super) fn catalog_load<T>(&mut self, r: lyra_core::Result<T>) -> Load<T> {
        if let Err(err) = &r {
            self.note_session_error(err);
        }
        Load::from(r)
    }

    fn album_slot(s: &mut Self) -> PageSlot<'_, Album> {
        (&mut s.albums, &mut s.lrus.albums, &s.page, &s.back, None)
    }

    /// Touches an album page and invalidates request tokens for any album the LRU evicted.
    fn touch_album_page(&mut self, id: &str) {
        {
            let (map, order, page, back, extra) = Self::album_slot(self);
            touch_page(map, order, id, page, back, extra);
        }
        let albums = &self.albums;
        self.album_loads.retain(|key, _| albums.contains_key(key));
        self.album_loading_more
            .retain(|key| albums.contains_key(key));
        self.startup
            .pending_album_details
            .retain(|key, _| albums.contains_key(key));
    }

    fn invalidate_album_load(&mut self, id: &str) {
        self.album_loads.remove(id);
        self.album_loading_more.remove(id);
        self.startup.pending_album_details.remove(id);
    }

    /// Whether every track of a split-loaded album has arrived. Details for shelves or
    /// popularity alone do not hold back playback of an already complete track list.
    pub(super) fn album_tracks_complete(&self, id: &str) -> bool {
        !self.album_loading_more.contains(id)
            && !self
                .startup
                .pending_album_details
                .get(id)
                .is_some_and(|core| core.extra_tracks_next.is_some())
    }

    /// Requests the secondary details of a cached album whose earlier details request was
    /// interrupted, failed, or never started. Returns whether a fresh request started.
    fn reissue_album_details(&mut self, id: &str) -> bool {
        if self.offline_mode || !self.can_spawn() || self.album_loads.contains_key(id) {
            return false;
        }
        let Some(details_core) = self.startup.pending_album_details.get(id).cloned() else {
            return false;
        };
        self.album_load_seq = self.album_load_seq.wrapping_add(1);
        let token = self.album_load_seq;
        self.album_loads.insert(id.to_string(), token);
        if details_core.extra_tracks_next.is_some() {
            self.album_loading_more.insert(id.to_string());
        } else {
            self.album_loading_more.remove(id);
        }
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "album details",
            move |be| {
                let res = be.catalog.album_details(&key, &details_core);
                (key, res)
            },
            move |s, (id, res)| s.finish_album_details(epoch, id, token, res),
        );
        true
    }

    fn playlist_slot(s: &mut Self) -> PageSlot<'_, Playlist> {
        (
            &mut s.playlists,
            &mut s.lrus.playlists,
            &s.page,
            &s.back,
            None,
        )
    }

    fn on_library_tab(&self, tab: LibTab) -> bool {
        self.sync || self.page == Page::Library(tab)
    }

    fn want_shelf_art(&mut self, shelves: &[Shelf]) {
        self.want_arts(
            shelves
                .iter()
                .flat_map(|sh| sh.items.iter().take(8))
                .map(Item::artwork),
            crate::art::SMALL,
            ART_PREFETCH_CAP,
        );
    }

    /// Re-runs the load for the page that failed. Failed slots are not kept, so this
    /// is also what a later visit would do.
    pub fn retry_load(&mut self) {
        let page = self.page.clone();
        match &page {
            Page::Home => self.home = Load::Idle,
            Page::Search => {
                if matches!(self.genres, Load::Failed(_)) {
                    self.genres = Load::Idle;
                    self.load_genres();
                }
                if self.search_scope == crate::search::SearchScope::Library {
                    self.forget_failed_library_loads();
                }
                self.results = Load::Idle;
                self.search_now(true);
                return;
            }
            Page::Library(LibTab::Recent) => self.recent = Load::Idle,
            Page::Library(LibTab::Albums) => self.lib_albums = Load::Idle,
            Page::Library(LibTab::Songs) => self.lib_songs = Load::Idle,
            Page::Library(LibTab::Downloaded) => self.downloads.collections = Load::Idle,
            Page::Library(LibTab::Playlists) => self.lib_playlists = Load::Idle,
            // The list, or only the artist beside it.
            Page::Library(LibTab::Artists) if load_kept(&self.lib_artists) => {}
            Page::Library(LibTab::Artists) => self.lib_artists = Load::Idle,
            Page::Library(LibTab::MadeForYou) => self.made_for_you = Load::Idle,
            Page::Album(id) => {
                self.albums.insert(id.clone(), Load::Idle);
            }
            Page::Playlist(id) => {
                if !self.defer_playlist_reload_if_writing(id) {
                    self.playlists.insert(id.clone(), Load::Idle);
                }
            }
            Page::SmartPlaylist(_) => self.lib_songs = Load::Idle,
            Page::Artist(id) => {
                self.artists.insert(id.clone(), Load::Idle);
                self.artist_load = None;
            }
            Page::Settings => {
                self.settings.lossless = Load::Idle;
                self.refresh_lossless();
                return;
            }
            Page::Radio => self.radio = Load::Idle,
            Page::Browse => self.browse = Load::Idle,
            Page::Genre(id) => {
                self.genre_pages.insert(id.clone(), Load::Idle);
            }
        }
        self.ensure_page(&page);
    }

    pub fn track_in_library(&self, track: &Track) -> bool {
        track.in_library || has_library_mark(&self.library_added, track_kind(track), &track.id)
    }

    pub fn album_in_library(&self, album: &Album) -> bool {
        album.in_library || self.album_id_in_library(&album.id)
    }

    pub fn album_id_in_library(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        has_library_mark(&self.library_added, LibraryAdd::Album, id)
            || self
                .albums
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|album| album.in_library)
    }

    pub fn playlist_in_library(&self, playlist: &Playlist) -> bool {
        playlist.is_library || playlist.in_library || self.playlist_id_in_library(&playlist.id)
    }

    pub fn playlist_id_in_library(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        id.starts_with("p.")
            || has_library_mark(&self.library_added, LibraryAdd::Playlist, id)
            || self
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|playlist| playlist.is_library || playlist.in_library)
    }

    pub fn add_track_to_library(&mut self, track: &Track) {
        if !self.track_in_library(track) {
            self.add_library(
                track_kind(track),
                &track.id,
                Vec::new(),
                vec![track.clone()],
            );
        }
    }

    pub fn add_album_to_library(&mut self, id: &str) {
        let (extra, added_tracks) = self
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|album| {
                let extra = album
                    .tracks
                    .iter()
                    .filter(|t| !t.id.trim().is_empty())
                    .map(|t| (track_kind(t), t.id.clone()))
                    .collect();
                let added_tracks = album
                    .tracks
                    .iter()
                    .filter(|t| !t.id.trim().is_empty())
                    .cloned()
                    .collect();
                (extra, added_tracks)
            })
            .unwrap_or_default();
        self.add_library(LibraryAdd::Album, id, extra, added_tracks);
    }

    pub fn add_playlist_to_library(&mut self, id: &str) {
        self.add_library(LibraryAdd::Playlist, id, Vec::new(), Vec::new());
    }

    /// Marks the resource immediately, then posts `POST /v1/me/library`. A failed
    /// call removes only the marks this attempt added. Success reloads Recently
    /// Added and the matching library list.
    fn add_library(
        &mut self,
        kind: LibraryAdd,
        id: &str,
        extra: Vec<(LibraryAdd, String)>,
        added_tracks: Vec<Track>,
    ) {
        let id = id.trim();
        if id.is_empty() || self.already_in_library(kind, id) {
            return;
        }
        if self.offline_mode {
            self.show_info_toast(tr!("toast.library_offline"));
            return;
        }
        if !self.can_mutate_library_playlists() {
            return;
        }
        let mut fresh = Vec::new();
        if self.library_added.insert(library_mark(kind, id)) {
            fresh.push((kind, id.to_string()));
        }
        for (extra_kind, extra_id) in extra {
            let extra_id = extra_id.trim();
            if extra_id.is_empty() {
                continue;
            }
            if self
                .library_added
                .insert(library_mark(extra_kind, extra_id))
            {
                fresh.push((extra_kind, extra_id.to_string()));
            }
        }
        if fresh.is_empty() {
            return;
        }
        if !self.sync && self.handle.is_none() {
            self.revert_library(&fresh);
            log::warn!("could not add to library: no ui handle");
            return;
        }
        let primary = id.to_string();
        self.spawn_account_change(
            "library-add",
            tr!("toast.library_failed"),
            {
                let primary = primary.clone();
                move |be, epoch| epoch.request(|| be.add_to_library(kind, &primary))
            },
            move |s, ()| {
                let now = crate::recommend::now_unix_secs();
                let mut noted = false;
                for tr in &added_tracks {
                    noted |= s.play_stats.note_added_to_library(tr, now);
                }
                if noted {
                    s.persist_play_stats();
                }
                s.refresh_library_lists(kind);
            },
            move |s, _| {
                if s.library_added.contains(&library_mark(kind, &primary)) {
                    s.revert_library(&fresh);
                }
            },
        );
    }

    // ── Popular track tracking ───────────────────────────────────────────────

    /// Whether `track` should display the Apple Music-style popular track marker on its album.
    pub fn is_popular_track(&self, track: &Track) -> bool {
        if track.popular {
            return true;
        }
        let id = track.id.trim();
        if !id.is_empty() && self.popular_track_ids.contains(id) {
            return true;
        }
        if !track.is_music_video
            && let Some(key) = crate::play_stats::normalized_track_key(&track.title, &track.artist)
            && self.popular_track_keys.contains(&key)
        {
            return true;
        }
        false
    }

    pub(super) fn record_popular_tracks<'a>(
        &mut self,
        tracks: impl IntoIterator<Item = &'a Track>,
    ) -> bool {
        let mut added = false;
        for tr in tracks {
            let id = tr.id.trim();
            if !id.is_empty()
                && self.popular_track_ids.len() < MAX_POPULAR_TRACKS
                && self.popular_track_ids.insert(id.to_string())
            {
                added = true;
            }
            if !tr.is_music_video
                && self.popular_track_keys.len() < MAX_POPULAR_TRACKS
                && let Some(key) = crate::play_stats::normalized_track_key(&tr.title, &tr.artist)
                && self.popular_track_keys.insert(key)
            {
                added = true;
            }
        }
        added
    }

    pub(super) fn record_popular_shelves(&mut self, shelves: &[Shelf]) {
        let mut added = false;
        for sh in shelves {
            let is_top_songs =
                sh.id.starts_with("songs-") || sh.title.to_ascii_lowercase().contains("top song");
            for item in &sh.items {
                if let Item::Track(tr) = item
                    && !tr.is_music_video
                    && (is_top_songs || tr.popular)
                {
                    added |= self.record_popular_tracks(std::iter::once(tr));
                }
            }
        }
        if added {
            self.propagate_popular_to_loaded_albums();
        }
    }

    pub(super) fn record_popular_search(&mut self, res: &lyra_core::SearchResults) {
        let mut added = false;
        for item in &res.top {
            match item {
                Item::Track(tr) if !tr.is_music_video => {
                    added |= self.record_popular_tracks(std::iter::once(tr));
                }
                Item::Artist(a) => added |= self.record_popular_tracks(&a.top_songs),
                _ => {}
            }
        }
        for tr in &res.songs {
            if tr.popular {
                added |= self.record_popular_tracks(std::iter::once(tr));
            }
        }
        for artist in &res.artists {
            added |= self.record_popular_tracks(&artist.top_songs);
        }
        if added {
            self.propagate_popular_to_loaded_albums();
        }
    }

    fn propagate_popular_to_loaded_albums(&mut self) -> bool {
        let mut changed = false;
        for load in self.albums.values_mut() {
            if let Load::Ready(album) = load {
                changed |=
                    apply_popular_sets(album, &self.popular_track_ids, &self.popular_track_keys);
            }
        }
        changed
    }

    fn already_in_library(&self, kind: LibraryAdd, id: &str) -> bool {
        match kind {
            LibraryAdd::Song | LibraryAdd::MusicVideo => {
                has_library_mark(&self.library_added, kind, id)
            }
            LibraryAdd::Album => self.album_id_in_library(id),
            LibraryAdd::Playlist => self.playlist_id_in_library(id),
        }
    }

    fn revert_library(&mut self, marks: &[(LibraryAdd, String)]) {
        for (kind, id) in marks {
            self.library_added.remove(&library_mark(*kind, id));
        }
    }

    /// The library changed, so lists asked for before are out of date and get dropped when they
    /// arrive. Those that were still loading start over.
    pub(super) fn library_changed(&mut self) {
        self.outdate_library_lists();
        // An older fetch that already ran cannot save its stale list over the startup snapshot.
        // Prune or remove what it did save too, so a deleted playlist cannot return next launch.
        let keep: Option<HashSet<String>> = self
            .lib_playlists
            .ready()
            .map(|list| list.iter().map(|playlist| playlist.id.clone()).collect());
        match keep {
            Some(ids) => {
                self.startup
                    .update::<Vec<Playlist>>("playlists", |snapshot| {
                        snapshot.retain(|playlist| ids.contains(&playlist.id));
                    });
                let mut keep_recent = ids;
                for playlist in &self.session_playlists {
                    keep_recent.insert(playlist.id.clone());
                }
                if let Load::Ready(recent) = &mut self.recent {
                    recent.retain(
                        |item| !matches!(item, Item::Playlist(p) if !keep_recent.contains(&p.id)),
                    );
                }
                self.startup.update::<Vec<Item>>("recent", |snapshot| {
                    snapshot.retain(
                        |item| !matches!(item, Item::Playlist(p) if !keep_recent.contains(&p.id)),
                    );
                });
            }
            None => {
                self.startup.invalidate("playlists");
                let _ = self.startup.ticket("recent");
            }
        }
        self.ensure_library_page();
    }

    fn outdate_library_lists(&mut self) {
        self.library_epoch = self.library_epoch.wrapping_add(1);
        startup::reset_loading(&mut self.recent);
        startup::reset_loading(&mut self.lib_albums);
        startup::reset_loading(&mut self.lib_songs);
        startup::reset_loading(&mut self.lib_playlists);
        startup::reset_loading(&mut self.lib_artists);
    }

    fn ensure_library_page(&mut self) {
        if matches!(self.page, Page::Library(_) | Page::SmartPlaylist(_)) {
            self.ensure_page(&self.page.clone());
        }
    }

    /// Asks for the changed lists again. The ones on screen stay until the new ones are here: a
    /// large library takes a while.
    fn refresh_library_lists(&mut self, kind: LibraryAdd) {
        self.outdate_library_lists();
        let before = std::mem::replace(&mut self.startup.force_refresh, true);
        self.load_recent();
        if kind == LibraryAdd::Playlist {
            self.load_library_playlists();
        } else {
            self.load_library_songs();
            self.load_library_artists();
        }
        if kind == LibraryAdd::Album {
            self.load_library_albums();
        }
        self.startup.force_refresh = before;
        self.ensure_library_page();
    }

    /// Gets the page on screen, Home and the library again, for changes made on another device.
    pub fn refresh(&mut self) {
        if self.offline_mode {
            self.show_info_toast(tr!("toast.refresh_offline"));
            return;
        }
        match self.page.clone() {
            Page::Album(id) => {
                self.albums.remove(&id);
                self.invalidate_album_load(&id);
            }
            Page::Playlist(id) => {
                if !super::playlist_edit::is_pending_playlist(&id)
                    && !self.defer_playlist_reload_if_writing(&id)
                {
                    drop(self.playlists.remove(&id));
                }
            }
            Page::Artist(id) => {
                self.artists.remove(&id);
                self.artist_load = None;
            }
            Page::Genre(id) => drop(self.genre_pages.remove(&id)),
            Page::Browse => self.browse = Load::Idle,
            Page::Radio => self.radio = Load::Idle,
            Page::Library(LibTab::Artists) => self.lib_artist_detail.clear(),
            _ => {}
        }
        // Favourites taken back on another device are found by loading their playlist again.
        let favorites = self
            .lib_playlists
            .ready()
            .and_then(|list| Playlist::find_favorite_songs(list))
            .map(|favorites| favorites.id.clone());
        if let Some(id) = favorites
            && !self.defer_playlist_reload_if_writing(&id)
        {
            self.playlists.remove(&id);
        }
        // The new list can mark another one of those that are open.
        self.favorites_stale.clear();
        self.favorites_catalog_complete = false;
        self.favorite_states.clear();
        self.favorite_hydrate_seq = self.favorite_hydrate_seq.wrapping_add(1);
        self.favorite_hydrate_ids.clear();
        self.favorite_hydrate_epoch = self.favorite_hydrate_epoch.wrapping_add(1);
        if self.marked_favorites().is_none() {
            let open = self.playlists.values().filter_map(Load::ready);
            let open = open.filter(|p| p.is_library).map(|p| p.id.clone());
            self.favorites_stale.extend(open);
        }
        self.be.forget_catalog_cache();
        let play = self.pending_play.take();
        self.refresh_startup_catalog();
        // Mock pins/folders must be hydrated under the new catalog generation, or their
        // completions would be discarded. Signed-in catalogs hydrate in load_library_playlists.
        if !self.settings.creds.signed_in() {
            self.hydrate_library_pins();
            self.hydrate_playlist_folders();
        }
        // The load that a Play button waited for starts over with it.
        match play {
            Some(PendingPlay::Album { id, start }) => self.play_album(&id, start),
            Some(PendingPlay::Playlist { id, start }) => self.play_playlist(&id, start),
            other => self.pending_play = other,
        }
        if self.page == Page::Search {
            self.search_cache.clear();
            self.search_now(false);
        }
        if let Some(id) = self.now.as_ref().map(|track| track.id.clone()) {
            // A song without lyrics may have got some.
            if self.current_lyrics().is_none() {
                self.lyrics.remove(&id);
            }
            self.load_lyrics(&id);
        }
        self.show_info_toast(tr!("toast.refreshing"));
    }

    /// Starts whatever the page needs.
    pub fn ensure_page(&mut self, page: &Page) {
        match page {
            Page::Home => self.load_home(),
            Page::Browse => self.load_browse(),
            Page::Radio => self.load_radio(),
            Page::Search => self.load_genres(),
            Page::Genre(id) => self.load_genre(id),
            Page::Library(LibTab::Recent) => self.load_recent(),
            Page::Library(LibTab::Artists) => {
                self.load_library_artists();
                self.open_first_library_artist();
                if let Some(id) = self.library_artist_id.clone() {
                    self.load_library_artist(&id);
                }
            }
            Page::Library(LibTab::Albums) => self.load_library_albums(),
            Page::Library(LibTab::Songs) => self.load_library_songs(),
            Page::Library(LibTab::MadeForYou) => self.load_made_for_you(),
            Page::Library(LibTab::Playlists) => self.load_library_playlists(),
            Page::Library(LibTab::Downloaded) => self.refresh_downloads(),
            Page::Album(id) => self.load_album(id),
            Page::Playlist(id) => self.load_playlist(id),
            Page::SmartPlaylist(id) => self.ensure_smart_playlist_sources(id),
            Page::Artist(id) => self.load_artist(id),
            Page::Settings => {
                self.refresh_media_cache();
                self.refresh_lossless();
                if !self.sync || self.be.mock {
                    self.refresh_output_devices();
                }
            }
        }
    }

    // ── Loads ───────────────────────────────────────────────────────────────

    pub fn load_home(&mut self) {
        #[cfg(feature = "real")]
        let reported = self.history.as_ref().is_some_and(|h| h.take_home_refresh());
        #[cfg(not(feature = "real"))]
        let reported = false;
        self.load_home_if_needed(reported);
    }

    fn load_home_if_needed(&mut self, reported: bool) {
        if self.offline_mode {
            if self.home.ready().is_none() {
                self.home = Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into());
            }
            return;
        }
        if !startup::begin(&mut self.home, reported || self.startup.force_refresh) {
            return;
        }
        self.home_request = self.home_request.wrapping_add(1);
        let request = self.home_request;
        let ticket = self.startup.ticket("home");
        let epoch = self.catalog_gen;
        self.spawn(
            "home",
            move |be| startup::remember(ticket, be.catalog.home()),
            move |s, r| s.finish_home(epoch, request, r),
        );
    }

    fn finish_home(&mut self, epoch: u64, request: u64, r: lyra_core::Result<Vec<Shelf>>) -> bool {
        if epoch != self.catalog_gen || request != self.home_request {
            return false;
        }
        if let Ok(shelves) = &r {
            self.record_popular_shelves(shelves);
            if self.sync || self.page == Page::Home {
                self.want_shelf_art(shelves);
            }
        }
        let success = r.is_ok();
        let next = self.catalog_load(r);
        if success || self.home.ready().is_none() {
            self.home = next;
        }
        true
    }

    fn spawn_slot<T: Send + 'static>(
        &mut self,
        name: &'static str,
        slot: fn(&mut Self) -> &mut Load<T>,
        fetch: fn(&crate::backend::Backend) -> lyra_core::Result<T>,
        on_ready: fn(&mut Self, &T),
    ) {
        if load_kept(slot(self)) {
            return;
        }
        if self.offline_mode {
            *slot(self) = Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into());
            return;
        }
        let epoch = self.catalog_gen;
        *slot(self) = Load::Loading;
        self.spawn(name, fetch, move |s, r| {
            if epoch != s.catalog_gen {
                return false;
            }
            if let Ok(v) = &r {
                on_ready(s, v);
            }
            *slot(s) = s.catalog_load(r);
            true
        });
    }

    pub fn load_radio(&mut self) {
        self.spawn_slot(
            "radio",
            |s| &mut s.radio,
            |be| be.catalog.radio(),
            |s, home: &RadioHome| {
                let stations = home
                    .live
                    .iter()
                    .chain(&home.personal)
                    .chain(&home.recent)
                    .chain(home.genres.iter().flat_map(|g| g.stations.iter()));
                s.want_arts(
                    stations.map(|st| st.artwork.as_ref()),
                    crate::art::SMALL,
                    ART_PREFETCH_CAP,
                );
            },
        );
    }

    pub fn load_browse(&mut self) {
        self.spawn_slot(
            "browse",
            |s| &mut s.browse,
            |be| be.catalog.browse(),
            |s, page| {
                s.record_popular_shelves(&page.charts);
                s.want_shelf_art(&page.charts);
                if !matches!(s.genres, Load::Ready(_)) {
                    s.genres = Load::Ready(page.genres.clone());
                }
            },
        );
    }

    pub fn load_genres(&mut self) {
        self.spawn_slot(
            "genres",
            |s| &mut s.genres,
            |be| be.catalog.genres(),
            |_, _| {},
        );
    }

    fn finish_cached<T>(
        &mut self,
        epoch: u64,
        id: String,
        mut r: lyra_core::Result<T>,
        slot: fn(&mut Self) -> PageSlot<'_, T>,
        on_ready: impl FnOnce(&mut Self, &str, &mut T),
    ) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        if let Ok(v) = &mut r {
            on_ready(self, &id, v);
        }
        let load = self.catalog_load(r);
        let (map, order, page, back, extra) = slot(self);
        map.insert(id.clone(), load);
        touch_page(map, order, &id, page, back, extra);
        true
    }

    fn spawn_cached_load<T: Send + 'static>(
        &mut self,
        name: &'static str,
        id: &str,
        slot: fn(&mut Self) -> PageSlot<'_, T>,
        fetch: fn(&crate::backend::Backend, &str) -> lyra_core::Result<T>,
        on_ready: fn(&mut Self, &str, &mut T),
        after: fn(&mut Self),
    ) {
        let offline = self.offline_mode;
        {
            let (map, order, page, back, extra) = slot(self);
            touch_page(map, order, id, page, back, extra);
            if map.get(id).is_some_and(load_kept) {
                return;
            }
            if offline {
                map.insert(
                    id.into(),
                    Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into()),
                );
                return;
            }
            map.insert(id.into(), Load::Loading);
        }
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            name,
            move |be| {
                let res = fetch(be, &key);
                (key, res)
            },
            move |s, (id, r)| {
                let ok = s.finish_cached(epoch, id, r, slot, on_ready);
                if ok {
                    after(s);
                }
                ok
            },
        );
    }

    pub fn load_genre(&mut self, id: &str) {
        self.spawn_cached_load(
            "genre",
            id,
            page_slot!(genre_pages, genres),
            |be, k| be.catalog.genre(k),
            |s, _, detail| {
                s.record_popular_shelves(&detail.shelves);
                s.want_shelf_art(&detail.shelves);
            },
            |_| {},
        );
    }

    pub fn load_album(&mut self, id: &str) {
        if !self.be.catalog.splits_album_summary() {
            self.spawn_cached_load(
                "album",
                id,
                Self::album_slot,
                |be, k| be.catalog.album(k),
                Self::on_album_ready,
                Self::resume_pending_play,
            );
            return;
        }
        self.touch_album_page(id);
        if self.albums.get(id).is_some_and(load_kept) {
            if matches!(self.albums.get(id), Some(Load::Ready(_))) {
                self.reissue_album_details(id);
            }
            return;
        }
        self.invalidate_album_load(id);
        if self.offline_mode {
            self.albums.insert(
                id.into(),
                Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into()),
            );
            return;
        }
        self.albums.insert(id.into(), Load::Loading);
        self.album_load_seq = self.album_load_seq.wrapping_add(1);
        let token = self.album_load_seq;
        self.album_loads.insert(id.into(), token);
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "album",
            move |be| {
                let res = be.catalog.album_summary(&key);
                (key, res)
            },
            move |s, (id, res)| s.finish_album_core(epoch, id, token, res),
        );
    }

    fn finish_album_core(
        &mut self,
        epoch: u64,
        id: String,
        token: u64,
        res: lyra_core::Result<AlbumCore>,
    ) -> bool {
        if epoch != self.catalog_gen
            || self.album_loads.get(&id) != Some(&token)
            || !matches!(self.albums.get(&id), Some(Load::Loading))
        {
            return false;
        }
        match res {
            Ok(mut core) => {
                let needs_details = core.needs_details;
                let has_more_tracks = core.extra_tracks_next.is_some();
                let details_core = needs_details.then(|| AlbumCore {
                    album: Album {
                        id: core.album.id.clone(),
                        title: core.album.title.clone(),
                        artist: core.album.artist.clone(),
                        artist_id: core.album.artist_id.clone(),
                        release_year: core.album.release_year,
                        release_date: core.album.release_date.clone(),
                        date_added: core.album.date_added.clone(),
                        genre: core.album.genre.clone(),
                        in_library: core.album.in_library,
                        ..Album::default()
                    },
                    extra_tracks_next: core.extra_tracks_next.clone(),
                    catalog_id: core.catalog_id.clone(),
                    needs_details: true,
                });
                if let Some(core) = &details_core {
                    self.startup
                        .pending_album_details
                        .insert(id.clone(), core.clone());
                } else {
                    self.startup.pending_album_details.remove(&id);
                }
                self.on_album_ready_inner(&id, &mut core.album, needs_details);
                self.albums.insert(id.clone(), Load::Ready(core.album));
                self.touch_album_page(&id);
                let spawn_details =
                    details_core.is_some() && !self.offline_mode && self.can_spawn();
                if has_more_tracks && spawn_details {
                    self.album_loading_more.insert(id.clone());
                } else {
                    self.album_loading_more.remove(&id);
                }
                self.resume_pending_play();
                if let Some(details_core) = details_core
                    && spawn_details
                {
                    let key = id.clone();
                    self.spawn(
                        "album details",
                        move |be| {
                            let res = be.catalog.album_details(&key, &details_core);
                            (key, res)
                        },
                        move |s, (id, res)| s.finish_album_details(epoch, id, token, res),
                    );
                } else {
                    self.album_loads.remove(&id);
                }
                true
            }
            Err(err) => {
                self.invalidate_album_load(&id);
                let load = self.catalog_load(Err(err));
                self.albums.insert(id.clone(), load);
                self.touch_album_page(&id);
                self.resume_pending_play();
                true
            }
        }
    }

    fn finish_album_details(
        &mut self,
        epoch: u64,
        id: String,
        token: u64,
        res: lyra_core::Result<AlbumDetails>,
    ) -> bool {
        if epoch != self.catalog_gen
            || self.album_loads.get(&id) != Some(&token)
            || !matches!(self.albums.get(&id), Some(Load::Ready(_)))
        {
            return false;
        }
        let tracks_incomplete = self.album_loading_more.contains(&id)
            || self
                .startup
                .pending_album_details
                .get(&id)
                .is_some_and(|core| core.extra_tracks_next.is_some());
        self.album_loads.remove(&id);
        self.album_loading_more.remove(&id);
        let details = match res {
            Ok(details) => details,
            Err(err) => {
                self.note_session_error(&err);
                log::debug!("album details unavailable for {id}: {err}");
                if tracks_incomplete {
                    self.fail_incomplete_album_waiters(&id, &err);
                }
                self.resume_pending_play();
                return false;
            }
        };
        if details.incomplete {
            log::debug!("album enrichment incomplete for {id}; keeping details pending");
        } else {
            self.startup.pending_album_details.remove(&id);
        }
        if !details.top_songs.is_empty() {
            self.record_popular_tracks(&details.top_songs);
        }
        if let Some(cat) = &details.catalog_album {
            self.record_popular_tracks(cat.tracks.iter().filter(|t| t.popular));
        }
        let mut new_tracks: Vec<Track> = Vec::new();
        let mut extra_art = Vec::new();
        let mut changed = false;
        if let Some(Load::Ready(album)) = self.albums.get_mut(&id) {
            if let Some(mut cat) = details.catalog_album {
                cat.in_library = true;
                if cat.date_added.is_none() {
                    cat.date_added = album.date_added.clone();
                }
                cat.traits = merge_audio_traits(album.traits, cat.traits);
                apply_popular_sets(&mut cat, &self.popular_track_ids, &self.popular_track_keys);
                let existing_ids: HashSet<String> =
                    album.tracks.iter().map(|t| t.id.clone()).collect();
                new_tracks = cat
                    .tracks
                    .iter()
                    .filter(|t| !existing_ids.contains(&t.id))
                    .cloned()
                    .collect();
                if cat.tracks.is_empty() && !album.tracks.is_empty() {
                    cat.tracks = std::mem::take(&mut album.tracks);
                }
                extra_art = cat
                    .more_by
                    .iter()
                    .chain(&cat.related)
                    .chain(&cat.other_versions)
                    .filter_map(|extra| extra.artwork.clone())
                    .collect();
                *album = cat;
                changed = true;
            } else {
                if !details.extra_tracks.is_empty() {
                    new_tracks = details.extra_tracks.clone();
                    album.tracks.extend(details.extra_tracks);
                    changed = true;
                }
                if !details.more_by.is_empty() {
                    album.more_by = details.more_by;
                    changed = true;
                }
                if !details.related.is_empty() {
                    album.related = details.related;
                    changed = true;
                }
                if !details.other_versions.is_empty() {
                    album.other_versions = details.other_versions;
                    changed = true;
                }
                changed |=
                    apply_popular_sets(album, &self.popular_track_ids, &self.popular_track_keys);
                extra_art = album
                    .more_by
                    .iter()
                    .chain(&album.related)
                    .chain(&album.other_versions)
                    .filter_map(|extra| extra.artwork.clone())
                    .collect();
            }
        }
        changed |= self.propagate_popular_to_loaded_albums();
        if !extra_art.is_empty() {
            self.want_arts(extra_art.iter().map(Some), crate::art::SMALL, 16);
        }
        if !new_tracks.is_empty() {
            self.hydrate_song_favorites(new_tracks.iter());
        }
        self.resume_pending_play();
        changed
    }

    fn on_album_ready(&mut self, id: &str, a: &mut Album) {
        self.on_album_ready_inner(id, a, false);
    }

    fn on_album_ready_inner(&mut self, _: &str, a: &mut Album, defer_popular_fetch: bool) {
        // Session favorites can enter smart playlists from this page even before library sync.
        if !self.favorites.is_empty() {
            self.invalidate_smart_playlist_cache();
        }
        self.record_popular_tracks(a.tracks.iter().filter(|t| t.popular));
        apply_popular_sets(a, &self.popular_track_ids, &self.popular_track_keys);
        if !defer_popular_fetch
            && !a.tracks.is_empty()
            && !a.tracks.iter().any(|t| t.popular)
            && let Some(artist_id) = a
                .artist_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty() && !id.starts_with("r."))
        {
            if let Some(cached) = self.artists.get(artist_id).and_then(Load::ready) {
                let top_songs = cached.top_songs.clone();
                self.record_popular_tracks(&top_songs);
                apply_popular_sets(a, &self.popular_track_ids, &self.popular_track_keys);
            } else if !self.offline_mode
                && !self.popular_artists_fetched.contains(artist_id)
                && (self.sync || self.handle.is_some())
            {
                let aid = artist_id.to_string();
                let epoch = self.catalog_gen;
                self.popular_artists_fetched.insert(aid.clone());
                self.spawn(
                    "album popular tracks",
                    move |be| be.catalog.artist_summary(&aid),
                    move |s, res| {
                        if epoch != s.catalog_gen {
                            return false;
                        }
                        if let Ok(Some(artist)) = res {
                            let added = s.record_popular_tracks(&artist.top_songs);
                            let updated = s.propagate_popular_to_loaded_albums();
                            return added || updated;
                        }
                        false
                    },
                );
                apply_popular_sets(a, &self.popular_track_ids, &self.popular_track_keys);
            }
        }
        self.want_art(a.artwork.as_ref(), crate::art::LARGE);
        self.want_arts(
            a.more_by
                .iter()
                .chain(&a.related)
                .chain(&a.other_versions)
                .map(|extra| extra.artwork.as_ref()),
            crate::art::SMALL,
            16,
        );
        self.hydrate_song_favorites(a.tracks.iter());
    }

    #[cfg(test)]
    fn finish_album(&mut self, epoch: u64, id: String, r: lyra_core::Result<Album>) -> bool {
        let ok = self.finish_cached(epoch, id, r, Self::album_slot, Self::on_album_ready);
        if ok {
            self.resume_pending_play();
        }
        ok
    }

    pub fn load_playlist(&mut self, id: &str) {
        if self.defer_playlist_reload_if_writing(id) {
            return;
        }
        let offline = self.offline_mode;
        {
            let (map, order, page, back, extra) = Self::playlist_slot(self);
            touch_page(map, order, id, page, back, extra);
            if map.get(id).is_some_and(load_kept) {
                return;
            }
            if offline {
                map.insert(
                    id.into(),
                    Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into()),
                );
                return;
            }
            map.insert(id.into(), Load::Loading);
        }
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.playlist_load_seq = self.playlist_load_seq.wrapping_add(1);
        let load_token = self.playlist_load_seq;
        self.playlist_loads.insert(
            key.clone(),
            super::PlaylistLoad {
                token: load_token,
                invalidated_by_write: false,
            },
        );
        self.spawn(
            "playlist",
            move |be| {
                let res = be.catalog.playlist(&key);
                (key, res)
            },
            move |s, (id, r)| s.finish_playlist_load(epoch, id, load_token, r),
        );
    }

    fn finish_playlist_load(
        &mut self,
        epoch: u64,
        id: String,
        load_token: u64,
        r: lyra_core::Result<Playlist>,
    ) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        let Some(load) = self.playlist_loads.get(&id) else {
            return false;
        };
        if load.token != load_token {
            return false;
        }
        let invalidated = load.invalidated_by_write;
        self.playlist_loads.remove(&id);
        if self.defer_playlist_reload_if_writing(&id) {
            return false;
        }
        if invalidated {
            if self.playlists.contains_key(&id) {
                self.reload_playlist_from_server(&id);
            }
            return false;
        }
        let ok = self.finish_cached(epoch, id, r, Self::playlist_slot, Self::on_playlist_ready);
        if ok {
            self.resume_pending_play();
        }
        ok
    }

    fn on_playlist_ready(&mut self, id: &str, p: &mut Playlist) {
        // Session favorites can enter smart playlists from this page even before library sync.
        if !self.favorites.is_empty() {
            self.invalidate_smart_playlist_cache();
        }
        self.favorites_stale.remove(id);
        p.is_favorites |= self.marked_favorites() == Some(id);
        self.apply_saved_playlist_order(id, p);
        if self.lists_favorites(p) {
            log::info!("Favorite Songs has {} songs", p.tracks.len());
            // The whole list, so what it lacks is no favourite any more, unless this session
            // has a newer pending or recently accepted local change.
            self.favorites.clear();
            self.favorites_from.clear();
            self.favorite_states.clear();
            self.seed_favorites_from_playlist(p);
            let recent = self.clock - FAVORITE_SYNC_SECS;
            if self
                .lib_playlists
                .ready()
                .is_none_or(|list| !list.iter().any(|p| p.is_favorites))
            {
                for (song, at) in &self.favorited_here {
                    self.favorited_unsure
                        .entry(song.clone())
                        .or_insert((*at, HashSet::new()));
                }
                for (song, (_, had_by)) in &mut self.favorited_unsure {
                    if self.favorites.contains(song) {
                        had_by.insert(id.to_owned());
                    }
                }
            }
            self.favorited_here
                .retain(|song, at| *at > recent && !self.favorites.contains(song));
            let recent_favorites: Vec<String> = self.favorited_here.keys().cloned().collect();
            for song in recent_favorites {
                self.favorites.insert(song.clone());
                self.favorite_states
                    .insert(song, lyra_core::FavoriteState::Favorite);
            }
            for (song, at) in &self.unfavorited_here {
                if *at > recent {
                    self.favorites.remove(song);
                    self.favorite_states
                        .insert(song.clone(), lyra_core::FavoriteState::NotFavorite);
                }
            }
            let pending: Vec<(String, lyra_core::FavoriteState)> = self
                .favorite_pending
                .iter()
                .map(|(song, (_, state))| (song.clone(), *state))
                .collect();
            for (song, state) in pending {
                match state {
                    lyra_core::FavoriteState::Favorite => {
                        self.favorites.insert(song.clone());
                        self.favorite_states.insert(song, state);
                    }
                    lyra_core::FavoriteState::NotFavorite => {
                        self.favorites.remove(&song);
                        self.favorite_states.insert(song, state);
                    }
                    lyra_core::FavoriteState::Unknown => {}
                }
            }
            self.favorites_catalog_complete = true;
        }
        self.hydrate_song_favorites(p.tracks.iter());
        if self.sync || matches!(&self.page, Page::Playlist(cur) if cur == id) {
            self.want_art(p.artwork.as_ref(), crate::art::LARGE);
            self.want_arts(
                p.tracks.iter().map(|t| t.artwork.as_ref()),
                crate::art::THUMB,
                16,
            );
        }
    }

    /// The ID of the playlist that Apple marks as Favorite Songs in the library's list.
    fn marked_favorites(&self) -> Option<&str> {
        let mut list = self.lib_playlists.ready()?.iter();
        let marked = list.find(|p| p.is_library && p.is_favorites)?;
        Some(marked.id.as_str())
    }

    /// Whether `playlist` says which songs are favourites: the marked one, and without a mark in
    /// the library's list any with the ID or title.
    fn lists_favorites(&self, playlist: &Playlist) -> bool {
        match self.marked_favorites() {
            Some(id) => playlist.id == id,
            None => playlist.looks_like_favorite_songs(),
        }
    }

    /// Puts right what was taken for Favorite Songs before the library's list had Apple's mark,
    /// as after an update of Lyra: the favourites, if they came from another playlist too, and
    /// an order of Lyra's own. The opened playlist stays as it is until it loads again.
    fn settle_favorites(&mut self) {
        let Some(id) = self.marked_favorites().map(str::to_owned) else {
            return;
        };
        if let Some(Load::Ready(opened)) = self.playlists.get_mut(&id) {
            opened.is_favorites = true;
        }
        // Another playlist had a favourite made here, which says nothing about Apple's.
        let recent = self.clock - FAVORITE_SYNC_SECS;
        for (song, (at, had_by)) in self.favorited_unsure.drain() {
            if at > recent && !had_by.contains(&id) {
                self.favorited_here.entry(song).or_insert(at);
            }
        }
        if self.favorites_from.iter().any(|from| *from != id) {
            // A title-matched fallback is no longer complete; only the marked list may claim that.
            self.favorites.clear();
            self.favorites_from.clear();
            self.favorite_states.clear();
            self.favorites_catalog_complete = false;
            if let Some(Load::Ready(opened)) = self.playlists.get(&id).cloned() {
                self.seed_favorites_from_playlist(&opened);
                self.favorites_catalog_complete = true;
            }
        }
        let recent_favorites: Vec<String> = self
            .favorited_here
            .iter()
            .filter(|(_, at)| **at > recent)
            .map(|(song, _)| song.clone())
            .collect();
        for song in recent_favorites {
            self.favorites.insert(song.clone());
            self.favorite_states
                .insert(song, lyra_core::FavoriteState::Favorite);
        }
        for (song, at) in &self.unfavorited_here {
            if *at > recent {
                self.favorites.remove(song);
                self.favorite_states
                    .insert(song.clone(), lyra_core::FavoriteState::NotFavorite);
            }
        }
        let pending: Vec<(String, lyra_core::FavoriteState)> = self
            .favorite_pending
            .iter()
            .map(|(song, (_, state))| (song.clone(), *state))
            .collect();
        for (song, state) in pending {
            match state {
                lyra_core::FavoriteState::Favorite => {
                    self.favorites.insert(song.clone());
                    self.favorite_states.insert(song, state);
                }
                lyra_core::FavoriteState::NotFavorite => {
                    self.favorites.remove(&song);
                    self.favorite_states.insert(song, state);
                }
                lyra_core::FavoriteState::Unknown => {}
            }
        }
        if self.track_order.remove(&id).is_some() {
            self.save_soon();
        }
        // One that is loading now is new enough.
        let stale = std::mem::take(&mut self.favorites_stale).contains(&id);
        let stale_ready = stale && self.playlists.get(&id).is_some_and(|p| p.ready().is_some());
        if stale_ready && !self.defer_playlist_reload_if_writing(&id) {
            self.playlists.remove(&id);
        }
    }

    /// Apple owns the order of Favorite Songs. Discard any previous locally saved order
    /// only with its mark or ID; a title match alone could be a user-named playlist.
    pub(super) fn apply_saved_playlist_order(&mut self, id: &str, playlist: &mut Playlist) {
        if playlist.is_library
            && (playlist.is_favorites || playlist.id == "p.favorites" || playlist.can_edit)
        {
            if self.track_order.remove(id).is_some() {
                self.save_soon();
            }
        } else if let Some(order) = self.track_order.get(id) {
            playlist.tracks = apply_track_order(std::mem::take(&mut playlist.tracks), order);
        }
    }

    /// Seeds `self.favorites` from the user's Apple-managed Favorite Songs playlist so
    /// favorite indicators and Smart Playlists (`RuleField::Favorite`) reflect synced favorites.
    pub(super) fn seed_favorites_from_playlist(&mut self, playlist: &Playlist) -> bool {
        if !self.lists_favorites(playlist) {
            return false;
        }
        self.favorites_from.insert(playlist.id.clone());
        let mut added = false;
        for tr in &playlist.tracks {
            let id = tr.id.trim();
            if !id.is_empty() {
                added |= self.favorites.insert(id.to_string());
                self.favorite_states
                    .insert(id.to_string(), lyra_core::FavoriteState::Favorite);
            }
            if let Some(cid) = tr.cloud_id.as_deref().map(str::trim)
                && !cid.is_empty()
            {
                added |= self.favorites.insert(cid.to_string());
                self.favorite_states
                    .insert(cid.to_string(), lyra_core::FavoriteState::Favorite);
            }
        }
        added
    }

    /// Locates the user's Favorite Songs library playlist in `self.lib_playlists`, seeds
    /// `self.favorites` from any already-present tracks, and triggers a quiet background
    /// `load_playlist` if it is not already `Load::Ready` or `Load::Loading`.
    pub(super) fn maybe_load_favorite_songs_playlist(&mut self) {
        let found = self
            .lib_playlists
            .ready()
            .and_then(|list| Playlist::find_favorite_songs(list).cloned());
        let Some(fav) = found else {
            return;
        };
        if !fav.tracks.is_empty() {
            self.seed_favorites_from_playlist(&fav);
        }
        if let Some(Load::Ready(loaded)) = self.playlists.get(&fav.id).cloned() {
            self.seed_favorites_from_playlist(&loaded);
            return;
        }
        if self.playlists.get(&fav.id).is_some_and(load_kept) {
            return;
        }
        if !self.offline_mode && self.can_spawn() {
            self.load_playlist(&fav.id);
        }
    }

    /// Seeds `self.favorites` from any already-loaded Favorite Songs playlist, or triggers
    /// loading it via `lib_playlists` when not yet loaded.
    pub(super) fn ensure_favorites_seeded(&mut self) {
        let loaded_favs: Vec<Playlist> = self
            .playlists
            .values()
            .filter_map(Load::ready)
            .filter(|p| self.lists_favorites(p))
            .cloned()
            .collect();
        for fav in &loaded_favs {
            self.seed_favorites_from_playlist(fav);
        }
        if self.lib_playlists.ready().is_some() {
            self.maybe_load_favorite_songs_playlist();
        } else if !load_kept(&self.lib_playlists)
            && !self.offline_mode
            && (self.sync || self.handle.is_some())
        {
            self.load_library_playlists();
        }
    }

    pub fn load_artist(&mut self, id: &str) {
        if !matches!(&self.page, Page::Artist(open) if open == id) {
            self.spawn_cached_load(
                "artist",
                id,
                page_slot!(artists, artists),
                |be, key| be.catalog.artist(key),
                |s, key, artist| s.prepare_artist_page(key, artist, true),
                |_| {},
            );
            return;
        }
        self.load_artist_page(id);
    }

    fn prepare_artist_page(&mut self, key: &str, a: &Artist, reset_top_songs: bool) {
        if reset_top_songs {
            self.popular_artists_fetched.insert(a.id.clone());
            self.popular_artists_fetched
                .remove(&artist_top_songs_marker(key));
        }
        if self.record_popular_tracks(&a.top_songs) {
            self.propagate_popular_to_loaded_albums();
        }
        if let Some(banner) = a.banner.as_ref().filter(|b| !b.url_template.is_empty()) {
            self.want_artist_picture(banner, crate::art::LARGE);
            self.want_art(a.artwork.as_ref(), crate::art::LARGE);
        }
        let arts = a
            .top_songs
            .iter()
            .map(|t| t.artwork.as_ref())
            .chain(
                a.latest_release
                    .as_deref()
                    .into_iter()
                    .chain(&a.albums)
                    .chain(&a.singles)
                    .chain(&a.compilations)
                    .chain(&a.appears_on)
                    .map(|al| al.artwork.as_ref()),
            )
            .chain(a.playlists.iter().map(|pl| pl.artwork.as_ref()))
            .chain(a.music_videos.iter().map(|v| v.artwork.as_ref()))
            .chain(a.similar_artists.iter().map(|x| x.artwork.as_ref()));
        self.want_arts(arts, crate::art::SMALL, ART_PREFETCH_CAP);
        self.hydrate_song_favorites(a.top_songs.iter());
    }

    pub(super) fn leave_artist(&mut self, id: &str) {
        self.popular_artists_fetched
            .remove(&artist_top_songs_marker(id));
        if self.artist_load.take().is_some() && matches!(self.artists.get(id), Some(Load::Loading))
        {
            self.artists.remove(id);
        }
    }

    pub(crate) fn artist_details_pending(&self) -> bool {
        self.artist_load
            .as_ref()
            .is_some_and(|load| load.full_error.is_none())
    }

    pub(crate) fn artist_details_failed(&self, id: &str) -> bool {
        matches!(&self.page, Page::Artist(open) if open == id)
            && self
                .artist_load
                .as_ref()
                .is_some_and(|load| load.full_error.is_some())
    }

    /// Retries only the full artist request, leaving the songs already on screen in place.
    pub fn retry_artist_details(&mut self, id: &str) {
        if !matches!(&self.page, Page::Artist(open) if open == id) {
            return;
        }
        if self
            .artist_load
            .as_ref()
            .is_some_and(|load| load.full_error.is_some())
        {
            self.artist_load = None;
        }
        self.load_artist_page(id);
    }

    fn load_artist_page(&mut self, id: &str) {
        touch_page(
            &mut self.artists,
            &mut self.lrus.artists,
            id,
            &self.page,
            &self.back,
            None,
        );
        if self.artist_load.is_some()
            || matches!(self.artists.get(id), Some(Load::Loading))
            || matches!(self.artists.get(id), Some(Load::Ready(a)) if !a.partial)
        {
            return;
        }
        let has_summary = matches!(self.artists.get(id), Some(Load::Ready(a)) if a.partial);
        if self.offline_mode {
            if !has_summary {
                self.artists.insert(
                    id.into(),
                    Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into()),
                );
            }
            return;
        }
        if !self.can_spawn() {
            return;
        }
        let token = Arc::new(());
        let summary_pending =
            !has_summary && !id.starts_with("r.") && self.be.catalog.splits_artist_summary();
        self.artist_load = Some(ArtistLoad {
            token: token.clone(),
            summary_pending,
            full_error: None,
        });
        if !has_summary {
            self.artists.insert(id.into(), Load::Loading);
        }
        if summary_pending {
            let key = id.to_owned();
            let load = token.clone();
            self.spawn(
                "artist summary",
                move |be| {
                    let res = be.catalog.artist_summary(&key);
                    (key, res)
                },
                move |s, (id, res)| s.finish_artist_summary(&load, id, res),
            );
        }
        let key = id.to_owned();
        self.spawn(
            "artist",
            move |be| {
                let res = be.catalog.artist(&key);
                (key, res)
            },
            move |s, (id, res)| s.finish_artist_full(&token, id, res),
        );
    }

    fn finish_artist_summary(
        &mut self,
        token: &Arc<()>,
        id: String,
        res: lyra_core::Result<Option<Artist>>,
    ) -> bool {
        let Some(state) = self
            .artist_load
            .as_mut()
            .filter(|s| Arc::ptr_eq(&s.token, token))
        else {
            return false;
        };
        state.summary_pending = false;
        let error = state.full_error.clone();
        if let Ok(Some(mut artist)) = res
            && (!artist.top_songs.is_empty() || artist.latest_release.is_some())
        {
            artist.partial = true;
            self.reconcile_artist_favorite(&mut artist);
            self.prepare_artist_page(&id, &artist, true);
            self.artists.insert(id, Load::Ready(artist));
            true
        } else if let Some(error) = error {
            self.artist_load = None;
            self.artists.insert(id, Load::Failed(error));
            true
        } else {
            false
        }
    }

    fn finish_artist_full(
        &mut self,
        token: &Arc<()>,
        id: String,
        res: lyra_core::Result<Artist>,
    ) -> bool {
        let Some(state) = self.artist_load.take() else {
            return false;
        };
        if !Arc::ptr_eq(&state.token, token) {
            self.artist_load = Some(state);
            return false;
        }
        match res {
            Ok(mut full) => {
                let mut had_summary = false;
                if let Some(Load::Ready(existing)) = self.artists.remove(&id) {
                    had_summary = true;
                    if !existing.top_songs.is_empty() {
                        full.latest_release = existing.latest_release;
                    }
                    full.top_songs = merge_artist_songs(existing.top_songs, full.top_songs);
                    full.banner = existing.banner;
                    full.artwork = existing.artwork;
                    if !full.favorite.is_known() {
                        full.favorite = existing.favorite;
                    }
                }
                self.reconcile_artist_favorite(&mut full);
                self.prepare_artist_page(&id, &full, !had_summary);
                self.artists.insert(id, Load::Ready(full));
            }
            Err(err) => {
                self.note_session_error(&err);
                log::warn!("could not load every detail of an artist: {err}");
                let message = err.to_string();
                if state.summary_pending || matches!(self.artists.get(&id), Some(Load::Ready(_))) {
                    self.artist_load = Some(ArtistLoad {
                        full_error: Some(message),
                        ..state
                    });
                } else {
                    self.artists.insert(id, Load::Failed(message));
                }
            }
        }
        true
    }

    /// Toggles the Top Songs section on an artist page between its compact preview and full
    /// expanded list. When expanding a catalog artist, kicks off a deduplicated background fetch
    /// for the artist's full Top Songs catalog and merges any additional tracks into cache.
    pub fn toggle_artist_top_songs(&mut self, artist_id: &str) {
        let expanding = self.expanded_shelf.as_deref() != Some(ARTIST_TOP_SONGS_SHELF);
        self.expanded_shelf = expanding.then(|| ARTIST_TOP_SONGS_SHELF.to_string());
        if !expanding {
            return;
        }
        let aid = artist_id.trim();
        if aid.is_empty() || aid.starts_with("r.") || self.offline_mode {
            return;
        }
        let already_full = self
            .artists
            .get(aid)
            .and_then(Load::ready)
            .is_none_or(|artist| artist.top_songs.len() >= ARTIST_TOP_SONGS_ENOUGH);
        if already_full {
            return;
        }
        let marker = artist_top_songs_marker(aid);
        if self.popular_artists_fetched.contains(&marker) {
            return;
        }
        if !self.sync && self.handle.is_none() {
            return;
        }
        self.popular_artists_fetched.insert(marker.clone());
        let id = aid.to_string();
        let epoch = self.catalog_gen;
        let page_seq = self.page_seq;
        self.spawn(
            "artist top songs",
            {
                let id = id.clone();
                move |be| be.catalog.artist_top_songs(&id)
            },
            move |s, res| {
                s.page_seq == page_seq && s.finish_artist_top_songs(epoch, &id, &marker, res)
            },
        );
    }

    fn finish_artist_top_songs(
        &mut self,
        epoch: u64,
        artist_id: &str,
        marker: &str,
        res: lyra_core::Result<Vec<Track>>,
    ) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        let tracks = match res {
            Ok(tracks) => tracks,
            Err(err) => {
                self.popular_artists_fetched.remove(marker);
                self.note_session_error(&err);
                log::warn!("artist top songs unavailable for {artist_id}: {err}");
                return false;
            }
        };
        if tracks.is_empty() {
            return false;
        }
        let Some(Load::Ready(artist)) = self.artists.get_mut(artist_id) else {
            return false;
        };
        let mut existing: HashSet<String> = artist
            .top_songs
            .iter()
            .filter(|t| !t.id.trim().is_empty())
            .map(|t| t.id.trim().to_string())
            .collect();
        let mut added = Vec::new();
        for mut track in tracks {
            let tid = track.id.trim();
            if tid.is_empty() || !existing.insert(tid.to_string()) {
                continue;
            }
            if track
                .artist_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            {
                track.artist_id = Some(artist_id.to_string());
            }
            if track.source.is_none() {
                track.source = Some(lyra_core::PlaySource::Artist);
            }
            track.popular = true;
            added.push(track);
        }
        if added.is_empty() {
            return false;
        }
        artist.top_songs.extend(added.iter().cloned());
        if self.record_popular_tracks(&added) {
            self.propagate_popular_to_loaded_albums();
        }
        if self.sync || matches!(&self.page, Page::Artist(cur) if cur == artist_id) {
            self.want_arts(
                added.iter().map(|t| t.artwork.as_ref()),
                crate::art::THUMB,
                ART_PREFETCH_CAP,
            );
        }
        true
    }

    fn store_startup<T>(
        &mut self,
        result: lyra_core::Result<T>,
        slot: impl FnOnce(&mut Self) -> &mut Load<T>,
    ) {
        let ok = result.is_ok();
        let next = self.catalog_load(result);
        let target = slot(self);
        if ok || target.ready().is_none() {
            *target = next;
        }
    }

    fn spawn_startup_load<T: serde::Serialize + Send + 'static>(
        &mut self,
        (name, snapshot, check_lib_epoch): (&'static str, &'static str, bool),
        slot: fn(&mut Self) -> &mut Load<T>,
        fetch: fn(&crate::backend::Backend) -> lyra_core::Result<T>,
        on_ready: fn(&mut Self, &T),
        after: fn(&mut Self),
    ) {
        if self.offline_mode {
            let target = slot(self);
            if target.ready().is_none() {
                *target = Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into());
            }
            return;
        }
        let force = self.startup.force_refresh;
        if !startup::begin(slot(self), force) {
            return;
        }
        let ticket = self.startup.ticket(snapshot);
        let (catalog_epoch, library_epoch) = (self.catalog_gen, self.library_epoch);
        self.startup_load_seq = self.startup_load_seq.wrapping_add(1);
        let request = self.startup_load_seq;
        self.startup_loads.insert(name, request);
        self.spawn(
            name,
            move |be| startup::remember(ticket, fetch(be)),
            move |s, r| {
                if catalog_epoch != s.catalog_gen
                    || (check_lib_epoch && library_epoch != s.library_epoch)
                    || s.startup_loads.get(name) != Some(&request)
                {
                    return false;
                }
                s.startup_loads.remove(name);
                if let Ok(v) = &r {
                    on_ready(s, v);
                }
                s.store_startup(r, slot);
                after(s);
                true
            },
        );
    }

    pub fn load_library_albums(&mut self) {
        self.spawn_startup_load(
            ("library albums", "albums", true),
            |s| &mut s.lib_albums,
            |be| be.catalog.library_albums(),
            |s, list| {
                if s.on_library_tab(LibTab::Albums) {
                    s.want_arts(
                        list.iter().map(|a| a.artwork.as_ref()),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |s| {
                s.backfill_song_dates_from_albums();
                s.backfill_song_traits_from_albums();
                s.lib_view_cache.get_mut().clear();
            },
        );
    }

    pub fn load_library_songs(&mut self) {
        self.spawn_startup_load(
            ("library songs", "songs", true),
            |s| &mut s.lib_songs,
            |be| be.catalog.library_songs(0),
            |s, songs| {
                s.hydrate_song_favorites(songs.iter());
                if s.on_library_tab(LibTab::Songs) {
                    s.want_arts(
                        songs.iter().map(|t| t.artwork.as_ref()),
                        crate::art::THUMB,
                        20,
                    );
                }
            },
            |s| {
                s.apply_hidden_library_duplicates();
                s.backfill_song_dates_from_albums();
                s.backfill_song_traits_from_albums();
                s.lib_view_cache.get_mut().clear();
            },
        );
    }

    /// Fills missing `Track::date_added` values on loaded library songs from loaded library
    /// albums (which carry `dateAdded` on Apple's API). Ensures Date Added sorting works even
    /// on cached pre-fix `songs.json` snapshots or fallback responses without album relations.
    pub(super) fn backfill_song_dates_from_albums(&mut self) {
        let (Load::Ready(songs), Load::Ready(albums)) = (&mut self.lib_songs, &self.lib_albums)
        else {
            return;
        };
        if !songs
            .iter()
            .any(|t| t.date_added.as_deref().is_none_or(|d| d.trim().is_empty()))
        {
            return;
        }
        let mut by_id: HashMap<&str, &str> = HashMap::new();
        let mut by_title_artist: HashMap<(String, String), &str> = HashMap::new();
        let mut by_title_unique: HashMap<String, Option<&str>> = HashMap::new();
        for album in albums {
            let Some(date) = album
                .date_added
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            else {
                continue;
            };
            let id = album.id.trim();
            if !id.is_empty() {
                by_id.entry(id).or_insert(date);
            }
            let title = crate::sort::music_fold(album.title.trim());
            if !title.is_empty() {
                let artist = crate::sort::music_fold(album.artist.trim());
                if !artist.is_empty() {
                    by_title_artist
                        .entry((title.clone(), artist))
                        .and_modify(|cur| {
                            if date > *cur {
                                *cur = date;
                            }
                        })
                        .or_insert(date);
                }
                by_title_unique
                    .entry(title)
                    .and_modify(|slot| {
                        if *slot != Some(date) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(date));
            }
        }
        if by_id.is_empty() && by_title_artist.is_empty() && by_title_unique.is_empty() {
            return;
        }
        let mut changed = false;
        for track in songs.iter_mut() {
            if track
                .date_added
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty())
            {
                continue;
            }
            let found = track
                .album_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .and_then(|id| by_id.get(id).copied())
                .or_else(|| {
                    let title = crate::sort::music_fold(track.album.trim());
                    if title.is_empty() {
                        return None;
                    }
                    let artist = crate::sort::music_fold(track.artist.trim());
                    if !artist.is_empty()
                        && let Some(&date) = by_title_artist.get(&(title.clone(), artist))
                    {
                        return Some(date);
                    }
                    by_title_unique.get(&title).copied().flatten()
                });
            if let Some(date) = found {
                track.date_added = Some(date.to_string());
                changed = true;
            }
        }
        if changed {
            self.lib_view_cache.get_mut().clear();
        }
    }

    /// Fills missing `Track::traits` on loaded library songs from matching loaded library
    /// albums so pre-fix cached `songs.json` startup snapshots inherit Lossless / Hi-Res /
    /// Dolby Atmos traits until the fresh API response arrives.
    pub(super) fn backfill_song_traits_from_albums(&mut self) {
        let (Load::Ready(songs), Load::Ready(albums)) = (&mut self.lib_songs, &self.lib_albums)
        else {
            return;
        };
        if !songs.iter().any(|t| !has_audio_traits(t.traits)) {
            return;
        }
        let mut by_id: HashMap<&str, lyra_core::AudioTraits> = HashMap::new();
        let mut by_title_artist: HashMap<(String, String), lyra_core::AudioTraits> = HashMap::new();
        let mut by_title_unique: HashMap<String, Option<lyra_core::AudioTraits>> = HashMap::new();
        for album in albums {
            if !has_audio_traits(album.traits) {
                continue;
            }
            let id = album.id.trim();
            if !id.is_empty() {
                by_id
                    .entry(id)
                    .and_modify(|cur| *cur = merge_audio_traits(*cur, album.traits))
                    .or_insert(album.traits);
            }
            let title = crate::sort::music_fold(album.title.trim());
            if !title.is_empty() {
                let artist = crate::sort::music_fold(album.artist.trim());
                if !artist.is_empty() {
                    by_title_artist
                        .entry((title.clone(), artist))
                        .and_modify(|cur| *cur = merge_audio_traits(*cur, album.traits))
                        .or_insert(album.traits);
                }
                by_title_unique
                    .entry(title)
                    .and_modify(|slot| {
                        if *slot != Some(album.traits) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(album.traits));
            }
        }
        if by_id.is_empty() && by_title_artist.is_empty() && by_title_unique.is_empty() {
            return;
        }
        let mut changed = false;
        for track in songs.iter_mut() {
            if has_audio_traits(track.traits) {
                continue;
            }
            let found = track
                .album_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .and_then(|id| by_id.get(id).copied())
                .or_else(|| {
                    let title = crate::sort::music_fold(track.album.trim());
                    if title.is_empty() {
                        return None;
                    }
                    let artist = crate::sort::music_fold(track.artist.trim());
                    if !artist.is_empty()
                        && let Some(&traits) = by_title_artist.get(&(title.clone(), artist))
                    {
                        return Some(traits);
                    }
                    by_title_unique.get(&title).copied().flatten()
                });
            if let Some(traits) = found {
                track.traits = traits;
                changed = true;
            }
        }
        if changed {
            self.lib_view_cache.get_mut().clear();
        }
    }

    pub fn load_library_playlists(&mut self) {
        if self.lib_playlists.ready().is_some() {
            self.maybe_load_favorite_songs_playlist();
        }
        self.spawn_startup_load(
            ("library playlists", "playlists", true),
            |s| &mut s.lib_playlists,
            |be| be.catalog.library_playlists(),
            |s, list| {
                if s.on_library_tab(LibTab::Playlists) {
                    s.want_arts(
                        list.iter().map(|pl| pl.artwork.as_ref()),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |s| {
                s.reconcile_library_playlists();
                s.settle_favorites();
                s.maybe_load_favorite_songs_playlist();
            },
        );
        self.hydrate_library_pins();
        self.hydrate_playlist_folders();
    }

    pub fn load_recent(&mut self) {
        self.spawn_startup_load(
            ("recently added", "recent", true),
            |s| &mut s.recent,
            |be| be.catalog.recently_added(),
            |s, list| {
                if s.on_library_tab(LibTab::Recent) {
                    s.want_arts(
                        list.iter().map(Item::artwork),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |_| {},
        );
    }

    pub fn load_library_artists(&mut self) {
        self.spawn_startup_load(
            ("library artists", "artists", true),
            |s| &mut s.lib_artists,
            |be| be.catalog.library_artists(),
            |s, list| {
                if s.on_library_tab(LibTab::Artists) {
                    s.want_arts(
                        list.iter().map(|a| a.artwork.as_ref()),
                        crate::art::THUMB,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |s| {
                s.lib_view_cache.get_mut().clear();
                s.open_first_library_artist();
            },
        );
    }

    fn open_first_library_artist(&mut self) {
        let sort = &self.library_sort;
        let first = self.library_artist_id.is_none().then(|| {
            let list = self.lib_artists.ready()?;
            crate::sort::first_artist_id(list, sort.artists, sort.artists_desc).map(str::to_string)
        });
        if let Some(Some(id)) = first {
            self.select_library_artist(&id);
        }
    }

    pub fn select_library_artist(&mut self, id: &str) {
        if self.library_artist_id.as_deref() != Some(id) {
            self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        }
        self.library_artist_id = Some(id.to_string());
        self.load_library_artist(id);
    }

    /// Selects a library artist from user interaction and reveals their detail view on narrow
    /// (`< 720 px`) stacked layouts.
    pub fn open_library_artist(&mut self, id: &str) {
        self.lib_artist_detail_open = true;
        self.select_library_artist(id);
    }

    pub fn load_library_artist(&mut self, id: &str) {
        self.spawn_cached_load(
            "library artist",
            id,
            |s| {
                (
                    &mut s.lib_artist_detail,
                    &mut s.lrus.lib_artists,
                    &s.page,
                    &s.back,
                    s.library_artist_id.as_deref(),
                )
            },
            |be, k| be.catalog.library_artist(k),
            |s, _, artist| {
                s.hydrate_song_favorites(artist.top_songs.iter());
                if s.sync || s.page == Page::Library(LibTab::Artists) {
                    s.want_art(artist.artwork.as_ref(), crate::art::LARGE);
                    s.want_arts(
                        artist.albums.iter().map(|al| al.artwork.as_ref()),
                        crate::art::SMALL,
                        16,
                    );
                }
            },
            |s| {
                if let Some(id) = s.library_artist_id.clone() {
                    s.hydrate_library_artist_detail_favorite(&id);
                }
            },
        );
    }

    pub fn load_made_for_you(&mut self) {
        if self.offline_mode {
            if self.made_for_you.ready().is_none() {
                self.made_for_you = Load::Failed(crate::i18n::text(OFFLINE_BROWSE_MSG).into());
            }
            return;
        }
        if !startup::begin(&mut self.made_for_you, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("made-for-you");
        let heavy_ticket = self.startup.ticket("heavy-rotation");
        let epoch = self.catalog_gen;
        self.startup_load_seq = self.startup_load_seq.wrapping_add(1);
        let request = self.startup_load_seq;
        // Reuse a settled library list for this account, but not one a refresh or library
        // reload is replacing while the previous Ready value is still visible.
        let loaded_library =
            if self.startup.force_refresh || self.startup_loads.contains_key("library playlists") {
                None
            } else {
                self.lib_playlists.ready().map(|list| {
                    list.iter()
                        .filter(|p| !super::playlist_edit::is_pending_playlist(&p.id))
                        .filter(|p| self.be.catalog.is_personal_mix(p))
                        .cloned()
                        .collect::<Vec<_>>()
                })
            };
        self.startup_loads.insert("made for you", request);
        self.spawn(
            "made for you",
            move |be| {
                std::thread::scope(|scope| {
                    let mixes = scope.spawn(move || {
                        startup::remember(
                            ticket,
                            match loaded_library {
                                Some(library) => be.catalog.made_for_you_with_library(&library),
                                None => be.catalog.made_for_you(),
                            },
                        )
                    });
                    let heavy = startup::remember(heavy_ticket, be.catalog.heavy_rotation()).ok();
                    let mixes = mixes
                        .join()
                        .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
                    (mixes, heavy)
                })
            },
            move |s, (r, heavy)| {
                if epoch != s.catalog_gen || s.startup_loads.get("made for you") != Some(&request) {
                    return false;
                }
                s.startup_loads.remove("made for you");
                let on_page = s.sync || s.page == Page::Library(LibTab::MadeForYou);
                if let Ok(mixes) = &r
                    && on_page
                {
                    s.want_arts(
                        mixes.iter().map(|mix| mix.artwork.as_ref()),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
                if let Some(heavy) = heavy {
                    let heavy_tracks: Vec<Track> = heavy
                        .iter()
                        .filter_map(|it| match it {
                            Item::Track(tr) => Some(tr.clone()),
                            _ => None,
                        })
                        .collect();
                    if !heavy_tracks.is_empty()
                        && s.play_stats
                            .seed_recently_played(&heavy_tracks, crate::recommend::now_unix_secs())
                    {
                        s.persist_play_stats();
                    }
                    if on_page {
                        s.want_arts(heavy.iter().map(Item::artwork), crate::art::SMALL, 16);
                    }
                    s.heavy_rotation = heavy;
                }
                s.store_startup(r, |s| &mut s.made_for_you);
                true
            },
        );
    }

    pub fn toggle_sort_menu(&mut self, tab: LibTab) {
        self.sort_menu = (self.sort_menu != Some(tab)).then_some(tab);
    }

    fn set_sort<T: Copy + Eq>(
        &mut self,
        pick: fn(&mut crate::sort::LibrarySort) -> (&mut T, &mut bool),
        next: T,
        default_desc: bool,
    ) {
        let (cur, desc) = pick(&mut self.library_sort);
        if *cur == next {
            *desc = !*desc;
        } else {
            *cur = next;
            *desc = default_desc;
        }
        self.sort_menu = None;
        self.save_soon();
    }

    pub fn set_album_sort(&mut self, sort: AlbumSort) {
        self.set_sort(
            |s| (&mut s.albums, &mut s.albums_desc),
            sort,
            sort.starts_descending(),
        );
    }

    pub fn set_song_sort(&mut self, sort: SongSort) {
        if sort == SongSort::DateAdded {
            self.backfill_song_dates_from_albums();
        }
        self.set_sort(
            |s| (&mut s.songs, &mut s.songs_desc),
            sort,
            sort.starts_descending(),
        );
    }

    pub fn set_artist_sort(&mut self, sort: ArtistSort) {
        self.set_sort(|s| (&mut s.artists, &mut s.artists_desc), sort, false);
    }

    pub fn load_lyrics(&mut self, track_id: &str) {
        if self.lyrics.get(track_id).is_some_and(load_kept) {
            self.touch_lyrics(track_id);
            return;
        }
        if self.offline_mode {
            return;
        }
        self.store_lyrics(track_id.into(), Load::Loading);
        let key = track_id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "lyrics",
            move |be| (key.clone(), be.catalog.lyrics(&key)),
            move |s, (id, r)| {
                if epoch != s.catalog_gen {
                    return false;
                }
                let load = match r {
                    // Asking again would not help, unlike after a failed request.
                    Err(lyra_core::Error::NotFound) => Load::Ready(Lyrics::default()),
                    r => s.catalog_load(r),
                };
                s.store_lyrics(id, load);
                true
            },
        );
    }

    /// Asks again for the lyrics of the current song if the last request failed.
    pub fn retry_lyrics(&mut self) {
        if let Some(id) = self.now.as_ref().map(|t| t.id.clone())
            && matches!(self.lyrics.get(&id), Some(Load::Failed(_)))
        {
            if self.offline_mode {
                self.show_info_toast(tr!("lyrics.offline"));
            }
            self.load_lyrics(&id);
        }
    }

    fn store_lyrics(&mut self, id: String, load: Load<Lyrics>) {
        self.lyrics.insert(id.clone(), load);
        self.lyrics_prep.set(true);
        self.touch_lyrics(&id);
    }

    fn touch_lyrics(&mut self, id: &str) {
        let playing = self.now.as_ref().map(|t| t.id.as_str());
        touch_lru(
            &mut self.lyrics,
            &mut self.lyric_order,
            LYRIC_CAP,
            id,
            |k| playing == Some(k),
        );
    }

    // ── Artwork ─────────────────────────────────────────────────────────────

    /// Drops queued background (`SMALL`) artwork fetches that no longer belong to persistent UI
    /// chrome (Now Playing, visible sidebar playlists, or open Queue panel) when navigating away,
    /// releasing their `Loading` slots so revisiting the page can load them again.
    pub(super) fn cancel_stale_art(&mut self) {
        if self.art_loader.queued_normal_count() == 0 {
            return;
        }
        let mut keep: HashSet<String> = HashSet::new();
        if let Some(tpl) = self
            .now
            .as_ref()
            .and_then(|t| t.artwork.as_ref())
            .map(|a| &a.url_template)
            .filter(|t| !t.is_empty())
        {
            keep.insert(tpl.clone());
        }
        if self.sidebar_open && self.lib_playlists.ready().is_some() {
            for pl in self.ordered_playlists().into_iter().take(32) {
                if let Some(art) = pl.artwork.as_ref()
                    && !art.url_template.is_empty()
                {
                    keep.insert(art.url_template.clone());
                }
            }
        }
        if self.panel == super::Panel::Queue {
            for tr in self.queue.upcoming_refs(24) {
                if let Some(art) = tr.artwork.as_ref()
                    && !art.url_template.is_empty()
                {
                    keep.insert(art.url_template.clone());
                }
            }
        }
        let cancelled = self
            .art_loader
            .cancel_normal_except(|tpl| keep.contains(tpl));
        for (tpl, px) in cancelled {
            self.art.cancel(&tpl, px);
        }
    }

    /// Drops every queued artwork request (e.g. on account switch) and releases their `Loading`
    /// slots in [`crate::art::ArtCache`].
    pub(super) fn cancel_all_queued_art(&mut self) {
        for (tpl, px) in self.art_loader.cancel_all_queued() {
            self.art.cancel(&tpl, px);
        }
    }

    pub(super) fn want_arts<'a>(
        &mut self,
        arts: impl IntoIterator<Item = Option<&'a lyra_core::Artwork>>,
        px: u32,
        cap: usize,
    ) {
        if cap == 0 {
            return;
        }
        let mut seen = HashSet::new();
        let mut batch = Vec::with_capacity(cap.min(32));
        for art in arts.into_iter().flatten() {
            if batch.len() >= cap {
                break;
            }
            if !art.url_template.is_empty() && seen.insert(art.url_template.as_str()) {
                batch.push(art.clone());
            }
        }
        if self.sync {
            for art in batch {
                self.want_art(Some(&art), px);
            }
        } else {
            // Push in reverse so the LIFO worker queue pops the first visible cards/rows first
            // while later scroll bursts still jump ahead of offscreen items.
            for art in batch.into_iter().rev() {
                self.want_art(Some(&art), px);
            }
        }
    }

    /// Accepts an asynchronous artwork completion. Account avatars are only accepted while
    /// their account generation is still current, so a late worker cannot restore logged-out
    /// profile state.
    pub(super) fn push_art_completion(
        &mut self,
        template: String,
        side: u32,
        decoded: Option<crate::art::Decoded>,
    ) -> bool {
        if crate::art::is_account_avatar_key(&template)
            && !self.account_avatar_keys.contains(&template)
        {
            return false;
        }
        self.art_queue.push(template, side, decoded)
    }

    /// Takes in the covers that finished loading. True when any of them changes the view.
    pub fn drain_art(&mut self) -> bool {
        let items: Vec<_> = self
            .art_queue
            .drain()
            .into_iter()
            .filter(|(template, _, _)| {
                !crate::art::is_account_avatar_key(template)
                    || self.account_avatar_keys.contains(template)
            })
            .collect();
        self.art.finish_batch(items) > 0
    }

    pub fn want_art(&mut self, art: Option<&lyra_core::Artwork>, px: u32) {
        let Some(art) = art.filter(|a| !a.url_template.is_empty()) else {
            return;
        };
        self.request_image(&art.url_template, px, || art.url(px));
    }

    pub fn want_artist_picture(&mut self, art: &lyra_core::Artwork, px: u32) {
        let (w, h) = crate::art::artist_size(art, px);
        self.request_image(&crate::art::artist_key(art), px, || art.url_for_size(w, h));
    }

    pub(super) fn request_image(&mut self, key: &str, px: u32, url: impl FnOnce() -> String) {
        if (!self.sync && self.handle.is_none()) || !self.art.claim(key, px) {
            return;
        }
        let template = key.to_string();
        let url = url();
        let offline = self.offline_mode;
        let check_downloads = !self.be.mock
            && (offline
                || !matches!(&self.downloads.collections, Load::Ready(items) if items.is_empty()));
        if self.sync {
            let decoded =
                crate::art::fetch(&self.be, &template, &url, px, check_downloads, offline);
            self.art.finish(template, px, decoded);
            self.dirty = true;
            return;
        }
        let Some(handle) = self.handle.clone() else {
            self.art.cancel(&template, px);
            return;
        };
        let req = crate::art::ArtRequest {
            template: template.clone(),
            url,
            px,
            check_downloads,
            offline_mode: offline,
        };
        let outcome =
            self.art_loader
                .enqueue(req, Some(self.be.clone()), move |tpl, side, decoded| {
                    // Covers that arrive together are shown together, in one redraw.
                    handle.update_if(move |s, tx| {
                        let first = s.push_art_completion(tpl, side, decoded);
                        if side >= crate::art::LARGE {
                            tx.wake_after(Duration::ZERO);
                        } else if first {
                            tx.wake_after(Duration::from_millis(16));
                        }
                        false
                    });
                });
        for (evicted_tpl, evicted_px) in outcome.evicted {
            self.art.cancel(&evicted_tpl, evicted_px);
        }
        if !outcome.accepted {
            self.art.cancel(&template, px);
        }
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::{Album, Catalog, Credentials, FavoriteState, Lyrics, Shelf, Track};

    use super::*;
    use crate::app::{AccountUi, Saved};
    use crate::backend::Backend;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    fn song(id: &str, dur: u64) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: dur,
            ..Default::default()
        }
    }

    #[test]
    fn adding_to_the_library_keeps_the_lists_on_screen_until_the_new_ones_arrive() {
        let mut app = player();
        app.load_library_songs();
        app.load_library_artists();
        app.defer_spawns = true;
        app.add_album_to_library("album-3");
        app.deferred_spawns.remove(0)(&mut app);
        assert!(app.lib_songs.ready().is_some() && app.lib_artists.ready().is_some());
        // Recently added, songs, artists and albums.
        assert_eq!(app.deferred_spawns.len(), 4);
    }

    #[test]
    fn refresh_keeps_a_waiting_play_button_and_searches_again() {
        let mut app = player();
        app.defer_spawns = true;
        app.play_album("album-0", crate::queue::Start::Play);
        app.refresh();
        while !app.deferred_spawns.is_empty() {
            app.deferred_spawns.remove(0)(&mut app);
        }
        assert!(app.now.is_some());

        let mut app = player();
        app.go(Page::Search);
        app.query = rune::TextEdit::new("Neon");
        app.search_now(true);
        assert!(app.results.ready().is_some());
        app.results = Load::Idle;
        app.refresh();
        assert!(app.results.ready().is_some());
    }

    #[test]
    fn refresh_gets_the_open_page_again() {
        let mut app = player();
        app.go(Page::Album("album-0".into()));
        app.defer_spawns = true;
        app.refresh();
        assert!(matches!(app.albums.get("album-0"), Some(Load::Loading)));
        while !app.deferred_spawns.is_empty() {
            app.deferred_spawns.remove(0)(&mut app);
        }
        assert!(app.albums["album-0"].ready().is_some());
    }

    #[test]
    fn refresh_asks_again_for_lyrics_that_a_song_did_not_have() {
        let mut app = player();
        app.now = Some(song("a", 180_000));
        app.lyrics
            .insert("a".into(), Load::Ready(Lyrics::default()));
        app.refresh();
        assert!(app.current_lyrics().is_some());
    }

    #[test]
    fn a_favorite_apple_refuses_is_taken_back_and_reported() {
        let mut lyra = player();
        let refused = Track {
            id: lyra_core::mock::FAIL_FAVORITE_SONG.into(),
            title: "Song".into(),
            ..Track::default()
        };
        lyra.hydrate_song_favorites(std::iter::once(&refused));
        assert_eq!(lyra.favorite_state(&refused), FavoriteState::NotFavorite);
        lyra.toggle_favorite(&refused);
        assert_eq!(lyra.favorite_state(&refused), FavoriteState::NotFavorite);
        assert!(!lyra.is_favorite(&refused));
        let toast = lyra.toast.take().expect("a failed update says so");
        assert!(toast.text.contains("favourite"), "{}", toast.text);

        let track = Track {
            id: "907242702".into(),
            title: "Song".into(),
            ..Track::default()
        };
        lyra.toggle_favorite(&track);
        assert_eq!(lyra.favorite_state(&track), FavoriteState::Favorite);
        assert!(lyra.toast.is_some());
        lyra.toggle_favorite(&track);
        assert_eq!(lyra.favorite_state(&track), FavoriteState::NotFavorite);
        assert!(lyra.toast.is_some());

        let before = lyra.favorite_state(&Track::default());
        lyra.toggle_favorite(&Track::default());
        assert_eq!(lyra.favorite_state(&Track::default()), before);
        assert!(lyra.favorites.is_empty());
    }

    #[test]
    fn library_song_ids_can_be_favorited_and_unfavorited() {
        let mut app = player();
        let track = Track {
            id: "i.Uploaded".into(),
            title: "Upload".into(),
            ..Track::default()
        };
        assert!(app.can_favorite(&track));
        app.hydrate_song_favorites(std::iter::once(&track));
        assert_eq!(app.favorite_state(&track), FavoriteState::NotFavorite);
        app.toggle_favorite(&track);
        assert!(app.is_favorite(&track));
        assert_eq!(
            app.be
                .catalog
                .song_favorites(&["i.Uploaded".into()])
                .unwrap(),
            [("i.Uploaded".to_string(), FavoriteState::Favorite)]
        );
        app.toggle_favorite(&track);
        assert_eq!(app.favorite_state(&track), FavoriteState::NotFavorite);
    }

    #[test]
    fn add_to_library_reverts_when_the_call_fails() {
        let mut lyra = player();
        lyra.add_album_to_library("fail-library");
        assert!(
            !lyra.album_id_in_library("fail-library"),
            "a failed library add must clear the optimistic mark"
        );
        let toast = lyra.toast.take().expect("a failed add says so");
        assert!(toast.text.starts_with("Could not add to your library"));
        assert!(lyra.recent.is_idle(), "a failed add must not refresh");
        lyra.add_track_to_library(&Track::default());
        assert!(lyra.library_added.is_empty());

        let video = Track {
            id: "fail-library".into(),
            is_music_video: true,
            ..Track::default()
        };
        lyra.add_track_to_library(&video);
        assert!(!lyra.track_in_library(&video));
    }

    #[test]
    fn add_to_library_requires_a_settled_signed_in_session_except_in_mock() {
        let mut lyra = player();
        lyra.defer_spawns = true;
        lyra.be.mock = false;
        lyra.settings.account = AccountUi::SignedOut;
        lyra.settings.creds = Credentials::default();
        let track = Track {
            id: "9001".into(),
            title: "Clip".into(),
            ..Track::default()
        };
        lyra.add_track_to_library(&track);
        lyra.add_album_to_library("album-3");
        lyra.add_playlist_to_library("pl-new");
        assert!(!lyra.track_in_library(&track));
        assert!(!lyra.album_id_in_library("album-3"));
        assert!(!lyra.playlist_id_in_library("pl-new"));
        assert!(lyra.library_added.is_empty());
        assert!(
            lyra.deferred_spawns.is_empty(),
            "a signed-out session must not send a library write"
        );

        // Old credentials while relinking are not a settled session either.
        lyra.settings.creds = Credentials {
            developer_token: "dev".into(),
            media_user_token: "old".into(),
            storefront: "us".into(),
        };
        lyra.settings.account = AccountUi::Linking;
        lyra.add_track_to_library(&track);
        lyra.add_album_to_library("album-3");
        lyra.add_playlist_to_library("pl-new");
        assert!(!lyra.track_in_library(&track));
        assert!(!lyra.album_id_in_library("album-3"));
        assert!(!lyra.playlist_id_in_library("pl-new"));
        assert!(lyra.library_added.is_empty());
        assert!(
            lyra.deferred_spawns.is_empty(),
            "a relink must not send a library write"
        );

        // Mock catalogs keep working without credentials for demos and tests.
        lyra.be.mock = true;
        lyra.settings.account = AccountUi::SignedOut;
        lyra.settings.creds = Credentials::default();
        lyra.defer_spawns = false;
        lyra.add_track_to_library(&track);
        assert!(lyra.track_in_library(&track));
        assert!(lyra.recent.ready().is_some());
    }

    #[test]
    fn add_to_library_sticks_and_refreshes_the_matching_lists() {
        let mut lyra = player();
        lyra.load_album("album-3");
        lyra.add_album_to_library("album-3");
        assert!(lyra.album_id_in_library("album-3"));
        let tracks = lyra
            .albums
            .get("album-3")
            .and_then(Load::ready)
            .unwrap()
            .tracks
            .clone();
        assert!(tracks.iter().all(|track| lyra.track_in_library(track)));
        assert_eq!(lyra.recent.ready().unwrap()[0].id(), "album-3");
        assert!(
            lyra.lib_albums
                .ready()
                .unwrap()
                .iter()
                .any(|album| album.id == "album-3" && album.in_library)
        );
        assert!(lyra.lib_songs.ready().is_some());

        let video = Track {
            id: "9002".into(),
            title: "Clip".into(),
            is_music_video: true,
            ..Track::default()
        };
        lyra.add_track_to_library(&video);
        assert!(lyra.track_in_library(&video));
        assert!(
            lyra.recent
                .ready()
                .unwrap()
                .iter()
                .any(|item| item.id() == "9002")
        );

        lyra.add_playlist_to_library("pl-new");
        assert!(lyra.playlist_id_in_library("pl-new"));
        assert!(
            lyra.lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|playlist| playlist.id == "pl-new" && playlist.in_library)
        );
        lyra.show_toast("Link copied");
        assert_eq!(
            lyra.toast.as_ref().map(|toast| toast.text.as_str()),
            Some("Link copied")
        );
    }

    #[test]
    fn library_artists_select_the_first_name_and_made_for_you_lists_mixes() {
        let mut lyra = player();
        lyra.load_library_artists();
        assert_eq!(lyra.library_artist_id.as_deref(), Some("artist-1"));
        let detail = lyra
            .lib_artist_detail
            .get("artist-1")
            .and_then(Load::ready)
            .expect("artist");
        assert!(!detail.albums.is_empty());
        assert!(!detail.top_songs.is_empty());
        assert_eq!(detail.name, "Aurelie Vance");
        lyra.load_made_for_you();
        // Heavy Rotation loads with the mixes and lives on this page, not Home.
        assert_eq!(lyra.heavy_rotation.len(), 6);
        let titles: Vec<_> = lyra
            .made_for_you
            .ready()
            .unwrap()
            .iter()
            .map(|mix| mix.title.as_str())
            .collect();
        assert_eq!(
            titles,
            [
                "Favourites Mix",
                "New Music Mix",
                "Chill Mix",
                "Get Up! Mix",
                "Replay",
            ]
        );
    }

    #[test]
    fn library_recent_loads_recently_added() {
        let mut lyra = player();
        lyra.load_recent();
        let shown: Vec<_> = lyra
            .recent
            .ready()
            .unwrap()
            .iter()
            .map(|item| item.id().to_string())
            .collect();
        let added: Vec<_> = lyra_core::mock::MockCatalog::default()
            .recently_added()
            .unwrap()
            .iter()
            .map(|item| item.id().to_string())
            .collect();
        assert_eq!(shown, added);
        assert_ne!(
            shown,
            lyra_core::mock::MockCatalog::default()
                .recently_played()
                .unwrap()
                .iter()
                .map(|item| item.id().to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_failed_page_loads_again_when_it_is_opened() {
        let mut app = player();
        app.home = Load::Failed("offline".into());
        app.page = Page::Search;
        app.go(Page::Home);
        assert!(
            matches!(app.home, Load::Ready(_)),
            "home stayed failed after coming back"
        );

        app.lib_songs = Load::Failed("offline".into());
        app.go(Page::Library(LibTab::Songs));
        assert!(
            matches!(app.lib_songs, Load::Ready(_)),
            "library songs stayed failed after coming back"
        );

        app.lyrics
            .insert("a".into(), Load::Failed("offline".into()));
        app.load_lyrics("a");
        assert!(
            matches!(app.lyrics.get("a"), Some(Load::Ready(_))),
            "lyrics for a song stayed failed on the next play"
        );
    }

    #[test]
    fn reported_play_refreshes_cached_home_once_and_ignores_an_older_request() {
        let mut app = player();
        #[cfg(feature = "real")]
        assert!(app.history.is_none(), "mock playback must never report");
        app.home = Load::Ready(Vec::new());
        app.load_home();
        let previous = app.home_request;
        assert!(app.home.ready().unwrap().is_empty());
        app.load_home_if_needed(true);
        assert_ne!(app.home_request, previous);
        assert!(!app.finish_home(app.catalog_gen, previous, Ok(Vec::new())));
        assert_eq!(app.home.ready().unwrap()[0].title, "Recently played");
        let refreshed = app.home_request;
        app.load_home();
        assert_eq!(app.home_request, refreshed);
    }

    #[test]
    fn apple_managed_favorites_ignore_stale_custom_order() {
        let mut app = player();
        let mut playlist = Playlist {
            id: "p.06aW3b8".into(),
            title: "喜爱的歌曲".into(),
            is_library: true,
            is_favorites: true,
            tracks: vec![song("3", 1000), song("1", 1000), song("2", 1000)],
            ..Playlist::default()
        };
        app.track_order
            .insert("p.06aW3b8".into(), vec!["1".into(), "2".into(), "3".into()]);
        app.apply_saved_playlist_order("p.06aW3b8", &mut playlist);
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["3", "1", "2"]
        );
        assert!(!app.has_custom_order("p.06aW3b8"));
    }

    #[test]
    fn ordinary_playlist_named_favorite_songs_keeps_saved_custom_order() {
        let mut app = player();
        let mut playlist = Playlist {
            id: "p.mine".into(),
            title: "Favorite Songs".into(),
            is_library: true,
            tracks: vec![song("3", 1000), song("1", 1000), song("2", 1000)],
            ..Playlist::default()
        };
        app.track_order
            .insert("p.mine".into(), vec!["1".into(), "2".into(), "3".into()]);
        app.apply_saved_playlist_order("p.mine", &mut playlist);
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3"]
        );
        assert!(app.has_custom_order("p.mine"));
    }

    /// The mock's Favorite Songs and a playlist of the user's own with the same title, opened
    /// while the library's list was one that an older version saved.
    fn opened_before_the_mark() -> Lyra {
        let mut app = player();
        let mut list = app.be.catalog.library_playlists().unwrap();
        for playlist in &mut list {
            playlist.is_favorites = false;
        }
        app.lib_playlists = Load::Ready(list);
        let mut apples = app.be.catalog.playlist("pl-fav").unwrap();
        (apples.is_favorites, apples.tracks) = (false, vec![song("real", 1000)]);
        let mine = Playlist {
            id: "p.mine".into(),
            tracks: vec![song("false", 1000)],
            ..apples.clone()
        };
        for playlist in [apples, mine] {
            app.seed_favorites_from_playlist(&playlist);
            app.playlists
                .insert(playlist.id.clone(), Load::Ready(playlist));
        }
        assert!(app.favorites.contains("real") && app.favorites.contains("false"));
        app
    }

    #[test]
    fn a_list_with_the_mark_ends_the_favourites_of_another_playlist() {
        let mut app = opened_before_the_mark();
        app.favorites.insert("just-chosen".into());
        app.favorited_here.insert("just-chosen".into(), app.clock);
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        assert_eq!(app.marked_favorites(), Some("pl-fav"));
        let mut favorites: Vec<_> = app.favorites.iter().map(String::as_str).collect();
        favorites.sort_unstable();
        assert_eq!(favorites, ["just-chosen", "real"]);
        assert!(app.playlists["pl-fav"].ready().unwrap().is_favorites);
        // Nor does the other one bring them back.
        app.ensure_favorites_seeded();
        let mine = app.playlists["p.mine"].ready().unwrap().clone();
        assert!(!app.seed_favorites_from_playlist(&mine));
        assert!(!app.favorites.contains("false"));
    }

    #[test]
    fn a_list_with_the_mark_ends_an_order_of_lyras_own() {
        let mut app = opened_before_the_mark();
        app.track_order.insert("pl-fav".into(), vec!["real".into()]);
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        assert!(!app.has_custom_order("pl-fav"));
        let apples = app.playlists["pl-fav"].ready().expect("stays open");
        assert!(apples.is_favorites && apples.tracks[0].id == "real");
        assert!(!app.can_reorder("pl-fav"));
    }

    #[test]
    fn a_list_with_the_mark_leaves_a_playlist_that_is_loading_alone() {
        let mut app = opened_before_the_mark();
        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        let songs = ["b", "a"].map(|id| song(id, 1000));
        app.playlists.clear();
        app.track_order
            .insert("pl-fav".into(), vec!["a".into(), "b".into()]);
        app.defer_spawns = true;
        app.load_playlist("pl-fav");
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        assert_eq!(
            app.deferred_spawns.len(),
            4,
            "playlist, list, pin and folder hydration"
        );
        app.deferred_spawns.remove(1)(&mut app);
        assert_eq!(app.marked_favorites(), Some("pl-fav"));
        assert_eq!(
            app.deferred_spawns.len(),
            3,
            "playlist, pins and folders remain, not asked twice"
        );
        assert!(matches!(app.playlists["pl-fav"], Load::Loading));
        // Then it comes, in the order that Apple has.
        let mut apples = app.be.catalog.playlist("pl-fav").unwrap();
        apples.tracks = songs.into();
        app.apply_saved_playlist_order("pl-fav", &mut apples);
        assert_eq!(apples.tracks[0].id, "b");
    }

    fn deliver(app: &mut Lyra, playlist: Playlist) {
        let (epoch, id) = (app.catalog_gen, playlist.id.clone());
        app.finish_cached(
            epoch,
            id,
            Ok(playlist),
            |s| {
                (
                    &mut s.playlists,
                    &mut s.lrus.playlists,
                    &s.page,
                    &s.back,
                    None,
                )
            },
            Lyra::on_playlist_ready,
        );
    }

    fn list_with_the_mark_arrives(app: &mut Lyra) {
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        assert_eq!(app.marked_favorites(), Some("pl-fav"));
    }

    #[test]
    fn a_favourite_just_made_outlasts_a_playlist_that_only_has_the_title() {
        // Apple's playlist, which doesn't have it yet, comes after the list or before it.
        for before in [false, true] {
            let mut app = opened_before_the_mark();
            app.favorites.insert("just-chosen".into());
            app.favorited_here.insert("just-chosen".into(), app.clock);
            let mut mine = app.playlists["p.mine"].ready().unwrap().clone();
            let apples = app.playlists["pl-fav"].ready().unwrap().clone();
            mine.tracks.push(song("just-chosen", 1000));
            deliver(&mut app, mine);
            assert!(app.favorites.contains("just-chosen") && app.favorited_here.is_empty());
            if before {
                deliver(&mut app, apples.clone());
            }
            list_with_the_mark_arrives(&mut app);
            assert!(app.favorites.contains("just-chosen") && !app.favorites.contains("false"));
            deliver(&mut app, apples.clone());
            assert!(app.favorites.contains("just-chosen"), "for five minutes");
            app.clock += FAVORITE_SYNC_SECS + 1.0;
            deliver(&mut app, apples);
            assert!(!app.favorites.contains("just-chosen"));
        }
    }

    #[test]
    fn a_favourite_that_apples_playlist_had_is_not_kept_for_it() {
        let mut app = opened_before_the_mark();
        app.favorites.insert("just-chosen".into());
        app.favorited_here.insert("just-chosen".into(), app.clock);
        let apples = app.playlists["pl-fav"].ready().unwrap().clone();
        let mut with = apples.clone();
        with.tracks.push(song("just-chosen", 1000));
        deliver(&mut app, with);
        // Taken back on another device before the mark is known.
        deliver(&mut app, apples);
        list_with_the_mark_arrives(&mut app);
        assert!(!app.favorites.contains("just-chosen"));
    }

    #[test]
    fn a_favourite_that_apple_refused_does_not_come_back_with_the_mark() {
        let mut app = opened_before_the_mark();
        let refused = song(lyra_core::mock::FAIL_FAVORITE_SONG, 1000);
        app.defer_spawns = true;
        app.toggle_favorite(&refused);
        let answer = app.deferred_spawns.remove(0);
        let mut mine = app.playlists["p.mine"].ready().unwrap().clone();
        mine.tracks.push(refused.clone());
        deliver(&mut app, mine);
        answer(&mut app);
        assert!(!app.is_favorite(&refused));
        app.defer_spawns = false;
        list_with_the_mark_arrives(&mut app);
        assert!(!app.is_favorite(&refused));
    }

    #[test]
    fn a_refresh_loads_the_playlist_that_the_new_list_marks() {
        let mut app = opened_before_the_mark();
        if let Load::Ready(list) = &mut app.lib_playlists {
            let mine = app.playlists["p.mine"].ready().unwrap().clone();
            list.insert(0, mine);
        }
        app.page = Page::Home;
        app.refresh();
        assert!(!app.playlists.contains_key("p.mine"));
        assert!(app.playlists["pl-fav"].ready().is_some());
        list_with_the_mark_arrives(&mut app);
        let apples = app.playlists["pl-fav"].ready().unwrap();
        assert!(apples.tracks.iter().all(|t| t.id != "real"), "loaded again");

        // One that has come since the refresh is new enough.
        let mut app = opened_before_the_mark();
        app.page = Page::Home;
        app.refresh();
        let mut apples = app.be.catalog.playlist("pl-fav").unwrap();
        apples.tracks = vec![song("new", 1000)];
        deliver(&mut app, apples);
        list_with_the_mark_arrives(&mut app);
        let apples = app.playlists["pl-fav"].ready().unwrap();
        assert_eq!(apples.tracks[0].id, "new");
    }

    #[test]
    fn a_favourite_made_again_has_its_own_five_minutes() {
        let mut app = opened_before_the_mark();
        let mut mine = app.playlists["p.mine"].ready().unwrap().clone();
        let without = mine.clone();
        let chosen = song("just-chosen", 1000);
        mine.tracks.push(chosen.clone());
        app.defer_spawns = true;
        app.toggle_favorite(&chosen);
        let answer = app.deferred_spawns.remove(0);
        answer(&mut app);
        deliver(&mut app, mine.clone());
        deliver(&mut app, without);
        assert!(!app.is_favorite(&chosen));
        app.clock += FAVORITE_SYNC_SECS + 1.0;
        app.toggle_favorite(&chosen);
        let answer = app.deferred_spawns.remove(0);
        answer(&mut app);
        deliver(&mut app, mine);
        app.defer_spawns = false;
        list_with_the_mark_arrives(&mut app);
        assert!(app.is_favorite(&chosen));
    }

    #[test]
    fn a_favourite_taken_back_elsewhere_goes_with_the_next_refresh() {
        let mut app = player();
        app.load_library_playlists();
        app.maybe_load_favorite_songs_playlist();
        app.favorites.insert("taken-back".into());
        app.favorites.insert("just-chosen".into());
        app.favorited_here.insert("just-chosen".into(), app.clock);
        app.refresh();
        app.maybe_load_favorite_songs_playlist();
        assert!(!app.favorites.contains("taken-back"));
        assert!(app.favorites.contains("just-chosen"));
        app.clock += FAVORITE_SYNC_SECS + 1.0;
        app.refresh();
        app.maybe_load_favorite_songs_playlist();
        assert!(app.favorites.is_empty(), "Apple has had time to list it");
    }

    #[test]
    fn an_account_change_drops_stale_catalog_results() {
        let mut app = player();
        app.favorites.insert("song".into());
        app.albums.insert(
            "a".into(),
            Load::Ready(Album {
                id: "a".into(),
                title: "Old".into(),
                ..Album::default()
            }),
        );
        let epoch = app.catalog_gen;
        app.reload_for_account();
        assert!(app.favorites.is_empty());
        assert!(app.albums.is_empty());
        assert_ne!(app.catalog_gen, epoch);
        assert!(!app.finish_home(
            epoch,
            app.home_request,
            Ok(vec![Shelf {
                id: "personal".into(),
                title: "Personal Mix".into(),
                items: vec![],
            }]),
        ));
        assert!(
            app.home
                .ready()
                .is_some_and(|shelves| shelves.iter().all(|shelf| shelf.title != "Personal Mix"))
        );
        assert!(!app.finish_album(
            epoch,
            "a".into(),
            Ok(Album {
                id: "a".into(),
                title: "Old".into(),
                ..Album::default()
            }),
        ));
        assert!(!app.albums.contains_key("a"));
    }

    #[test]
    fn lyrics_cache_drops_the_oldest_song_and_keeps_the_one_playing() {
        let mut app = player();
        app.now = Some(song("0", 1_000));
        for i in 0..LYRIC_CAP + 4 {
            app.store_lyrics(i.to_string(), Load::Ready(Lyrics::default()));
        }
        assert!(app.lyrics.len() <= LYRIC_CAP);
        assert!(
            app.lyrics.contains_key("0"),
            "the playing song's lyrics were evicted"
        );
        assert!(!app.lyrics.contains_key("1"));
    }

    #[test]
    fn page_cache_keeps_the_visible_page_and_the_back_stack() {
        let mut app = player();
        app.page = Page::Album("visible".into());
        app.back.push(Page::Album("back".into()));
        app.albums
            .insert("visible".into(), Load::Ready(Album::default()));
        app.albums
            .insert("back".into(), Load::Ready(Album::default()));
        let touch = |app: &mut Lyra, id: &str| {
            let (map, order, page, back, extra) = Lyra::album_slot(app);
            touch_page(map, order, id, page, back, extra);
        };
        touch(&mut app, "visible");
        touch(&mut app, "back");
        for i in 0..40 {
            let id = format!("old-{i}");
            app.albums.insert(id.clone(), Load::Ready(Album::default()));
            touch(&mut app, &id);
        }
        assert!(app.albums.contains_key("visible"), "visible page evicted");
        assert!(app.albums.contains_key("back"), "back stack evicted");
        assert!(app.albums.len() <= PAGE_CACHE + 2);
        assert!(!app.albums.contains_key("old-0"));
    }

    #[test]
    fn library_adds_mark_unplayed() {
        let mut app = player();
        app.load_album("album-3");
        let track = app
            .albums
            .get("album-3")
            .and_then(Load::ready)
            .unwrap()
            .tracks[0]
            .clone();
        assert!(!app.play_stats.is_unplayed(&track));

        // Adding the album marks its tracks as added in play_stats -> unplayed.
        app.add_album_to_library("album-3");
        assert!(app.play_stats.is_unplayed(&track));

        // Failed add does not record unplayed.
        let fail = Track {
            id: "fail-library".into(),
            title: "Fail".into(),
            artist: "Nobody".into(),
            ..Track::default()
        };
        app.add_track_to_library(&fail);
        assert!(!app.play_stats.is_unplayed(&fail));
    }

    #[test]
    fn album_without_popular_flags_enriches_from_artist_top_songs_and_charts() {
        let mut app = player();
        let mut unflagged = lyra_core::mock::album(0);
        for tr in &mut unflagged.tracks {
            tr.popular = false;
        }
        assert!(app.finish_album(app.catalog_gen, "album-0".into(), Ok(unflagged)));
        let ready = app.albums.get("album-0").and_then(Load::ready).unwrap();
        assert_eq!(
            ready
                .tracks
                .iter()
                .filter(|t| app.is_popular_track(t))
                .count(),
            3,
            "missing popular flags should be enriched from artist top songs"
        );

        // Chart shelves also populate popular_track_ids / popular_track_keys.
        let chart_song = Track {
            id: "chart-hit-99".into(),
            title: "Chart Hit".into(),
            artist: "Chart Artist".into(),
            ..Track::default()
        };
        app.record_popular_shelves(&[Shelf {
            id: "songs-most-played".into(),
            title: "Top Songs".into(),
            items: vec![Item::Track(chart_song.clone())],
        }]);
        assert!(app.is_popular_track(&chart_song));
        let library_edition = Track {
            id: "i.otherCopy".into(),
            title: "Chart Hit (Deluxe Edition)".into(),
            artist: "Chart Artist".into(),
            ..Track::default()
        };
        assert!(app.is_popular_track(&library_edition));
    }

    #[test]
    fn set_song_sort_date_added_backfills_missing_song_dates_from_library_albums() {
        let mut app = player();
        app.lib_albums = Load::Ready(vec![
            Album {
                id: "alb-old".into(),
                title: "First Album".into(),
                artist: "Artist A".into(),
                date_added: Some("2022-01-01T00:00:00Z".into()),
                ..Album::default()
            },
            Album {
                id: "alb-new".into(),
                title: "Latest Album".into(),
                artist: "Artist B".into(),
                date_added: Some("2026-04-01T00:00:00Z".into()),
                ..Album::default()
            },
            Album {
                id: "alb-comp".into(),
                title: "Unique Compilation".into(),
                artist: "Various Artists".into(),
                date_added: Some("2024-06-15T00:00:00Z".into()),
                ..Album::default()
            },
        ]);
        app.lib_songs = Load::Ready(vec![
            Track {
                id: "t-old".into(),
                title: "Alpha".into(),
                artist: "Artist A".into(),
                album: "First Album".into(),
                date_added: None,
                ..Track::default()
            },
            Track {
                id: "t-new".into(),
                title: "Zebra".into(),
                artist: "Artist B".into(),
                album: "Latest Album".into(),
                date_added: None,
                ..Track::default()
            },
            Track {
                id: "t-comp".into(),
                title: "Middle".into(),
                artist: "Guest Artist".into(),
                album: "Unique Compilation".into(),
                date_added: None,
                ..Track::default()
            },
            Track {
                id: "t-keep".into(),
                title: "Keep Date".into(),
                artist: "Artist A".into(),
                album: "First Album".into(),
                date_added: Some("2025-12-25T00:00:00Z".into()),
                ..Track::default()
            },
        ]);

        let gen_before = app.lib_view_cache.borrow().generation();
        app.set_song_sort(SongSort::DateAdded);
        assert_eq!(app.library_sort.songs, SongSort::DateAdded);
        assert!(app.library_sort.songs_desc);
        assert!(app.lib_view_cache.borrow().generation() > gen_before);

        let songs = app.lib_songs.ready().unwrap();
        assert_eq!(songs[0].date_added.as_deref(), Some("2022-01-01T00:00:00Z"));
        assert_eq!(songs[1].date_added.as_deref(), Some("2026-04-01T00:00:00Z"));
        assert_eq!(songs[2].date_added.as_deref(), Some("2024-06-15T00:00:00Z"));
        assert_eq!(
            songs[3].date_added.as_deref(),
            Some("2025-12-25T00:00:00Z"),
            "existing song date_added must not be overwritten"
        );
    }

    #[test]
    fn backfill_song_traits_from_albums_populates_missing_traits_and_preserves_existing() {
        use lyra_core::AudioTraits;

        let mut app = player();
        app.lib_albums = Load::Ready(vec![
            Album {
                id: "alb-hires".into(),
                title: "Random Access Memories".into(),
                artist: "Daft Punk".into(),
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: true,
                    atmos: true,
                    dolby_audio: false,
                },
                ..Album::default()
            },
            Album {
                id: "alb-lossless".into(),
                title: "Unique Soundtrack".into(),
                artist: "Various Artists".into(),
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: false,
                    atmos: false,
                    dolby_audio: false,
                },
                ..Album::default()
            },
        ]);
        app.lib_songs = Load::Ready(vec![
            Track {
                id: "t-by-id".into(),
                title: "Give Life Back to Music".into(),
                artist: "Daft Punk".into(),
                album: "Other Name".into(),
                album_id: Some("alb-hires".into()),
                traits: AudioTraits::default(),
                ..Track::default()
            },
            Track {
                id: "t-by-title-artist".into(),
                title: "Get Lucky".into(),
                artist: "Daft Punk".into(),
                album: "Random Access Memories".into(),
                album_id: None,
                traits: AudioTraits::default(),
                ..Track::default()
            },
            Track {
                id: "t-by-unique-title".into(),
                title: "Theme".into(),
                artist: "Guest Composer".into(),
                album: "Unique Soundtrack".into(),
                album_id: None,
                traits: AudioTraits::default(),
                ..Track::default()
            },
            Track {
                id: "t-keep".into(),
                title: "Already Tagged".into(),
                artist: "Daft Punk".into(),
                album: "Random Access Memories".into(),
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: false,
                    atmos: false,
                    dolby_audio: false,
                },
                ..Track::default()
            },
        ]);

        let gen_before = app.lib_view_cache.borrow().generation();
        app.backfill_song_traits_from_albums();
        assert!(app.lib_view_cache.borrow().generation() > gen_before);

        let songs = app.lib_songs.ready().unwrap();
        assert!(
            songs[0].traits.lossless && songs[0].traits.hi_res_lossless && songs[0].traits.atmos
        );
        assert!(
            songs[1].traits.lossless && songs[1].traits.hi_res_lossless && songs[1].traits.atmos
        );
        assert!(
            songs[2].traits.lossless && !songs[2].traits.hi_res_lossless && !songs[2].traits.atmos
        );
        assert!(
            songs[3].traits.lossless && !songs[3].traits.hi_res_lossless && !songs[3].traits.atmos,
            "existing song traits must not be overwritten"
        );
    }

    #[test]
    fn toggle_artist_top_songs_expands_merges_popular_tracks_dedupes_and_collapses() {
        let mut app = player();
        app.go(Page::Artist("artist-2".into()));
        let initial_len = app
            .artists
            .get("artist-2")
            .and_then(Load::ready)
            .unwrap()
            .top_songs
            .len();
        assert_eq!(initial_len, 9);
        assert_eq!(app.expanded_shelf, None);

        // First toggle expands and merges additional non-duplicate songs from artist_top_songs.
        app.toggle_artist_top_songs("artist-2");
        assert_eq!(app.expanded_shelf.as_deref(), Some(ARTIST_TOP_SONGS_SHELF));
        let expanded_tracks = app
            .artists
            .get("artist-2")
            .and_then(Load::ready)
            .unwrap()
            .top_songs
            .clone();
        assert_eq!(expanded_tracks.len(), 15);
        let unique_ids: HashSet<&str> = expanded_tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(unique_ids.len(), expanded_tracks.len());
        assert!(expanded_tracks.iter().all(|t| app.is_popular_track(t)));
        assert!(
            app.popular_artists_fetched
                .contains(&artist_top_songs_marker("artist-2"))
        );

        // Collapsing resets expanded_shelf without losing the merged top songs.
        app.toggle_artist_top_songs("artist-2");
        assert_eq!(app.expanded_shelf, None);
        assert_eq!(
            app.artists
                .get("artist-2")
                .and_then(Load::ready)
                .unwrap()
                .top_songs
                .len(),
            15
        );

        // Re-expanding does not duplicate songs or spam fetches.
        app.toggle_artist_top_songs("artist-2");
        assert_eq!(app.expanded_shelf.as_deref(), Some(ARTIST_TOP_SONGS_SHELF));
        assert_eq!(
            app.artists
                .get("artist-2")
                .and_then(Load::ready)
                .unwrap()
                .top_songs
                .len(),
            15
        );

        // Failed fetch clears the dedupe marker so a subsequent expand can retry.
        let marker = artist_top_songs_marker("artist-9");
        app.popular_artists_fetched.insert(marker.clone());
        assert!(!app.finish_artist_top_songs(
            app.catalog_gen,
            "artist-9",
            &marker,
            Err(lyra_core::Error::Network("timeout".into())),
        ));
        assert!(!app.popular_artists_fetched.contains(&marker));

        // Navigating away resets expanded_shelf automatically.
        app.go(Page::Home);
        assert_eq!(app.expanded_shelf, None);
    }

    #[test]
    fn a_library_change_restarts_the_lists_still_loading() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.defer_spawns = true;
        app.go(Page::Library(LibTab::Songs));
        assert!(matches!(app.lib_songs, Load::Loading));
        app.go(Page::Home);
        app.refresh_library_lists(LibraryAdd::Playlist);
        app.go(Page::Library(LibTab::Songs));
        while !app.deferred_spawns.is_empty() {
            app.deferred_spawns.remove(0)(&mut app);
        }
        assert!(app.lib_songs.ready().is_some(), "Songs never loaded");
    }

    #[test]
    fn overlapping_library_list_refresh_keeps_the_newest_answer() {
        let mut app = player();
        app.be
            .catalog
            .create_library_playlist("Older list", None, &[])
            .unwrap();
        app.defer_spawns = true;
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        let older = app.deferred_spawns.remove(0);
        app.deferred_spawns.clear();

        app.be
            .catalog
            .create_library_playlist("Newer list", None, &[])
            .unwrap();
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        let newer = app.deferred_spawns.remove(0);
        app.deferred_spawns.clear();

        newer(&mut app);
        older(&mut app);
        let list = app.lib_playlists.ready().expect("playlist list ready");
        assert!(
            list.iter().any(|playlist| playlist.title == "Newer list"),
            "a slower older refresh must not overwrite the newest library list"
        );
    }

    #[test]
    fn library_add_completion_after_account_change_does_not_refresh_lists() {
        let mut app = player();
        app.defer_spawns = true;
        app.add_album_to_library("album-3");
        let completion = app.deferred_spawns.remove(0);
        app.deferred_spawns.clear();
        app.sign_out();
        app.deferred_spawns.clear();
        completion(&mut app);
        assert!(
            app.deferred_spawns.is_empty(),
            "an old account's library add must not refresh the new session's lists"
        );
    }

    #[test]
    fn try_again_loads_the_part_that_failed() {
        let failed = || "offline".to_string();
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        // The saved list of the last run is there before Apple answers.
        app.lib_artists = Load::Ready(app.be.catalog.library_artists().unwrap());
        app.go(Page::Library(LibTab::Artists));
        let id = app.library_artist_id.clone().unwrap();
        app.lib_artist_detail
            .insert(id.clone(), Load::Failed(failed()));
        app.retry_load();
        assert!(app.lib_artist_detail[&id].ready().is_some());

        app.go(Page::Search);
        app.genres = Load::Failed(failed());
        app.retry_load();
        assert!(app.genres.ready().is_some());

        app.go(Page::Browse);
        app.browse = Load::Failed(failed());
        app.go(Page::Browse);
        assert!(app.browse.ready().is_some());
    }

    #[test]
    fn refresh_startup_catalog_resets_in_flight_loading_slots_so_stale_responses_cannot_strand_them()
     {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.defer_spawns = true;
        app.page = Page::Radio;

        // Start loading Radio before startup account restoration bumps `catalog_gen`.
        app.load_radio();
        assert!(matches!(app.radio, Load::Loading));
        assert_eq!(app.deferred_spawns.len(), 1);
        let stale_radio_cb = app.deferred_spawns.remove(0);

        // `refresh_startup_catalog` bumps `catalog_gen`, resets `Loading` slots to `Idle`, and
        // re-triggers `ensure_page(&Page::Radio)`.
        app.refresh_startup_catalog();
        assert!(matches!(app.radio, Load::Loading));

        // Delivering the stale response from the previous epoch must be dropped safely.
        stale_radio_cb(&mut app);
        assert!(matches!(app.radio, Load::Loading));

        // Draining the refreshed spawns loads Radio to `Load::Ready` instead of sticking forever!
        while !app.deferred_spawns.is_empty() {
            let cb = app.deferred_spawns.remove(0);
            cb(&mut app);
        }
        assert!(
            matches!(app.radio, Load::Ready(_)),
            "radio must load after refresh_startup_catalog instead of sticking on Loading"
        );
    }

    #[test]
    fn offline_mode_marks_uncached_pages_failed_instead_of_infinite_loading_skeleton() {
        let mut app = Lyra::new(
            Backend::mock(),
            Saved {
                offline_mode: true,
                ..Saved::default()
            },
        );
        app.sync = true;

        app.load_home();
        app.load_browse();
        app.load_radio();
        app.load_album("album-0");

        assert!(matches!(app.home, Load::Failed(_)));
        assert!(matches!(app.browse, Load::Failed(_)));
        assert!(matches!(app.radio, Load::Failed(_)));
        assert!(matches!(app.albums.get("album-0"), Some(Load::Failed(_))));
    }

    #[test]
    fn a_user_playlist_named_favorite_songs_does_not_leave_complete_favorites_unverified() {
        let mut app = player();
        let mut list = app.be.catalog.library_playlists().unwrap();
        for playlist in &mut list {
            playlist.is_favorites = false;
        }
        app.lib_playlists = Load::Ready(list);
        app.playlists.clear();
        let mut mine = Playlist {
            id: "p.mine".into(),
            title: "Favorite Songs".into(),
            is_library: true,
            tracks: vec![song("mine-only", 1000)],
            ..Default::default()
        };
        app.on_playlist_ready("p.mine", &mut mine);
        assert!(app.favorites.contains("mine-only"));

        let marked = app.be.catalog.library_playlists().unwrap();
        assert!(marked.iter().any(|playlist| playlist.is_favorites));
        app.lib_playlists = Load::Ready(marked);
        app.settle_favorites();

        assert_eq!(
            app.favorite_state(&song("unrelated", 1000)),
            FavoriteState::Unknown,
            "the marked favourites playlist is not loaded, so Apple's state is still unknown"
        );
        assert!(!app.favorites.contains("mine-only"));
    }

    fn app_with_editable_playlist(title: &str, tracks: Vec<Track>) -> (Lyra, String) {
        let mut app = player();
        app.boot();
        let made = app
            .be
            .catalog
            .create_library_playlist(title, None, &tracks)
            .unwrap();
        let id = made.id;
        app.load_library_playlists();
        app.load_playlist(&id);
        app.go(Page::Playlist(id.clone()));
        (app, id)
    }

    fn app_with_unloaded_playlist(title: &str, tracks: Vec<Track>) -> (Lyra, String) {
        let mut app = player();
        app.boot();
        let made = app
            .be
            .catalog
            .create_library_playlist(title, None, &tracks)
            .unwrap();
        let id = made.id;
        app.startup.force_refresh = true;
        app.load_library_playlists();
        app.startup.force_refresh = false;
        app.page = Page::Playlist(id.clone());
        (app, id)
    }

    fn shown_playlist_ids(app: &Lyra, id: &str) -> Vec<String> {
        app.playlists[id]
            .ready()
            .unwrap()
            .tracks
            .iter()
            .map(|track| track.id.clone())
            .collect()
    }

    fn catalog_playlist_ids(app: &Lyra, id: &str) -> Vec<String> {
        app.be
            .catalog
            .playlist(id)
            .unwrap()
            .tracks
            .iter()
            .map(|track| track.id.clone())
            .collect()
    }

    #[test]
    fn refresh_during_rewrite_preserves_token_and_reloads_authoritative_order_after_completion() {
        let (mut app, id) =
            app_with_editable_playlist("Rewrite Refresh", vec![song("a", 0), song("b", 0)]);
        app.defer_spawns = true;
        app.move_playlist_track(&id, 0, 1);
        assert!(app.is_playlist_write_pending(&id));
        assert_eq!(shown_playlist_ids(&app, &id), ["b", "a"]);
        let completion = app.deferred_spawns.remove(0);

        // The rewrite already reached the server; another device changes it while pending.
        app.be
            .catalog
            .add_playlist_tracks(&id, &[song("c", 0)])
            .unwrap();
        assert_eq!(catalog_playlist_ids(&app, &id), ["b", "a", "c"]);

        app.defer_spawns = false;
        app.refresh();
        assert!(
            app.is_playlist_write_pending(&id),
            "refresh must not clear an in-flight write token"
        );
        assert_eq!(
            shown_playlist_ids(&app, &id),
            ["b", "a"],
            "refresh defers the authoritative reload until the write finishes"
        );

        completion(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        assert_eq!(shown_playlist_ids(&app, &id), ["b", "a", "c"]);
    }

    #[test]
    fn refresh_during_failed_rewrite_preserves_recovery_and_reloads_after_completion() {
        let (mut app, id) = app_with_editable_playlist(
            lyra_core::mock::FAIL_PLAYLIST_CONFLICT,
            vec![song("a", 0), song("b", 0), song("c", 0)],
        );
        app.track_order.insert(id.clone(), vec!["c".into()]);
        app.defer_spawns = true;
        app.move_playlist_track(&id, 0, 2);
        assert!(app.is_playlist_write_pending(&id));
        assert_eq!(shown_playlist_ids(&app, &id), ["b", "c", "a"]);
        let completion = app.deferred_spawns.remove(0);

        app.defer_spawns = false;
        app.refresh();
        assert!(app.is_playlist_write_pending(&id));
        assert_eq!(shown_playlist_ids(&app, &id), ["b", "c", "a"]);

        completion(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        assert_eq!(shown_playlist_ids(&app, &id), ["c", "b", "a"]);
        assert_eq!(catalog_playlist_ids(&app, &id), ["c", "b", "a"]);
        assert!(!app.has_custom_order(&id));
        assert!(app.playlists[&id].ready().is_some());
    }

    #[test]
    fn pre_write_playlist_fetch_after_write_completion_does_not_overwrite_added_tracks() {
        let (mut app, id) =
            app_with_unloaded_playlist("Stale Fetch Order", vec![song("a", 0), song("b", 0)]);
        app.defer_spawns = true;
        app.load_playlist(&id);
        assert!(matches!(app.playlists.get(&id), Some(Load::Loading)));
        let pre_write_fetch = app.deferred_spawns.remove(0);

        app.add_tracks_to_playlist(&id, vec![song("c", 0)]);
        assert!(app.is_playlist_write_pending(&id));
        let write_completion = app.deferred_spawns.remove(0);

        app.defer_spawns = false;
        write_completion(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        assert_eq!(catalog_playlist_ids(&app, &id), ["a", "b", "c"]);

        // The fetch started before the write finishes after its token is already gone.
        pre_write_fetch(&mut app);
        assert_eq!(
            shown_playlist_ids(&app, &id),
            ["a", "b", "c"],
            "a pre-write fetch must not restore the old track order"
        );
    }

    #[test]
    fn pre_write_playlist_fetch_after_delete_does_not_resurrect_the_playlist() {
        let (mut app, id) = app_with_unloaded_playlist("Stale Fetch Delete", vec![song("a", 0)]);
        app.defer_spawns = true;
        app.load_playlist(&id);
        let pre_write_fetch = app.deferred_spawns.remove(0);
        assert!(matches!(app.playlists.get(&id), Some(Load::Loading)));

        app.open_delete_playlist(&id);
        assert!(app.delete_playlist_prompt.is_some());
        app.confirm_delete_playlist();
        assert!(app.is_playlist_write_pending(&id));
        let delete_completion = app.deferred_spawns.remove(0);

        app.defer_spawns = false;
        delete_completion(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
        assert!(!app.playlists.contains_key(&id));
        assert!(matches!(
            app.be.catalog.playlist(&id),
            Err(lyra_core::Error::NotFound)
        ));

        let toast_before = app.toast.clone();
        pre_write_fetch(&mut app);
        assert!(
            !app.playlists.contains_key(&id),
            "a pre-write fetch must not resurrect a deleted playlist"
        );
        assert!(matches!(
            app.be.catalog.playlist(&id),
            Err(lyra_core::Error::NotFound)
        ));
        assert_eq!(app.toast, toast_before);
        assert!(!app.playlist_loads.contains_key(&id));
    }

    #[test]
    fn superseded_playlist_fetch_cannot_retire_the_newer_load() {
        let (mut app, id) = app_with_unloaded_playlist("Two Fetches", vec![song("a", 0)]);
        app.defer_spawns = true;
        app.load_playlist(&id);
        let old = app.deferred_spawns.remove(0);
        app.reload_playlist_from_server(&id);
        let latest = app.deferred_spawns.remove(0);
        old(&mut app);
        assert!(app.playlist_loads.contains_key(&id));
        assert!(matches!(app.playlists.get(&id), Some(Load::Loading)));
        latest(&mut app);
        assert!(!app.playlist_loads.contains_key(&id));
        assert_eq!(shown_playlist_ids(&app, &id), ["a"]);
    }

    #[test]
    fn stale_catalog_epoch_playlist_fetch_does_not_defer_pending_write_reload() {
        let (mut app, id) =
            app_with_unloaded_playlist("Stale Epoch Fetch", vec![song("a", 0), song("b", 0)]);
        app.defer_spawns = true;
        app.load_playlist(&id);
        let stale_fetch = app.deferred_spawns.remove(0);

        app.add_tracks_to_playlist(&id, vec![song("c", 0)]);
        let write_completion = app.deferred_spawns.remove(0);
        assert!(app.is_playlist_write_pending(&id));
        app.catalog_gen = app.catalog_gen.wrapping_add(1);

        stale_fetch(&mut app);
        assert!(app.is_playlist_write_pending(&id));
        assert!(
            !app.playlist_write_pending[&id].reload_after,
            "a stale catalog epoch must not mutate deferred reload state"
        );

        app.defer_spawns = false;
        write_completion(&mut app);
        assert!(!app.is_playlist_write_pending(&id));
    }
}
