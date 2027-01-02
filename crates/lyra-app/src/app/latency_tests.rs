//! What may stand between the user and the first results.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lyra_core::{
    Album, AlbumCore, AlbumDetails, Artist, Catalog, Item, LibraryAdd, Lyrics, Playlist, Result,
    SearchResults, SearchSuggestions, Shelf, Track,
};
use rune::TextEdit;

use super::*;
use crate::backend::Backend;

const ARTIST: &str = "artist-2";

/// The sample catalog on a slow network.
#[derive(Default)]
struct SlowCatalog {
    inner: lyra_core::mock::MockCatalog,
    made_for_you_calls: AtomicUsize,
    heavy_rotation_calls: AtomicUsize,
    reused_library_calls: AtomicUsize,
    reused_library_ids: Mutex<Vec<String>>,
    made_for_you_overlap_required: AtomicBool,
    made_for_you_overlap_arrived: Mutex<usize>,
    made_for_you_overlap_ready: Condvar,
    made_for_you_overlap_timed_out: AtomicBool,
    backend_hydrates_library_artist_favorites: AtomicBool,
    library_artist_unknown_favorite: AtomicBool,
    /// Suggestions being asked for. None is answered until `answer`.
    asked: AtomicUsize,
    stall_suggestions: AtomicBool,
    answer: Mutex<bool>,
    answered: Condvar,
    searched: AtomicBool,
    summary_requests: AtomicUsize,
    full_requests: AtomicUsize,
    summary_failures: AtomicUsize,
    full_failures: AtomicUsize,
    empty_summary: AtomicBool,
    album_edition: AtomicUsize,
    album_summary_requests: AtomicUsize,
    album_details_requests: AtomicUsize,
    album_details_failures: AtomicUsize,
    album_details_incomplete: AtomicUsize,
}

impl SlowCatalog {
    fn enter_made_for_you_overlap(&self) {
        if !self.made_for_you_overlap_required.load(Ordering::SeqCst) {
            return;
        }
        let mut arrived = self.made_for_you_overlap_arrived.lock().unwrap();
        *arrived += 1;
        self.made_for_you_overlap_ready.notify_all();
        if *arrived < 2 {
            let (_arrived, wait) = self
                .made_for_you_overlap_ready
                .wait_timeout_while(arrived, Duration::from_secs(2), |n| *n < 2)
                .unwrap();
            if wait.timed_out() {
                self.made_for_you_overlap_timed_out
                    .store(true, Ordering::SeqCst);
            }
        }
    }
}

impl Catalog for SlowCatalog {
    fn search(&self, query: &str) -> Result<SearchResults> {
        self.searched.store(true, Ordering::SeqCst);
        self.inner.search(query)
    }
    fn suggest(&self, query: &str) -> Result<SearchSuggestions> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.stall_suggestions.load(Ordering::SeqCst) {
            let held = self.answer.lock().unwrap();
            drop(self.answered.wait_while(held, |answer| !*answer).unwrap());
        }
        self.inner.suggest(query)
    }
    fn artist(&self, id: &str) -> Result<Artist> {
        self.full_requests.fetch_add(1, Ordering::SeqCst);
        if self
            .full_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(lyra_core::Error::Network("details timeout".into()));
        }
        let mut artist = self.inner.artist(id)?;
        artist.top_songs.reverse();
        let first = artist.top_songs.last_mut().unwrap();
        first.source = Some(lyra_core::PlaySource::Artist);
        first.composer = Some("New credit".into());
        first.duration_ms = 212_000;
        artist.top_songs.push(Track {
            id: "unseen-song".into(),
            title: "Unseen Song".into(),
            ..Track::default()
        });
        Ok(artist)
    }
    fn splits_artist_summary(&self) -> bool {
        true
    }
    fn artist_summary(&self, id: &str) -> Result<Option<Artist>> {
        self.summary_requests.fetch_add(1, Ordering::SeqCst);
        if self
            .summary_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(lyra_core::Error::Network("summary timeout".into()));
        }
        let mut artist = self.inner.artist(id)?;
        if self.library_artist_unknown_favorite.load(Ordering::SeqCst) {
            artist.favorite = lyra_core::FavoriteState::NotFavorite;
        }
        artist.albums.clear();
        artist.singles.clear();
        artist.compilations.clear();
        artist.appears_on.clear();
        artist.playlists.clear();
        artist.music_videos.clear();
        artist.similar_artists.clear();
        artist.bio = None;
        artist.banner = None;
        artist.top_songs[0].source = None;
        artist.top_songs[0].composer = None;
        artist.top_songs[0].duration_ms = 0;
        artist.top_songs.pop();
        if self.empty_summary.load(Ordering::SeqCst) {
            artist.top_songs.clear();
            artist.latest_release = None;
        }
        artist.partial = true;
        Ok(Some(artist))
    }
    fn home(&self) -> Result<Vec<Shelf>> {
        self.inner.home()
    }
    fn suggestions(&self, query: &str) -> Result<Vec<String>> {
        self.inner.suggestions(query)
    }
    fn album(&self, id: &str) -> Result<Album> {
        self.inner.album(id)
    }
    fn splits_album_summary(&self) -> bool {
        true
    }
    fn album_summary(&self, id: &str) -> Result<AlbumCore> {
        self.album_summary_requests.fetch_add(1, Ordering::SeqCst);
        let edition = self.album_edition.load(Ordering::SeqCst);
        let mut alb = self.inner.album(id)?;
        for tr in &mut alb.tracks {
            tr.popular = false;
            if edition > 0 {
                tr.id = format!("e{edition}-{}", tr.id);
                tr.title = format!("Core {edition}");
            }
        }
        alb.tracks.truncate(1);
        if edition > 0 {
            alb.title = format!("Edition {edition}");
        }
        alb.more_by.clear();
        alb.related.clear();
        alb.other_versions.clear();
        Ok(AlbumCore {
            album: alb,
            extra_tracks_next: Some("/next".into()),
            catalog_id: None,
            needs_details: true,
        })
    }
    fn album_details(&self, id: &str, _core: &AlbumCore) -> Result<AlbumDetails> {
        self.album_details_requests.fetch_add(1, Ordering::SeqCst);
        if self
            .album_details_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(lyra_core::Error::Network("details timeout".into()));
        }
        let edition = self.album_edition.load(Ordering::SeqCst);
        let full = self.inner.album(id)?;
        let first = full.tracks[0].clone();
        let mut extra_tracks: Vec<Track> = full.tracks.into_iter().skip(1).collect();
        if edition > 0 {
            for tr in &mut extra_tracks {
                tr.id = format!("e{edition}-{}", tr.id);
                tr.title = format!("Extra {edition}");
            }
            extra_tracks.insert(
                0,
                Track {
                    id: format!("e{edition}-extra"),
                    title: format!("Extra {edition}"),
                    duration_ms: 20_000,
                    ..Track::default()
                },
            );
        }
        Ok(AlbumDetails {
            catalog_album: None,
            extra_tracks,
            more_by: vec![Album {
                id: format!("more-{edition}"),
                title: format!("More Album {edition}"),
                ..Album::default()
            }],
            related: vec![Album {
                id: format!("rel-{edition}"),
                title: format!("Related Album {edition}"),
                ..Album::default()
            }],
            other_versions: vec![Album {
                id: format!("alt-{edition}"),
                title: format!("Deluxe {edition}"),
                ..Album::default()
            }],
            top_songs: vec![first],
            incomplete: self
                .album_details_incomplete
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok(),
        })
    }
    fn playlist(&self, id: &str) -> Result<Playlist> {
        self.inner.playlist(id)
    }
    fn lyrics(&self, id: &str) -> Result<Lyrics> {
        self.inner.lyrics(id)
    }
    fn library_playlists(&self) -> Result<Vec<Playlist>> {
        self.inner.library_playlists()
    }
    fn library_albums(&self) -> Result<Vec<Album>> {
        self.inner.library_albums()
    }
    fn library_songs(&self, offset: usize) -> Result<Vec<Track>> {
        self.inner.library_songs(offset)
    }
    fn recently_played(&self) -> Result<Vec<Item>> {
        self.inner.recently_played()
    }
    fn recently_added(&self) -> Result<Vec<Item>> {
        self.inner.recently_added()
    }
    fn add_to_library(&self, kind: LibraryAdd, id: &str) -> Result<()> {
        self.inner.add_to_library(kind, id)
    }
    fn library_artists(&self) -> Result<Vec<Artist>> {
        self.inner.library_artists()
    }
    fn library_artist(&self, id: &str) -> Result<Artist> {
        if self.library_artist_unknown_favorite.load(Ordering::SeqCst) {
            let mut artist = self.inner.artist(id)?;
            artist.catalog_id = Some(id.to_string());
            artist.favorite = lyra_core::FavoriteState::Unknown;
            return Ok(artist);
        }
        self.inner.library_artist(id)
    }
    fn hydrates_library_artist_favorites(&self) -> bool {
        self.backend_hydrates_library_artist_favorites
            .load(Ordering::SeqCst)
    }
    fn made_for_you(&self) -> Result<Vec<Playlist>> {
        self.made_for_you_calls.fetch_add(1, Ordering::SeqCst);
        self.enter_made_for_you_overlap();
        self.inner.made_for_you()
    }
    fn made_for_you_with_library(&self, library: &[Playlist]) -> Result<Vec<Playlist>> {
        self.made_for_you_calls.fetch_add(1, Ordering::SeqCst);
        self.reused_library_calls.fetch_add(1, Ordering::SeqCst);
        *self.reused_library_ids.lock().unwrap() =
            library.iter().map(|playlist| playlist.id.clone()).collect();
        self.enter_made_for_you_overlap();
        self.inner.made_for_you()
    }
    fn heavy_rotation(&self) -> Result<Vec<Item>> {
        self.heavy_rotation_calls.fetch_add(1, Ordering::SeqCst);
        self.enter_made_for_you_overlap();
        self.inner.heavy_rotation()
    }
    fn delete_library_playlist(&self, id: &str) -> Result<()> {
        self.inner.delete_library_playlist(id)
    }
    fn image(&self, url: &str) -> Result<Vec<u8>> {
        self.inner.image(url)
    }
}

fn slow() -> (Lyra, Arc<SlowCatalog>) {
    let catalog = Arc::new(SlowCatalog::default());
    let mut backend = Backend::mock();
    backend.catalog = catalog.clone();
    (Lyra::new(backend, Saved::default()), catalog)
}

fn wait_for(mut what: impl FnMut() -> bool) -> bool {
    let began = Instant::now();
    while !what() {
        if began.elapsed() > Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

fn type_query(app: &mut Lyra, text: &str) {
    app.query = TextEdit::new(text);
    app.on_query_changed();
}

#[test]
fn made_for_you_overlaps_heavy_rotation_and_reuses_loaded_library_playlists() {
    let (mut app, catalog) = slow();
    catalog
        .made_for_you_overlap_required
        .store(true, Ordering::SeqCst);
    app.defer_spawns = true;
    app.lib_playlists = Load::Ready(catalog.inner.library_playlists().unwrap());
    app.load_made_for_you();
    assert_eq!(app.deferred_spawns.len(), 1);
    app.deferred_spawns.remove(0)(&mut app);
    assert_eq!(catalog.made_for_you_calls.load(Ordering::SeqCst), 1);
    assert_eq!(catalog.reused_library_calls.load(Ordering::SeqCst), 1);
    assert_eq!(catalog.heavy_rotation_calls.load(Ordering::SeqCst), 1);
    assert!(
        !catalog
            .made_for_you_overlap_timed_out
            .load(Ordering::SeqCst),
        "made_for_you and heavy_rotation must overlap"
    );
    assert!(
        catalog
            .reused_library_ids
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == "pl-2"),
        "the already-loaded library playlists should be reused"
    );
    assert!(app.made_for_you.ready().is_some());
    assert_eq!(app.heavy_rotation.len(), 6);
}

#[test]
fn made_for_you_does_not_reuse_a_library_list_while_refreshing() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.lib_playlists = Load::Ready(catalog.inner.library_playlists().unwrap());
    app.startup.force_refresh = true;
    app.load_made_for_you();
    assert_eq!(catalog.reused_library_calls.load(Ordering::SeqCst), 0);
    assert_eq!(catalog.made_for_you_calls.load(Ordering::SeqCst), 1);
    app.deferred_spawns.remove(0)(&mut app);
    assert!(app.made_for_you.ready().is_some());
}

#[test]
fn made_for_you_does_not_reuse_a_library_list_while_it_is_loading() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.lib_playlists = Load::Ready(catalog.inner.library_playlists().unwrap());
    app.startup_loads.insert("library playlists", 1);
    app.load_made_for_you();
    assert_eq!(catalog.reused_library_calls.load(Ordering::SeqCst), 0);
    assert_eq!(catalog.made_for_you_calls.load(Ordering::SeqCst), 1);
    app.deferred_spawns.remove(0)(&mut app);
}

#[test]
fn made_for_you_after_delete_reuses_the_pruned_library_list() {
    let (mut app, catalog) = slow();
    app.sync = true;
    app.load_library_playlists();
    let deleted = app
        .lib_playlists
        .ready()
        .unwrap()
        .iter()
        .find(|playlist| playlist.title == "Chill Mix")
        .expect("editable mix")
        .id
        .clone();
    app.open_delete_playlist(&deleted);
    app.confirm_delete_playlist();
    assert!(
        !app.lib_playlists
            .ready()
            .unwrap()
            .iter()
            .any(|playlist| playlist.id == deleted)
    );
    app.load_made_for_you();
    assert_eq!(catalog.reused_library_calls.load(Ordering::SeqCst), 1);
    assert!(
        !catalog
            .reused_library_ids
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == &deleted),
        "a deleted playlist must not be reused"
    );
}

#[test]
fn made_for_you_after_account_change_reuses_no_previous_library_list() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.lib_playlists = Load::Ready(vec![Playlist {
        id: "p.old".into(),
        title: "Replay 2025".into(),
        is_library: true,
        ..Playlist::default()
    }]);
    app.reload_for_account();
    assert!(
        app.lib_playlists.ready().is_none(),
        "account change must drop the previous account's library list"
    );
    app.load_made_for_you();
    assert_eq!(catalog.reused_library_calls.load(Ordering::SeqCst), 0);
    assert_eq!(catalog.made_for_you_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn library_artist_backend_hydration_does_not_duplicate_app_favorite_retry() {
    let (mut app, catalog) = slow();
    catalog
        .library_artist_unknown_favorite
        .store(true, Ordering::SeqCst);
    catalog
        .backend_hydrates_library_artist_favorites
        .store(true, Ordering::SeqCst);
    app.defer_spawns = true;
    app.library_artist_id = Some("artist-2".into());
    app.load_library_artist("artist-2");
    assert_eq!(app.deferred_spawns.len(), 1);
    app.deferred_spawns.remove(0)(&mut app);
    assert_eq!(
        catalog.summary_requests.load(Ordering::SeqCst),
        0,
        "app must not retry artist_summary after backend favorite hydration"
    );
    assert_eq!(
        app.artist_favorite_state("artist-2"),
        lyra_core::FavoriteState::Unknown
    );

    // Catalogs that do not hydrate the favorite on the detail response still use the
    // app fallback once.
    let (mut app, catalog) = slow();
    catalog
        .library_artist_unknown_favorite
        .store(true, Ordering::SeqCst);
    app.defer_spawns = true;
    app.library_artist_id = Some("artist-2".into());
    app.load_library_artist("artist-2");
    app.deferred_spawns.remove(0)(&mut app);
    assert_eq!(catalog.summary_requests.load(Ordering::SeqCst), 1);
    app.deferred_spawns.remove(0)(&mut app);
    assert_eq!(
        app.artist_favorite_state("artist-2"),
        lyra_core::FavoriteState::NotFavorite
    );
}

#[test]
fn unanswered_suggestions_do_not_hold_up_the_search() {
    let (mut app, catalog) = slow();
    app.page = Page::Search;
    app.suggest = rune::Latest::default();
    struct ReleaseSuggestions(Arc<SlowCatalog>);
    impl Drop for ReleaseSuggestions {
        fn drop(&mut self) {
            *self.0.answer.lock().unwrap() = true;
            self.0.answered.notify_all();
        }
    }
    let _release = ReleaseSuggestions(catalog.clone());
    catalog.stall_suggestions.store(true, Ordering::SeqCst);
    // One suggestion request for each keystroke, filling Rune's four shared slots.
    for typed in 1..=4 {
        type_query(&mut app, &"neon"[..typed]);
        assert!(wait_for(|| catalog.asked.load(Ordering::SeqCst) == typed));
    }
    app.searcher.cancel();
    catalog.searched.store(false, Ordering::SeqCst);
    type_query(&mut app, "neon tides");
    let searched = wait_for(|| catalog.searched.load(Ordering::SeqCst));
    let shown = searched
        && wait_for(|| {
            app.drain_search();
            app.results_for == "neon tides"
        });
    assert!(searched, "the search waited for old suggestions");
    assert!(shown && app.results.ready().is_some());
}

#[test]
fn artist_summary_shows_songs_before_the_rest_arrives_and_keeps_the_view_steady() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.go(Page::Artist(ARTIST.into()));
    assert_eq!(catalog.summary_requests.load(Ordering::SeqCst), 1);
    assert_eq!(catalog.full_requests.load(Ordering::SeqCst), 1);

    app.deferred_spawns.remove(0)(&mut app); // summary arrives first
    let partial = app.artists[ARTIST].ready().expect("summary page shows");
    assert!(partial.partial);
    assert!(!partial.top_songs.is_empty());
    assert!(partial.albums.is_empty());
    let artwork = partial.artwork.clone();
    assert!(partial.banner.is_none());
    let mut songs: Vec<_> = partial.top_songs.iter().map(|t| t.id.clone()).collect();
    let omitted = catalog
        .inner
        .artist(ARTIST)
        .unwrap()
        .top_songs
        .pop()
        .unwrap();
    songs.extend([omitted.id, "unseen-song".into()]);
    app.expanded_shelf = Some("artist-top-songs".into());

    app.deferred_spawns.remove(0)(&mut app); // full details arrive
    let full = app.artists[ARTIST].ready().expect("full page shows");
    assert!(!full.partial);
    assert!(!full.albums.is_empty());
    assert_eq!(
        full.top_songs.iter().map(|t| &t.id).collect::<Vec<_>>(),
        songs.iter().collect::<Vec<_>>(),
    );
    assert_eq!(full.top_songs[0].composer.as_deref(), Some("New credit"));
    assert_eq!(full.top_songs[0].duration_ms, 212_000);
    assert_eq!(
        full.top_songs[0].source,
        Some(lyra_core::PlaySource::Artist)
    );
    assert_eq!(full.artwork, artwork);
    assert!(
        full.banner.is_none(),
        "the full photo changed the hero layout"
    );
    assert_eq!(app.expanded_shelf.as_deref(), Some("artist-top-songs"));
}

#[test]
fn exhausted_artist_details_keep_songs_and_the_next_visit_asks_again() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.home = Load::Ready(Vec::new());
    catalog.full_failures.store(1, Ordering::SeqCst);
    app.go(Page::Artist(ARTIST.into()));
    let summary = app.deferred_spawns.remove(0);
    let details = app.deferred_spawns.remove(0);
    summary(&mut app);
    details(&mut app);
    assert_eq!(catalog.full_requests.load(Ordering::SeqCst), 1);
    assert!(!app.is_current_page_loading());
    assert!(
        matches!(app.artists[ARTIST], Load::Ready(ref a) if a.partial && !a.top_songs.is_empty())
    );
    app.ensure_page(&Page::Artist(ARTIST.into()));
    assert_eq!(catalog.full_requests.load(Ordering::SeqCst), 1);

    app.go(Page::Home);
    app.go_back();
    assert_eq!(catalog.full_requests.load(Ordering::SeqCst), 2);
    assert_eq!(catalog.summary_requests.load(Ordering::SeqCst), 1);
    app.deferred_spawns.pop().unwrap()(&mut app);
    assert!(matches!(app.artists[ARTIST], Load::Ready(ref a) if !a.partial));
}

#[test]
fn a_failed_artist_summary_still_shows_the_full_page_when_it_arrives() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    catalog.summary_failures.store(1, Ordering::SeqCst);
    app.go(Page::Artist(ARTIST.into()));
    app.deferred_spawns.remove(0)(&mut app); // summary failure
    assert!(matches!(app.artists[ARTIST], Load::Loading));
    app.deferred_spawns.remove(0)(&mut app); // full succeeds
    let artist = app.artists[ARTIST].ready().expect("full page shows");
    assert!(!artist.partial);
    assert!(!artist.albums.is_empty());
    assert!(!artist.top_songs.is_empty());
}

#[test]
fn both_failed_artist_answers_show_the_full_error_in_either_order() {
    for full_first in [false, true] {
        let (mut app, catalog) = slow();
        app.defer_spawns = true;
        catalog.summary_failures.store(1, Ordering::SeqCst);
        catalog.full_failures.store(1, Ordering::SeqCst);
        app.go(Page::Artist(ARTIST.into()));
        let summary = app.deferred_spawns.remove(0);
        let details = app.deferred_spawns.remove(0);
        let (first, second) = if full_first {
            (details, summary)
        } else {
            (summary, details)
        };
        first(&mut app);
        assert!(matches!(app.artists[ARTIST], Load::Loading));
        second(&mut app);
        assert!(
            matches!(&app.artists[ARTIST], Load::Failed(err) if err.contains("details timeout"))
        );
    }
}

#[test]
fn old_artist_answers_cannot_replace_the_current_visit_or_catalog() {
    let invalidations: [fn(&mut Lyra); 4] = [
        |app: &mut Lyra| {
            app.go(Page::Home);
            app.go_back();
        },
        Lyra::refresh,
        Lyra::reload_for_account,
        Lyra::refresh_startup_catalog,
    ];
    for invalidate in invalidations {
        let (mut app, _) = slow();
        app.defer_spawns = true;
        app.home = Load::Ready(Vec::new());
        app.go(Page::Artist(ARTIST.into()));
        let summary = app.deferred_spawns.remove(0);
        let details = app.deferred_spawns.remove(0);

        invalidate(&mut app);
        details(&mut app);
        summary(&mut app);

        assert!(matches!(
            app.artists.get(ARTIST),
            None | Some(Load::Loading)
        ));
    }
}

#[test]
fn a_new_storefront_replaces_the_visible_artist_summary() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.go(Page::Artist(ARTIST.into()));
    app.deferred_spawns.remove(0)(&mut app);
    let old_details = app.deferred_spawns.remove(0);
    assert!(app.artists[ARTIST].ready().unwrap().partial);
    app.refresh_startup_catalog();
    old_details(&mut app);
    assert_eq!(catalog.summary_requests.load(Ordering::SeqCst), 2);
    assert!(matches!(app.artists[ARTIST], Load::Loading));
}

#[test]
fn back_waits_for_artist_shelves_unless_the_user_scrolls() {
    for (scroll, details_fail) in [(false, false), (true, false), (false, true)] {
        let (mut app, catalog) = slow();
        catalog
            .full_failures
            .store(usize::from(details_fail), Ordering::SeqCst);
        app.defer_spawns = true;
        app.home = Load::Ready(Vec::new());
        app.back.push(Page::Artist(ARTIST.into()));
        app.back_meta.push(HistoryMeta {
            scroll_y: 800.0,
            ..HistoryMeta::default()
        });
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1280.0, 640.0), rune::Env::default());
        rt.update(|s, _| s.go_back());
        rt.update(|s, _| s.deferred_spawns.remove(0)(s));
        for _ in 0..10 {
            rt.frame(0.03);
        }
        let before = rt.scroll_offset_f64("scroll").unwrap().1;
        assert!(before < 800.0);
        assert!(rt.state.active_pending_scroll().is_some());

        if scroll {
            rt.wheel_event(
                rune::WheelEvent::new(0.0, -40.0)
                    .at(760.0, 320.0)
                    .precise(true),
            );
            rt.frame(0.03);
        }
        rt.update(|s, _| s.deferred_spawns.remove(0)(s));
        for _ in 0..10 {
            rt.frame(0.03);
        }
        let after = rt.scroll_offset_f64("scroll").unwrap().1;
        if scroll {
            assert!(
                after < 200.0,
                "the restore overrode the wheel input: {after}"
            );
        } else if details_fail {
            assert!(after < 800.0, "a failed load must clamp to the summary");
        } else {
            assert!((after - 800.0).abs() < 2.0, "the restore ended at {after}");
        }
        assert!(rt.state.active_pending_scroll().is_none());
    }
}

#[test]
fn an_empty_artist_summary_never_replaces_loading_and_its_failure_shows_the_error() {
    for full_first in [false, true] {
        let (mut app, catalog) = slow();
        app.defer_spawns = true;
        catalog.empty_summary.store(true, Ordering::SeqCst);
        catalog.full_failures.store(1, Ordering::SeqCst);
        app.go(Page::Artist(ARTIST.into()));
        let summary = app.deferred_spawns.remove(0);
        let details = app.deferred_spawns.remove(0);
        let (first, second) = if full_first {
            (details, summary)
        } else {
            (summary, details)
        };
        first(&mut app);
        assert!(
            matches!(app.artists[ARTIST], Load::Loading),
            "an answer with no songs or latest release must leave the page loading"
        );
        second(&mut app);
        assert!(
            matches!(&app.artists[ARTIST], Load::Failed(err) if err.contains("details timeout")),
            "a failed full answer must not be hidden behind an empty summary"
        );
    }
}

#[test]
fn a_failed_artist_details_request_shows_a_retry_row_and_keeps_the_songs() {
    let (mut app, catalog) = slow();
    catalog.full_failures.store(1, Ordering::SeqCst);
    app.defer_spawns = true;
    app.home = Load::Ready(Vec::new());
    app.go(Page::Artist(ARTIST.into()));
    let summary = app.deferred_spawns.remove(0);
    let details = app.deferred_spawns.remove(0);
    summary(&mut app);
    let shown = app.artists[ARTIST]
        .ready()
        .expect("summary visible")
        .clone();
    let shown_ids: Vec<_> = shown.top_songs.iter().map(|t| t.id.clone()).collect();
    details(&mut app);
    assert!(app.artist_details_failed(ARTIST));
    assert_eq!(catalog.full_requests.load(Ordering::SeqCst), 1);

    let mut rt = rune::Runtime::new(app, crate::ui::view, (1280.0, 1400.0), rune::Env::default());
    rt.frame(0.0);
    for _ in 0..140 {
        if !rt.frame(0.02) {
            break;
        }
    }
    assert!(rt.find("artist-details-partial").is_some());
    assert!(rt.find("artist-details-partial-retry").is_some());
    assert!(
        rt.find("about").is_some(),
        "About shows once the full answer has failed"
    );
    assert_eq!(
        rt.state.artists[ARTIST]
            .ready()
            .unwrap()
            .top_songs
            .iter()
            .map(|t| t.id.clone())
            .collect::<Vec<_>>(),
        shown_ids
    );
    let header_before = rt.presented("artist-hero").expect("artist header").0;
    let songs_before = rt.presented("artist-songs").expect("artist songs").0;

    rt.click("artist-details-partial-retry");
    rt.frame(0.02);
    assert_eq!(catalog.full_requests.load(Ordering::SeqCst), 2);
    assert_eq!(catalog.summary_requests.load(Ordering::SeqCst), 1);
    assert!(rt.state.artists[ARTIST].ready().unwrap().partial);
    assert_eq!(
        rt.state.artists[ARTIST]
            .ready()
            .unwrap()
            .top_songs
            .iter()
            .map(|t| t.id.clone())
            .collect::<Vec<_>>(),
        shown_ids
    );
    assert_eq!(
        rt.presented("artist-hero").expect("artist header").0,
        header_before
    );
    assert_eq!(
        rt.presented("artist-songs").expect("artist songs").0,
        songs_before
    );

    rt.update(|s, _| s.deferred_spawns.remove(0)(s));
    for _ in 0..140 {
        if !rt.frame(0.02) {
            break;
        }
    }
    let mut expected_ids = shown_ids.clone();
    let omitted = catalog
        .inner
        .artist(ARTIST)
        .unwrap()
        .top_songs
        .last()
        .unwrap()
        .id
        .clone();
    expected_ids.extend([omitted, "unseen-song".into()]);
    let full = rt.state.artists[ARTIST].ready().unwrap();
    assert!(!full.partial);
    assert!(!full.albums.is_empty());
    assert_eq!(
        full.top_songs
            .iter()
            .map(|t| t.id.clone())
            .collect::<Vec<_>>(),
        expected_ids,
        "shown songs keep their order"
    );
    assert!(rt.find("artist-details-partial").is_none());
    assert_eq!(
        rt.presented("artist-hero").expect("artist header").0,
        header_before
    );
    assert_eq!(
        rt.presented("artist-songs").expect("artist songs").0,
        songs_before
    );
}

#[test]
#[ignore = "deterministic Rune Runtime 2,000-track editable playlist frame-time benchmark"]
fn bench_playlist_2000_track_render_and_scroll_frame_times() {
    use rune::{Env, Runtime};

    let tracks: Vec<Track> = (0..2000)
        .map(|i| Track {
            id: format!("i.bench-{i}"),
            cloud_id: Some(format!("{}", 100_000 + i)),
            title: format!("Synthetic Benchmark Track Number {i}"),
            artist: format!("Benchmark Artist {}", i % 40),
            album: format!("Benchmark Album {}", i % 120),
            duration_ms: 180_000 + (i as u64 % 90) * 1000,
            track_number: Some((i % 20) as u32 + 1),
            disc_number: Some(1),
            ..Track::default()
        })
        .collect();

    let mut app = Lyra::new(Backend::mock(), Saved::default());
    app.sync = true;
    app.boot();
    app.playlists.insert(
        "p.bench2k".into(),
        Load::Ready(Playlist {
            id: "p.bench2k".into(),
            title: "Bench 2000 Editable".into(),
            curator: "You".into(),
            is_library: true,
            can_edit: true,
            tracks,
            ..Playlist::default()
        }),
    );
    app.go(Page::Playlist("p.bench2k".into()));
    assert!(app.can_reorder("p.bench2k"));

    let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());

    let t0 = Instant::now();
    rt.frame(0.0);
    let first_paint = t0.elapsed();

    let mut steady_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        rt.update(|s, _| {
            s.clock += 0.016;
            s.dirty = true;
        });
        let f0 = Instant::now();
        rt.frame(0.016);
        steady_ms.push(f0.elapsed().as_secs_f64() * 1000.0);
    }

    let mut scroll_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        rt.wheel_event(
            rune::WheelEvent::new(0.0, -320.0)
                .at(720.0, 500.0)
                .precise(true),
        );
        let f0 = Instant::now();
        rt.frame(0.016);
        scroll_ms.push(f0.elapsed().as_secs_f64() * 1000.0);
    }

    let mut all_ms: Vec<f64> = steady_ms.iter().chain(&scroll_ms).copied().collect();
    all_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = all_ms[all_ms.len() / 2];
    let p99 = all_ms[((all_ms.len() as f64 * 0.99).ceil() as usize)
        .saturating_sub(1)
        .min(all_ms.len() - 1)];
    let max = *all_ms.last().unwrap();
    let mean = all_ms.iter().sum::<f64>() / all_ms.len() as f64;
    let scrolled_y = rt
        .scroll_offset_f64("scroll")
        .map(|(_, y)| y)
        .unwrap_or(0.0);

    println!(
        "\n=== RUNE 2,000-TRACK EDITABLE PLAYLIST BENCHMARK ===\n\
         first_paint={:.2}ms  p50={:.2}ms  p99={:.2}ms  max={:.2}ms  mean={:.2}ms  scrolled_y={:.1}",
        first_paint.as_secs_f64() * 1000.0,
        p50,
        p99,
        max,
        mean,
        scrolled_y
    );
}

#[test]
fn album_summary_renders_tracks_before_details_and_merges_shelves_and_popular_marks() {
    use lyra_core::{AlbumCore, AlbumDetails};

    #[derive(Default)]
    struct SplitAlbumCatalog {
        inner: lyra_core::mock::MockCatalog,
        summary_calls: AtomicUsize,
        details_calls: AtomicUsize,
        artist_summary_calls: AtomicUsize,
    }

    impl Catalog for SplitAlbumCatalog {
        fn home(&self) -> Result<Vec<Shelf>> {
            self.inner.home()
        }
        fn search(&self, q: &str) -> Result<SearchResults> {
            self.inner.search(q)
        }
        fn suggestions(&self, q: &str) -> Result<Vec<String>> {
            self.inner.suggestions(q)
        }
        fn album(&self, id: &str) -> Result<Album> {
            self.inner.album(id)
        }
        fn splits_album_summary(&self) -> bool {
            true
        }
        fn album_summary(&self, id: &str) -> Result<AlbumCore> {
            self.summary_calls.fetch_add(1, Ordering::SeqCst);
            let mut alb = self.inner.album(id)?;
            for tr in &mut alb.tracks {
                tr.popular = false;
            }
            let first_track = alb.tracks.drain(..1).collect();
            alb.tracks = first_track;
            alb.more_by.clear();
            alb.related.clear();
            alb.other_versions.clear();
            Ok(AlbumCore {
                album: alb,
                extra_tracks_next: Some("/v1/catalog/us/albums/album-0/tracks?offset=1".into()),
                catalog_id: None,
                needs_details: true,
            })
        }
        fn album_details(&self, id: &str, _core: &AlbumCore) -> Result<AlbumDetails> {
            self.details_calls.fetch_add(1, Ordering::SeqCst);
            let full = self.inner.album(id)?;
            let popular_hit = full.tracks[0].clone();
            let extra_tracks = full.tracks.into_iter().skip(1).collect();
            Ok(AlbumDetails {
                catalog_album: None,
                extra_tracks,
                more_by: vec![Album {
                    id: "more-1".into(),
                    title: "More Album".into(),
                    ..Album::default()
                }],
                related: vec![Album {
                    id: "rel-1".into(),
                    title: "Related Album".into(),
                    ..Album::default()
                }],
                other_versions: vec![Album {
                    id: "alt-1".into(),
                    title: "Deluxe".into(),
                    ..Album::default()
                }],
                top_songs: vec![popular_hit],
                incomplete: false,
            })
        }
        fn artist_summary(&self, id: &str) -> Result<Option<Artist>> {
            self.artist_summary_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.artist_summary(id)
        }
        fn playlist(&self, id: &str) -> Result<Playlist> {
            self.inner.playlist(id)
        }
        fn artist(&self, id: &str) -> Result<Artist> {
            self.inner.artist(id)
        }
        fn lyrics(&self, id: &str) -> Result<Lyrics> {
            self.inner.lyrics(id)
        }
        fn library_playlists(&self) -> Result<Vec<Playlist>> {
            self.inner.library_playlists()
        }
        fn library_albums(&self) -> Result<Vec<Album>> {
            self.inner.library_albums()
        }
        fn library_songs(&self, offset: usize) -> Result<Vec<Track>> {
            self.inner.library_songs(offset)
        }
        fn recently_played(&self) -> Result<Vec<Item>> {
            self.inner.recently_played()
        }
        fn recently_added(&self) -> Result<Vec<Item>> {
            self.inner.recently_added()
        }
        fn add_to_library(&self, kind: LibraryAdd, id: &str) -> Result<()> {
            self.inner.add_to_library(kind, id)
        }
        fn library_artists(&self) -> Result<Vec<Artist>> {
            self.inner.library_artists()
        }
        fn library_artist(&self, id: &str) -> Result<Artist> {
            self.inner.library_artist(id)
        }
        fn made_for_you(&self) -> Result<Vec<Playlist>> {
            self.inner.made_for_you()
        }
        fn image(&self, url: &str) -> Result<Vec<u8>> {
            self.inner.image(url)
        }
    }

    let cat = Arc::new(SplitAlbumCatalog::default());
    let mut backend = Backend::mock();
    backend.catalog = cat.clone();
    let mut app = Lyra::new(backend, Saved::default());
    app.defer_spawns = true;
    app.go(Page::Album("album-0".into()));

    assert_eq!(cat.summary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(cat.details_calls.load(Ordering::SeqCst), 0);

    // Core arrives: page is immediately Ready with page 1 tracks and NO redundant artist_summary.
    app.deferred_spawns.remove(0)(&mut app);
    let ready = app.albums["album-0"].ready().expect("album core ready");
    assert_eq!(ready.tracks.len(), 1);
    assert!(ready.related.is_empty());
    assert!(app.album_loading_more.contains("album-0"));
    assert_eq!(cat.artist_summary_calls.load(Ordering::SeqCst), 0);
    assert_eq!(cat.details_calls.load(Ordering::SeqCst), 1);

    // Details arrive asynchronously: extra tracks, shelves, and popular markers merge in.
    app.deferred_spawns.remove(0)(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    let enriched = app.albums["album-0"].ready().expect("album enriched");
    assert!(enriched.tracks.len() > 1);
    assert_eq!(enriched.more_by.len(), 1);
    assert_eq!(enriched.related.len(), 1);
    assert_eq!(enriched.other_versions.len(), 1);
    assert!(enriched.tracks[0].popular);
}
type AlbumSignature = (String, Vec<(String, String, u64)>, Vec<String>, u64);

fn album_signature(app: &Lyra, id: &str) -> AlbumSignature {
    let album = app
        .albums
        .get(id)
        .and_then(Load::ready)
        .expect("album ready");
    (
        album.title.clone(),
        album
            .tracks
            .iter()
            .map(|track| (track.id.clone(), track.title.clone(), track.duration_ms))
            .collect(),
        album.more_by.iter().map(|more| more.id.clone()).collect(),
        album.tracks.iter().map(|track| track.duration_ms).sum(),
    )
}

#[test]
fn stale_album_details_after_refresh_do_not_clear_or_mutate_the_new_load() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.go(Page::Album("album-0".into()));

    let old_core = app.deferred_spawns.remove(0);
    old_core(&mut app);
    let old_details = app.deferred_spawns.remove(0);
    let old_epoch = app.catalog_gen;
    let old_token = app.album_loads.get("album-0").copied().expect("old token");
    assert!(app.album_loading_more.contains("album-0"));

    catalog.album_edition.store(1, Ordering::SeqCst);
    app.refresh();
    assert_ne!(app.catalog_gen, old_epoch);
    assert_ne!(
        app.album_loads.get("album-0").copied(),
        Some(old_token),
        "refresh must invalidate the old album request"
    );
    let new_core = app.deferred_spawns.pop().expect("refreshed album core");
    new_core(&mut app);
    let new_details = app.deferred_spawns.pop().expect("refreshed album details");
    let fresh = album_signature(&app, "album-0");
    assert_eq!(fresh.0, "Edition 1");
    assert_eq!(fresh.1.len(), 1);
    assert!(fresh.2.is_empty());
    assert!(app.album_loading_more.contains("album-0"));

    app.pending_play = Some(PendingPlay::Album {
        id: "album-0".into(),
        start: crate::queue::Start::Shuffle,
    });
    app.linked_album_song = Some("stale-track".into());
    app.linked_album_reveal = true;

    old_details(&mut app);

    assert_eq!(
        album_signature(&app, "album-0"),
        fresh,
        "stale details must not reorder, append, replace shelves or change the advertised total"
    );
    assert!(
        app.album_loading_more.contains("album-0"),
        "stale details must not clear the fresh load's loading flag"
    );
    assert!(matches!(app.pending_play, Some(PendingPlay::Album { .. })));
    assert!(app.now.is_none(), "stale details must not start playback");
    assert_eq!(app.linked_album_song.as_deref(), Some("stale-track"));
    assert!(
        app.linked_album_reveal,
        "stale details must not consume focus reveal"
    );
    assert_eq!(app.page, Page::Album("album-0".into()));

    app.pending_play = None;
    app.linked_album_song = None;
    app.linked_album_reveal = false;
    new_details(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    let enriched = album_signature(&app, "album-0");
    assert!(enriched.1.iter().any(|(id, _, _)| id == "e1-extra"));
    assert_eq!(enriched.2, vec!["more-1".to_string()]);
}

#[test]
fn stale_album_details_after_session_switch_do_not_clear_or_mutate_the_new_session() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.go(Page::Album("album-0".into()));

    app.deferred_spawns.remove(0)(&mut app);
    let old_details = app.deferred_spawns.remove(0);
    let old_epoch = app.catalog_gen;
    let old_token = app.album_loads.get("album-0").copied().expect("old token");
    assert!(app.album_loading_more.contains("album-0"));

    catalog.album_edition.store(1, Ordering::SeqCst);
    app.reload_for_account();
    assert_ne!(app.catalog_gen, old_epoch);
    assert!(!app.album_loading_more.contains("album-0"));
    assert_ne!(
        app.album_loads.get("album-0").copied(),
        Some(old_token),
        "session reset must invalidate the old album request"
    );
    let new_core = app.deferred_spawns.pop().expect("new session album core");
    new_core(&mut app);
    let new_details = app
        .deferred_spawns
        .pop()
        .expect("new session album details");
    let fresh = album_signature(&app, "album-0");
    assert_eq!(fresh.0, "Edition 1");
    assert_eq!(fresh.1.len(), 1);
    assert!(fresh.2.is_empty());
    assert!(app.album_loading_more.contains("album-0"));

    app.pending_play = Some(PendingPlay::Album {
        id: "album-0".into(),
        start: crate::queue::Start::Shuffle,
    });
    old_details(&mut app);

    assert_eq!(
        album_signature(&app, "album-0"),
        fresh,
        "old session details must not change the new session's tracks or totals"
    );
    assert!(
        app.album_loading_more.contains("album-0"),
        "old session details must not clear the new session's loading flag"
    );
    assert!(matches!(app.pending_play, Some(PendingPlay::Album { .. })));
    assert!(app.now.is_none());

    app.pending_play = None;
    new_details(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    let enriched = album_signature(&app, "album-0");
    assert!(enriched.1.iter().any(|(id, _, _)| id == "e1-extra"));
    assert_eq!(enriched.2, vec!["more-1".to_string()]);
}

#[test]
fn stale_album_details_after_eviction_reopen_cannot_mutate_the_newer_load() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.load_album("album-0");
    let old_core = app.deferred_spawns.remove(0);
    old_core(&mut app);
    let old_details = app.deferred_spawns.remove(0);
    let old_epoch = app.catalog_gen;
    let old_token = app.album_loads.get("album-0").copied().expect("old token");
    assert!(app.album_loading_more.contains("album-0"));

    for i in 0..32 {
        app.load_album(&format!("album-{}", 100 + i));
    }
    assert!(!app.albums.contains_key("album-0"));
    assert!(!app.album_loads.contains_key("album-0"));
    assert!(!app.album_loading_more.contains("album-0"));

    catalog.album_edition.store(1, Ordering::SeqCst);
    app.load_album("album-0");
    let new_core = app.deferred_spawns.pop().expect("reopened album core");
    new_core(&mut app);
    let new_details = app.deferred_spawns.pop().expect("reopened album details");
    assert_eq!(app.catalog_gen, old_epoch, "same session, no epoch bump");
    let new_token = app.album_loads.get("album-0").copied().expect("new token");
    assert_ne!(new_token, old_token);
    let fresh = album_signature(&app, "album-0");
    assert_eq!(fresh.0, "Edition 1");
    assert_eq!(fresh.1.len(), 1);
    assert!(fresh.2.is_empty());
    assert!(app.album_loading_more.contains("album-0"));

    app.pending_play = Some(PendingPlay::Album {
        id: "album-0".into(),
        start: crate::queue::Start::Shuffle,
    });
    old_details(&mut app);

    assert_eq!(
        album_signature(&app, "album-0"),
        fresh,
        "a reopened album must ignore the older request's details"
    );
    assert!(app.album_loading_more.contains("album-0"));
    assert_eq!(app.album_loads.get("album-0").copied(), Some(new_token));
    assert!(matches!(app.pending_play, Some(PendingPlay::Album { .. })));
    assert!(app.now.is_none());

    app.pending_play = None;
    new_details(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    let enriched = album_signature(&app, "album-0");
    assert!(enriched.1.iter().any(|(id, _, _)| id == "e1-extra"));
    assert_eq!(enriched.2, vec!["more-1".to_string()]);
}

#[test]
fn stale_album_core_after_eviction_reopen_cannot_replace_the_newer_load() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.load_album("album-0");
    let old_core = app.deferred_spawns.remove(0);
    let old_epoch = app.catalog_gen;
    let old_token = app.album_loads.get("album-0").copied().expect("old token");

    for i in 0..32 {
        app.load_album(&format!("album-{}", 100 + i));
    }
    assert!(!app.albums.contains_key("album-0"));
    assert!(!app.album_loads.contains_key("album-0"));
    assert!(!app.album_loading_more.contains("album-0"));

    catalog.album_edition.store(1, Ordering::SeqCst);
    app.load_album("album-0");
    let new_core = app.deferred_spawns.pop().expect("reopened album core");
    new_core(&mut app);
    let new_details = app.deferred_spawns.pop().expect("reopened album details");
    assert_eq!(app.catalog_gen, old_epoch, "same session, no epoch bump");
    let new_token = app.album_loads.get("album-0").copied().expect("new token");
    assert_ne!(new_token, old_token);
    let fresh = album_signature(&app, "album-0");
    assert_eq!(fresh.0, "Edition 1");
    assert_eq!(fresh.1.len(), 1);
    assert!(app.album_loading_more.contains("album-0"));
    let queued_before = app.deferred_spawns.len();
    let requests_before = catalog.album_details_requests.load(Ordering::SeqCst);

    old_core(&mut app);

    assert_eq!(
        album_signature(&app, "album-0"),
        fresh,
        "a reopened album must ignore the older request's summary"
    );
    assert!(app.album_loading_more.contains("album-0"));
    assert_eq!(app.album_loads.get("album-0").copied(), Some(new_token));
    assert_eq!(
        app.deferred_spawns.len(),
        queued_before,
        "stale summary must not spawn older details"
    );
    assert_eq!(
        catalog.album_details_requests.load(Ordering::SeqCst),
        requests_before
    );

    new_details(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    let enriched = album_signature(&app, "album-0");
    assert!(enriched.1.iter().any(|(id, _, _)| id == "e1-extra"));
    assert_eq!(enriched.2, vec!["more-1".to_string()]);
}

#[test]
fn refreshed_cached_album_reissues_unfinished_details_on_reopen_with_a_fresh_token() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    app.load_album("album-0");
    let core = app.deferred_spawns.remove(0);
    core(&mut app);
    let old_details = app.deferred_spawns.remove(0);
    let old_token = app
        .album_loads
        .get("album-0")
        .copied()
        .expect("details token before refresh");
    assert!(app.album_loading_more.contains("album-0"));

    app.page = Page::Home;
    catalog.album_edition.store(1, Ordering::SeqCst);
    app.refresh_startup_catalog();
    app.deferred_spawns.clear();
    assert!(
        app.albums.get("album-0").and_then(Load::ready).is_some(),
        "a cached album stays visible across refresh"
    );
    assert!(!app.album_loads.contains_key("album-0"));
    assert!(!app.album_loading_more.contains("album-0"));

    let details_before = catalog.album_details_requests.load(Ordering::SeqCst);
    app.go(Page::Album("album-0".into()));
    assert_eq!(
        catalog.album_details_requests.load(Ordering::SeqCst),
        details_before + 1,
        "reopening a cached partial album requests its details again"
    );
    assert!(app.album_loading_more.contains("album-0"));
    let new_token = app
        .album_loads
        .get("album-0")
        .copied()
        .expect("fresh details token");
    assert_ne!(new_token, old_token);
    let new_details = app.deferred_spawns.pop().expect("reissued details");

    old_details(&mut app);
    assert!(
        app.album_loading_more.contains("album-0"),
        "the older details response must not clear the new request"
    );
    assert_eq!(app.album_loads.get("album-0").copied(), Some(new_token));

    new_details(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    assert!(!app.album_loads.contains_key("album-0"));
    let enriched = app
        .albums
        .get("album-0")
        .and_then(Load::ready)
        .expect("enriched album");
    assert!(enriched.tracks.iter().any(|track| track.id == "e1-extra"));
    assert_eq!(
        enriched
            .more_by
            .iter()
            .map(|album| album.id.as_str())
            .collect::<Vec<_>>(),
        ["more-1"]
    );
}

#[test]
fn album_playback_waits_for_remaining_track_pages_before_queueing() {
    for start in [Start::Play, Start::Track(0), Start::Shuffle] {
        let (mut app, _catalog) = slow();
        app.defer_spawns = true;
        app.load_album("album-0");
        let core = app.deferred_spawns.remove(0);
        core(&mut app);
        let details = app.deferred_spawns.remove(0);

        app.play_album("album-0", start);
        assert!(
            app.now.is_none(),
            "partial album must not start for {start:?}"
        );
        assert!(app.queue.track_ids().is_empty());
        assert!(matches!(app.pending_play, Some(PendingPlay::Album { .. })));
        assert_eq!(
            app.albums
                .get("album-0")
                .and_then(Load::ready)
                .expect("album core visible")
                .tracks
                .len(),
            1
        );

        details(&mut app);
        assert!(app.pending_play.is_none());
        assert!(
            app.now.is_some(),
            "album starts once its tracks are complete"
        );
        let full_len = app
            .albums
            .get("album-0")
            .and_then(Load::ready)
            .expect("album enriched")
            .tracks
            .len();
        assert!(full_len > 1);
        assert_eq!(app.queue.track_ids().len(), full_len);
        assert_eq!(app.queue.shuffle(), matches!(start, Start::Shuffle));
    }
}

#[test]
fn failed_remaining_album_tracks_do_not_start_partial_playback_and_reopen_retries() {
    let (mut app, catalog) = slow();
    app.defer_spawns = true;
    catalog.album_details_failures.store(1, Ordering::SeqCst);
    app.load_album("album-0");
    let core = app.deferred_spawns.remove(0);
    core(&mut app);
    let failed_details = app.deferred_spawns.remove(0);

    app.play_album("album-0", Start::Play);
    assert!(app.now.is_none());
    failed_details(&mut app);
    assert!(
        app.now.is_none(),
        "a failed track page must not start the partial album"
    );
    assert!(app.pending_play.is_none());
    assert!(app.queue.track_ids().is_empty());
    assert!(app.toast.is_some(), "the failed play request says why");
    assert_eq!(
        app.albums
            .get("album-0")
            .and_then(Load::ready)
            .expect("partial page stays visible")
            .tracks
            .len(),
        1
    );

    let details_before = catalog.album_details_requests.load(Ordering::SeqCst);
    app.go(Page::Album("album-0".into()));
    assert_eq!(
        catalog.album_details_requests.load(Ordering::SeqCst),
        details_before + 1,
        "reopening retries the unfinished details"
    );
    assert!(app.album_loading_more.contains("album-0"));
    let retried = app.deferred_spawns.pop().expect("retried details");
    retried(&mut app);
    assert!(!app.album_loading_more.contains("album-0"));
    let full_len = app
        .albums
        .get("album-0")
        .and_then(Load::ready)
        .expect("album enriched")
        .tracks
        .len();
    assert_eq!(full_len, 10);

    app.play_album("album-0", Start::Play);
    assert!(app.now.is_some());
    assert_eq!(app.queue.track_ids().len(), full_len);
}

#[test]
fn confirmed_delete_prunes_the_persisted_playlists_snapshot_for_next_launch() {
    let (mut app, _catalog) = slow();
    app.sync = true;
    let temp = tempfile::tempdir().unwrap();
    app.startup.set_directory(temp.path().to_path_buf());
    app.load_library_playlists();
    let deleted = app
        .lib_playlists
        .ready()
        .unwrap()
        .iter()
        .find(|playlist| playlist.title == "Chill Mix")
        .expect("editable mix")
        .id
        .clone();
    let stale = app.be.catalog.library_playlists().unwrap();
    assert!(stale.iter().any(|playlist| playlist.id == deleted));

    // An older refresh worker saved its list before the epoch check, and may try again after.
    let stale_ticket = app.startup.ticket("playlists").unwrap();
    stale_ticket.write(&stale).unwrap();
    app.defer_spawns = true;
    app.open_delete_playlist(&deleted);
    app.confirm_delete_playlist();
    assert_eq!(app.deferred_spawns.len(), 1);
    app.deferred_spawns.remove(0)(&mut app);
    app.defer_spawns = false;
    stale_ticket.write(&stale).unwrap();

    let reopened = app.startup.read::<Vec<Playlist>>("playlists");
    let snapshot = reopened.ready().expect("pruned snapshot remains readable");
    assert!(
        snapshot.iter().any(|playlist| playlist.id != deleted),
        "unrelated playlists stay cached"
    );
    assert!(
        !snapshot.iter().any(|playlist| playlist.id == deleted),
        "a deleted playlist must not return from the startup snapshot"
    );
}

#[test]
fn incomplete_album_enrichment_stays_pending_and_reissues_on_reopen() {
    let (mut app, catalog) = slow();
    catalog.album_details_incomplete.store(1, Ordering::SeqCst);
    app.defer_spawns = true;
    app.load_album("album-0");
    let core = app.deferred_spawns.remove(0);
    core(&mut app);
    let first_details = app.deferred_spawns.pop().expect("details request");
    first_details(&mut app);

    assert!(
        app.startup.pending_album_details.contains_key("album-0"),
        "incomplete enrichment must stay pending for a retry"
    );
    let enriched = app
        .albums
        .get("album-0")
        .and_then(Load::ready)
        .expect("enriched album");
    assert!(!enriched.more_by.is_empty());
    assert!(!enriched.related.is_empty());
    assert!(!enriched.other_versions.is_empty());
    assert!(!app.album_loads.contains_key("album-0"));

    let before = catalog.album_details_requests.load(Ordering::SeqCst);
    app.go(Page::Album("album-0".into()));
    assert_eq!(
        catalog.album_details_requests.load(Ordering::SeqCst),
        before + 1,
        "reopening retries the incomplete enrichment"
    );
    let retried = app.deferred_spawns.pop().expect("retried details");
    retried(&mut app);
    assert!(!app.startup.pending_album_details.contains_key("album-0"));
    assert!(!app.album_loading_more.contains("album-0"));
}

#[test]
fn confirmed_delete_prunes_deleted_playlist_from_recent_and_its_snapshot() {
    let (mut app, _catalog) = slow();
    app.sync = true;
    let temp = tempfile::tempdir().unwrap();
    app.startup.set_directory(temp.path().to_path_buf());
    app.load_library_playlists();
    let playlists = app.lib_playlists.ready().unwrap();
    let deleted = playlists
        .iter()
        .find(|playlist| playlist.title == "Chill Mix")
        .expect("editable mix")
        .clone();
    let kept = playlists
        .iter()
        .find(|playlist| playlist.id != deleted.id)
        .expect("another playlist")
        .clone();
    let recent_items = vec![
        Item::Playlist(deleted.clone()),
        Item::Playlist(kept.clone()),
    ];
    app.recent = Load::Ready(recent_items.clone());
    let stale_recent = app.startup.ticket("recent").unwrap();
    stale_recent.write(&recent_items).unwrap();

    app.defer_spawns = true;
    app.open_delete_playlist(&deleted.id);
    app.confirm_delete_playlist();
    assert_eq!(app.deferred_spawns.len(), 1);
    app.deferred_spawns.remove(0)(&mut app);
    app.defer_spawns = false;
    stale_recent.write(&recent_items).unwrap();

    let check = |items: &[Item]| {
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, Item::Playlist(p) if p.id == deleted.id)),
            "the deleted playlist must not remain in Recently Added"
        );
        assert!(
            items
                .iter()
                .any(|item| matches!(item, Item::Playlist(p) if p.id == kept.id)),
            "other Recently Added playlists stay"
        );
    };
    check(app.recent.ready().expect("recent list remains readable"));
    let persisted = app.startup.read::<Vec<Item>>("recent");
    check(persisted.ready().expect("recent snapshot remains readable"));
}
