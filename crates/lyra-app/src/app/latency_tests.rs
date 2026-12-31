//! What may stand between the user and the first results.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lyra_core::{
    Album, Artist, Catalog, Item, LibraryAdd, Lyrics, Playlist, Result, SearchResults,
    SearchSuggestions, Shelf, Track,
};
use rune::TextEdit;

use super::*;
use crate::backend::Backend;

const ARTIST: &str = "artist-2";

/// The sample catalog on a slow network.
#[derive(Default)]
struct SlowCatalog {
    inner: lyra_core::mock::MockCatalog,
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
        self.inner.library_artist(id)
    }
    fn made_for_you(&self) -> Result<Vec<Playlist>> {
        self.inner.made_for_you()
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
