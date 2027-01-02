use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use lyra_core::{
    Track,
    downloads::{Collection, Kind, Pin, Progress},
};
use rune::Tx;

use super::{Load, Lyra, Page};
use crate::queue::Start;
use crate::ui::menu::MenuTarget;

/// Offline playback readiness of a single pinned track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackOfflineStatus {
    /// Unencrypted uploaded/library file on disk (always plays with zero network and no DRM).
    #[cfg_attr(not(feature = "real"), allow(dead_code))]
    Ready,
    /// FairPlay catalog track with a recently kept offline key.
    #[cfg_attr(not(feature = "real"), allow(dead_code))]
    LeaseCached { expires_in_secs: u64 },
    /// FairPlay catalog track whose key lease is missing or expired.
    NeedsOnlineKey,
}

impl TrackOfflineStatus {
    pub fn available_offline(self) -> bool {
        matches!(self, Self::Ready | Self::LeaseCached { .. })
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Ready | Self::LeaseCached { .. } => tr!("downloads.offline_ready"),
            Self::NeedsOnlineKey => tr!("downloads.needs_key"),
        }
    }

    pub fn detail_label(self) -> String {
        match self {
            Self::Ready => tr!("downloads.offline_ready").into(),
            Self::LeaseCached { expires_in_secs } => {
                let hours = expires_in_secs / 3600;
                if hours >= 1 {
                    tr!("downloads.key_hours", hours = hours)
                } else {
                    tr!("downloads.key_soon").into()
                }
            }
            Self::NeedsOnlineKey => tr!("downloads.needs_key").into(),
        }
    }
}

/// Aggregated offline readiness across all tracks in a pinned collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionOfflineStatus {
    AllReady,
    Partial { ready: usize, total: usize },
    NeedsKey,
}

impl CollectionOfflineStatus {
    pub fn badge_label(self) -> String {
        match self {
            Self::AllReady => tr!("downloads.offline_ready").into(),
            Self::Partial { ready, total } => {
                tr!("downloads.partly_ready", ready = ready, total = total)
            }
            Self::NeedsKey => tr!("downloads.needs_key").into(),
        }
    }
}

#[derive(Clone, Debug)]
struct CachedCollectionStatus {
    tracks_len: usize,
    first_id: String,
    mid_id: String,
    last_id: String,
    status: CollectionOfflineStatus,
}

struct CollectionStatusCache {
    entries: [HashMap<String, CachedCollectionStatus>; 3],
}

impl Default for CollectionStatusCache {
    fn default() -> Self {
        Self {
            entries: std::array::from_fn(|_| HashMap::new()),
        }
    }
}

fn kind_slot(kind: &Kind) -> usize {
    match kind {
        Kind::Song => 0,
        Kind::Album => 1,
        Kind::Playlist => 2,
    }
}

impl CollectionStatusCache {
    fn entry(&self, pin: &Pin) -> Option<&CachedCollectionStatus> {
        self.entries[kind_slot(&pin.kind)].get(pin.id.as_str())
    }

    fn insert(&mut self, pin: &Pin, entry: CachedCollectionStatus) {
        self.entries[kind_slot(&pin.kind)].insert(pin.id.clone(), entry);
    }

    fn clear(&mut self) {
        for entries in &mut self.entries {
            entries.clear();
        }
    }
}

#[derive(Default)]
pub struct State {
    pub collections: Load<Vec<Collection>>,
    pub statuses: HashMap<String, TrackOfflineStatus>,
    pub active: Option<Job>,
    pub selected: Option<Pin>,
    pub problem: Option<String>,
    removing: bool,
    revision: u64,
    pub cache_size: Load<u64>,
    cache_busy: bool,
    next_cache_check: f64,
    collection_status_cache: RefCell<CollectionStatusCache>,
    pub(crate) status_generation: u64,
    #[cfg(test)]
    pub(crate) collection_status_hits: std::cell::Cell<u64>,
    #[cfg(test)]
    pub(crate) collection_status_misses: std::cell::Cell<u64>,
    #[cfg(test)]
    pub(crate) collection_status_track_checks: std::cell::Cell<u64>,
}

impl State {
    pub fn busy(&self) -> bool {
        self.active.is_some() || self.removing
    }

    pub fn invalidate_collection_status_cache(&mut self) {
        self.status_generation = self.status_generation.wrapping_add(1);
        self.collection_status_cache.get_mut().clear();
    }

    pub(super) fn clear_busy(&mut self, msg: &str) {
        self.active = None;
        self.removing = false;
        self.cache_busy = false;
        self.collection_status_cache.get_mut().clear();
        if matches!(self.collections, Load::Loading) {
            self.collections = Load::Failed(msg.to_string());
        }
        if matches!(self.cache_size, Load::Loading) {
            self.cache_size = Load::Failed(msg.to_string());
        }
    }
}

pub struct Job {
    pub pin: Pin,
    pub title: String,
    pub progress: Progress,
    pending: Arc<Mutex<Progress>>,
    stop: Arc<AtomicBool>,
}

impl Job {
    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// A job that downloads nothing, for tests and scenes.
    pub fn preview(pin: Pin, title: impl Into<String>, progress: Progress) -> Self {
        Self {
            pin,
            title: title.into(),
            progress,
            pending: Arc::new(Mutex::new(progress)),
            stop: Arc::default(),
        }
    }
}

#[derive(Clone, Copy)]
enum CacheAction {
    Size,
    Limit(u32),
    Clear,
}

type DownloadSnapshot = (
    lyra_core::Result<Vec<Collection>>,
    HashMap<String, TrackOfflineStatus>,
);

impl Lyra {
    pub(super) fn boot_downloads(&mut self) {
        if self.be.mock {
            return;
        }
        self.load_downloads();
        self.update_cache(CacheAction::Limit(self.media_cache_gib));
    }

    pub fn toggle_offline_mode(&mut self) {
        self.offline_mode = !self.offline_mode;
        let offline = self.offline_mode;
        self.art_loader.set_offline_mode(offline);
        self.films.reset();
        #[cfg(feature = "real")]
        if let Some(native) = &self.be.native {
            native.set_offline_mode(offline);
        }
        self.hold_history();
        if !offline {
            self.art.clear_missing();
            self.show_info_toast(tr!("toast.offline_off"));
            if !self.be.mock
                && !self.settings.creds.signed_in()
                && self.settings.creds.developer_token.is_empty()
            {
                self.restore_account();
            } else {
                self.refresh_startup_catalog();
                self.maybe_auto_link();
            }
            self.start_update_checks();
            if self.lastfm.is_active() && self.lastfm.queued_count > 0 {
                self.lastfm_flush(false);
            }
            if let Some(id) = self.now.as_ref().map(|t| t.id.clone()) {
                self.load_lyrics(&id);
                self.refill_recommendations();
            }
        } else {
            self.suggest.cancel();
            self.searcher.cancel();
            self.stop_download();
            self.show_info_toast(tr!("toast.offline_on"));
        }
        self.save_soon();
        if !self.be.mock {
            self.refresh_downloads();
        }
    }

    pub fn load_downloads(&mut self) {
        if self.be.mock
            || self.downloads.busy()
            || matches!(self.downloads.collections, Load::Loading | Load::Ready(_))
        {
            return;
        }
        self.fetch_downloads(true);
    }

    pub fn refresh_downloads(&mut self) {
        if self.be.mock || self.downloads.busy() {
            return;
        }
        self.fetch_downloads(matches!(self.downloads.collections, Load::Idle));
    }

    fn fetch_downloads(&mut self, mark_loading: bool) {
        if mark_loading {
            self.downloads.collections = Load::Loading;
        }
        let revision = self.downloads.revision;
        self.spawn(
            "load downloads",
            |_| list_with_statuses(),
            move |s, (result, statuses)| {
                if revision != s.downloads.revision {
                    return false;
                }
                s.receive_downloads(result, statuses);
                true
            },
        );
    }

    fn receive_downloads(
        &mut self,
        result: lyra_core::Result<Vec<Collection>>,
        statuses: HashMap<String, TrackOfflineStatus>,
    ) {
        self.downloads.statuses = statuses;
        self.downloads.invalidate_collection_status_cache();
        let collections = result.as_ref().ok().cloned();
        self.downloads.collections = Load::from(result);
        if let Some(items) = collections
            && (self.sync || self.page == Page::Library(super::LibTab::Downloaded))
        {
            self.want_arts(
                items.iter().map(|entry| entry.artwork.as_ref()),
                crate::art::SMALL,
                32,
            );
            if let Some(selected) = self.downloads.selected.clone() {
                self.want_download_collection_art(&selected);
            }
        }
    }

    pub fn select_download_collection(&mut self, pin: Pin) {
        if self.downloads.selected.as_ref() == Some(&pin) {
            self.downloads.selected = None;
        } else {
            self.want_download_collection_art(&pin);
            self.downloads.selected = Some(pin);
        }
    }

    fn want_download_collection_art(&mut self, pin: &Pin) {
        let arts: Vec<_> = self
            .downloads
            .collections
            .ready()
            .and_then(|items| items.iter().find(|c| &c.pin == pin))
            .into_iter()
            .flat_map(|collection| {
                collection
                    .artwork
                    .clone()
                    .into_iter()
                    .chain(collection.tracks.iter().filter_map(|t| t.artwork.clone()))
            })
            .take(32)
            .collect();
        self.want_arts(arts.iter().map(Some), crate::art::SMALL, 32);
    }

    pub fn track_offline_status(&self, track: &Track) -> TrackOfflineStatus {
        self.downloads
            .statuses
            .get(&track.id)
            .copied()
            .unwrap_or(TrackOfflineStatus::NeedsOnlineKey)
    }

    pub fn collection_offline_status(&self, collection: &Collection) -> CollectionOfflineStatus {
        let total = collection.tracks.len();
        let first_id = collection
            .tracks
            .first()
            .map_or("", |track| track.id.as_str());
        let mid_id = collection
            .tracks
            .get(total / 2)
            .map_or("", |track| track.id.as_str());
        let last_id = collection
            .tracks
            .last()
            .map_or("", |track| track.id.as_str());
        let cached = self
            .downloads
            .collection_status_cache
            .borrow()
            .entry(&collection.pin)
            .filter(|entry| {
                entry.tracks_len == total
                    && entry.first_id.as_str() == first_id
                    && entry.mid_id.as_str() == mid_id
                    && entry.last_id.as_str() == last_id
            })
            .map(|entry| entry.status);
        if let Some(status) = cached {
            #[cfg(test)]
            {
                self.downloads.collection_status_hits.set(
                    self.downloads
                        .collection_status_hits
                        .get()
                        .saturating_add(1),
                );
            }
            return status;
        }
        let status = if total == 0 {
            CollectionOfflineStatus::NeedsKey
        } else {
            let ready = collection
                .tracks
                .iter()
                .filter(|track| self.track_offline_status(track).available_offline())
                .count();
            if ready == total {
                CollectionOfflineStatus::AllReady
            } else if ready > 0 {
                CollectionOfflineStatus::Partial { ready, total }
            } else {
                CollectionOfflineStatus::NeedsKey
            }
        };
        self.downloads.collection_status_cache.borrow_mut().insert(
            &collection.pin,
            CachedCollectionStatus {
                tracks_len: total,
                first_id: first_id.to_owned(),
                mid_id: mid_id.to_owned(),
                last_id: last_id.to_owned(),
                status,
            },
        );
        #[cfg(test)]
        {
            self.downloads.collection_status_misses.set(
                self.downloads
                    .collection_status_misses
                    .get()
                    .saturating_add(1),
            );
            self.downloads.collection_status_track_checks.set(
                self.downloads
                    .collection_status_track_checks
                    .get()
                    .saturating_add(total as u64),
            );
        }
        status
    }

    pub fn pin_target(&mut self, target: &MenuTarget) {
        let Some(pin) = pin_for(target) else {
            return;
        };
        if self.be.mock || self.downloads.busy() {
            return;
        }
        if self.offline_mode {
            self.show_info_toast(tr!("downloads.offline_new"));
            return;
        }
        let (title, artwork, mut tracks) = match target {
            MenuTarget::Track { track, .. } => (
                track.title.clone(),
                track.artwork.clone(),
                vec![(**track).clone()],
            ),
            MenuTarget::Album(id) => {
                let Some(album) = self.albums.get(id).and_then(Load::ready) else {
                    return;
                };
                (
                    album.title.clone(),
                    album.artwork.clone(),
                    album.tracks.clone(),
                )
            }
            MenuTarget::Playlist(id) => {
                let Some(playlist) = self.playlists.get(id).and_then(Load::ready) else {
                    return;
                };
                (
                    playlist.title.clone(),
                    playlist.artwork.clone(),
                    playlist.tracks.clone(),
                )
            }
            _ => return,
        };
        tracks.retain(downloadable_song);
        if tracks.is_empty() {
            self.show_info_toast(tr!("downloads.none_downloadable"));
            return;
        }
        self.downloads.revision = self.downloads.revision.wrapping_add(1);
        self.downloads.problem = None;
        let expected = tracks.len();
        let collection = Collection {
            pin: pin.clone(),
            title: title.clone(),
            artwork,
            tracks,
            expected,
        };
        let progress = Progress {
            songs: expected,
            ..Progress::default()
        };
        let pending = Arc::new(Mutex::new(progress));
        let stop = Arc::<AtomicBool>::default();
        self.downloads.active = Some(Job {
            pin,
            title,
            progress,
            pending: pending.clone(),
            stop: stop.clone(),
        });
        let quality = self.playback_pref();
        self.show_info_toast(tr!("downloads.started"));
        self.spawn(
            "download music",
            move |be| {
                #[cfg(feature = "real")]
                let result = match &be.native {
                    Some(native) => native.download(
                        collection,
                        quality,
                        |art| be.catalog.image(&art.url(crate::art::LARGE)).ok(),
                        |p| {
                            *pending.lock().unwrap_or_else(|e| e.into_inner()) = p;
                            !stop.load(Ordering::Relaxed)
                        },
                    ),
                    None => Ok(Vec::new()),
                };
                #[cfg(not(feature = "real"))]
                let result: lyra_core::Result<Vec<String>> = {
                    let _ = (be, collection, quality, pending, stop);
                    Ok(Vec::new())
                };
                (result, list_with_statuses())
            },
            |s, (result, (list, statuses))| {
                s.receive_downloads(list, statuses);
                s.finish_download(result);
                true
            },
        );
    }

    /// `result` names the songs that could not be downloaded.
    fn finish_download(&mut self, result: lyra_core::Result<Vec<String>>) {
        let job = self.downloads.active.take();
        match result {
            Ok(failed) if failed.is_empty() => self.show_toast(tr!("downloads.complete")),
            Ok(failed) => {
                let problem = tr!("downloads.failed_list", songs = failed.join(", "));
                self.downloads.problem = Some(problem);
                self.show_error_toast(tr_count!("downloads.failed_count", failed.len()));
            }
            Err(_) if job.is_some_and(|job| job.stopping()) => {
                self.show_info_toast(tr!("downloads.stopped"));
            }
            Err(e) => {
                let message = tr!("downloads.incomplete", error = crate::i18n::error(&e));
                self.downloads.problem = Some(message.clone());
                self.show_error_toast(message);
            }
        }
    }

    /// Stops the running download. The songs it has finished stay.
    pub fn stop_download(&mut self) {
        if let Some(job) = &self.downloads.active {
            job.stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn remove_download(&mut self, pin: Pin) {
        if self.be.mock || self.downloads.busy() {
            return;
        }
        self.downloads.revision = self.downloads.revision.wrapping_add(1);
        self.downloads.removing = true;
        self.spawn(
            "remove download",
            move |_| remove_with_statuses(&pin),
            |s, (result, statuses)| {
                s.downloads.removing = false;
                match result {
                    Ok(collections) => {
                        if s.downloads
                            .selected
                            .as_ref()
                            .is_some_and(|pin| !collections.iter().any(|c| &c.pin == pin))
                        {
                            s.downloads.selected = None;
                        }
                        s.downloads.problem = None;
                        s.receive_downloads(Ok(collections), statuses);
                        s.show_toast(tr!("downloads.removed"));
                    }
                    Err(e) => s.show_error_toast(crate::i18n::error(&e)),
                }
                true
            },
        );
    }

    pub fn play_download(&mut self, pin: &Pin, start: Start) {
        if let Some(collection) = self
            .downloads
            .collections
            .ready()
            .and_then(|items| items.iter().find(|c| &c.pin == pin))
        {
            self.play_tracks(collection.tracks.clone(), start);
        }
    }

    pub fn set_media_cache_limit(&mut self, gib: u32) {
        if self.downloads.cache_busy || self.media_cache_gib == gib {
            return;
        }
        self.media_cache_gib = gib;
        self.films.reset();
        self.save_soon();
        self.update_cache(CacheAction::Limit(gib));
    }

    pub fn clear_media_cache(&mut self) {
        if !self.downloads.cache_busy {
            self.films.reset();
            self.update_cache(CacheAction::Clear);
        }
    }

    pub fn refresh_media_cache(&mut self) {
        if !self.downloads.cache_busy {
            self.update_cache(CacheAction::Size);
        }
    }

    fn update_cache(&mut self, action: CacheAction) {
        if self.be.mock {
            return;
        }
        self.downloads.cache_busy = true;
        self.downloads.next_cache_check = self.clock + 5.0;
        self.spawn(
            "media cache size",
            move |_| cache(action),
            |s, result| {
                s.downloads.cache_busy = false;
                s.downloads.cache_size = Load::from(result);
                true
            },
        );
    }

    pub fn tick_downloads(&mut self, tx: &mut Tx) -> bool {
        let rendering = self.render_active() && tx.window_visible();
        // Only re-scan the media cache periodically on visible Settings while audio or a
        // download is actually writing to disk; idle or hidden Settings stays completely asleep.
        if rendering
            && !self.be.mock
            && self.page == Page::Settings
            && (self.is_playing() || self.downloads.active.is_some())
        {
            if self.clock >= self.downloads.next_cache_check {
                self.refresh_media_cache();
            }
            let wait = (self.downloads.next_cache_check - self.clock).clamp(0.5, 5.0);
            tx.wake_after(Duration::from_secs_f64(wait));
        }
        let Some(job) = &mut self.downloads.active else {
            return false;
        };
        // The download worker updates `pending` off-thread regardless of window visibility.
        // Keep the snapshot current silently while hidden; only visible progress schedules a
        // redraw wake or reports a view change.
        let latest = *job.pending.lock().unwrap_or_else(|e| e.into_inner());
        let changed = job.progress != latest;
        job.progress = latest;
        if !rendering {
            return false;
        }
        tx.wake_after(Duration::from_millis(250));
        changed
    }
}

pub fn pin_for(target: &MenuTarget) -> Option<Pin> {
    let (kind, id) = match target {
        MenuTarget::Track { track, .. } => (Kind::Song, &track.id),
        MenuTarget::Album(id) => (Kind::Album, id),
        MenuTarget::Playlist(id) => (Kind::Playlist, id),
        _ => return None,
    };
    Some(Pin {
        kind,
        id: id.clone(),
    })
}

pub(crate) fn downloadable_song(track: &Track) -> bool {
    track.playable()
        && !track.is_music_video
        && !track.id.is_empty()
        && (track.id.bytes().all(|b| b.is_ascii_digit())
            || lyra_core::is_library_song_id(&track.id))
}

fn list_with_statuses() -> DownloadSnapshot {
    #[cfg(feature = "real")]
    {
        match lyra_player::download_store() {
            Ok(store) => {
                let list = store.list().map_err(download_error);
                let statuses = store
                    .offline_statuses()
                    .into_iter()
                    .map(|(id, status)| {
                        let mapped = match status {
                            lyra_player::OfflineStatus::Ready => TrackOfflineStatus::Ready,
                            lyra_player::OfflineStatus::LeaseCached {
                                expires_in_secs, ..
                            } => TrackOfflineStatus::LeaseCached { expires_in_secs },
                            lyra_player::OfflineStatus::NeedsOnlineKey => {
                                TrackOfflineStatus::NeedsOnlineKey
                            }
                        };
                        (id, mapped)
                    })
                    .collect();
                (list, statuses)
            }
            Err(e) => (Err(e), HashMap::new()),
        }
    }
    #[cfg(not(feature = "real"))]
    (Ok(Vec::new()), HashMap::new())
}

fn remove_with_statuses(pin: &Pin) -> DownloadSnapshot {
    #[cfg(feature = "real")]
    {
        if let Err(e) = lyra_player::download_store()
            .and_then(|store| store.remove(pin).map_err(download_error))
        {
            return (Err(e), HashMap::new());
        }
    }
    #[cfg(not(feature = "real"))]
    let _ = pin;
    list_with_statuses()
}

#[cfg(feature = "real")]
fn download_error(error: impl std::fmt::Display) -> lyra_core::Error {
    lyra_core::Error::Other(error.to_string())
}

fn cache(action: CacheAction) -> lyra_core::Result<u64> {
    #[cfg(feature = "real")]
    {
        use lyra_player::media_cache;
        match action {
            CacheAction::Size => media_cache::used(),
            CacheAction::Limit(gib) => media_cache::set_limit(u64::from(gib) << 30),
            CacheAction::Clear => media_cache::clear().map(|()| 0),
        }
        .map_err(download_error)
    }
    #[cfg(not(feature = "real"))]
    {
        if let CacheAction::Limit(gib) = action {
            let _ = gib;
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    #[test]
    fn downloadable_song_accepts_catalog_and_uploaded_library_songs() {
        let catalog = Track {
            id: "1450030121".into(),
            ..Default::default()
        };
        let upload = Track {
            id: "i.AbCd1234".into(),
            ..Default::default()
        };
        let video = Track {
            id: "1450030121".into(),
            is_music_video: true,
            ..Default::default()
        };
        let unplayable = Track {
            id: "i.AbCd1234".into(),
            availability: lyra_core::Availability::Unavailable,
            ..Default::default()
        };
        assert!(downloadable_song(&catalog));
        assert!(downloadable_song(&upload));
        assert!(!downloadable_song(&video));
        assert!(!downloadable_song(&unplayable));
        assert!(!downloadable_song(&Track::default()));
    }

    #[test]
    fn hidden_window_gates_download_redraw_wake_and_settings_cache_scans() {
        use rune::{Env, Runtime};
        use std::sync::Arc;

        struct NoSave(Runtime<Lyra>);
        impl Drop for NoSave {
            fn drop(&mut self) {
                self.0.state.sync = true;
                self.0.state.prefs_save_at = None;
            }
        }

        let pin = Pin {
            kind: Kind::Album,
            id: "alb-hidden".into(),
        };
        let job = Job::preview(
            pin,
            "Hidden Mix",
            Progress {
                done: 1,
                songs: 10,
                bytes: 0,
                total: 100,
            },
        );
        let pending = Arc::clone(&job.pending);
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = false;
        app.be.mock = false;
        app.page = Page::Settings;
        app.clock = 1.0;
        app.downloads.active = Some(job);
        app.downloads.next_cache_check = 0.0;
        app.set_window_visible(false, &mut Tx::default());

        *pending.lock().unwrap() = Progress {
            done: 2,
            songs: 10,
            bytes: 10,
            total: 100,
        };
        let mut rt = NoSave(Runtime::new(
            app,
            |_, _| rune::el(),
            (400.0, 300.0),
            Env::default(),
        ));
        rt.0.poll = Some(|s, _, tx| s.tick_downloads(tx));
        rt.0.frame(0.0);
        assert_eq!(
            rt.0.state
                .downloads
                .active
                .as_ref()
                .map(|j| j.progress.done),
            Some(2),
            "background download progress is still observed while hidden"
        );
        assert!(
            !rt.0.state.downloads.cache_busy && rt.0.state.downloads.next_cache_check == 0.0,
            "hidden Settings must not run periodic media-cache scans"
        );
        assert_eq!(
            rt.0.next_wake(),
            None,
            "hidden download progress arms no 250 ms redraw wake"
        );

        rt.0.state.set_window_visible(true, &mut Tx::default());
        *pending.lock().unwrap() = Progress {
            done: 3,
            songs: 10,
            bytes: 20,
            total: 100,
        };
        rt.0.frame(0.0);
        assert_eq!(
            rt.0.state
                .downloads
                .active
                .as_ref()
                .map(|j| j.progress.done),
            Some(3)
        );
        assert!(
            rt.0.state.downloads.cache_busy && rt.0.state.downloads.next_cache_check > 1.0,
            "visible Settings resumes the media-cache scan"
        );
        let wait =
            rt.0.next_wake()
                .expect("visible download redraw wake armed");
        assert!(
            wait <= Duration::from_millis(300),
            "visible download progress redraw resumes at 250 ms: {wait:?}"
        );
    }

    #[test]
    fn toggle_offline_mode_flips_state_and_schedules_save() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        assert!(!app.offline_mode);
        app.toggle_offline_mode();
        assert!(app.offline_mode);
        assert!(app.prefs_save_at.is_some());
        assert_eq!(
            app.toast.as_ref().map(|t| t.text.as_str()),
            Some(tr!("toast.offline_on"))
        );

        app.toggle_offline_mode();
        assert!(!app.offline_mode);
        assert_eq!(
            app.toast.as_ref().map(|t| t.text.as_str()),
            Some(tr!("toast.offline_off"))
        );
    }

    #[test]
    fn a_download_names_the_songs_it_left_out() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.finish_download(Ok(vec!["One".into(), "Two".into()]));
        assert_eq!(
            app.downloads.problem.as_deref(),
            Some("Could not download: One, Two")
        );
        let toast = app.toast.take().unwrap().text;
        assert_eq!(toast, "2 songs could not be downloaded. See Downloaded.");

        app.downloads.problem = None;
        app.finish_download(Ok(Vec::new()));
        assert!(app.downloads.problem.is_none());
        assert_eq!(app.toast.take().unwrap().text, "Download complete");
    }

    #[test]
    fn collection_offline_status_summarizes_ready_partial_and_needs_key() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        let upload = Track {
            id: "i.Local1".into(),
            title: "Upload".into(),
            ..Default::default()
        };
        let drm_cached = Track {
            id: "1001".into(),
            title: "Cached DRM".into(),
            ..Default::default()
        };
        let drm_expired = Track {
            id: "1002".into(),
            title: "Expired DRM".into(),
            ..Default::default()
        };
        app.downloads
            .statuses
            .insert("i.Local1".into(), TrackOfflineStatus::Ready);
        app.downloads.statuses.insert(
            "1001".into(),
            TrackOfflineStatus::LeaseCached {
                expires_in_secs: 7200,
            },
        );
        app.downloads
            .statuses
            .insert("1002".into(), TrackOfflineStatus::NeedsOnlineKey);

        let col = |tracks: Vec<Track>| Collection {
            pin: Pin {
                kind: Kind::Playlist,
                id: "p.1".into(),
            },
            title: "Mix".into(),
            artwork: None,
            expected: tracks.len(),
            tracks,
        };
        assert_eq!(
            app.collection_offline_status(&col(vec![upload.clone(), drm_cached.clone()])),
            CollectionOfflineStatus::AllReady
        );
        assert_eq!(
            app.collection_offline_status(&col(vec![upload, drm_expired.clone()])),
            CollectionOfflineStatus::Partial { ready: 1, total: 2 }
        );
        assert_eq!(
            app.collection_offline_status(&col(vec![drm_expired])),
            CollectionOfflineStatus::NeedsKey
        );

        // An unknown library song without a verified local download must NOT report Available offline.
        let unverified_upload = Track {
            id: "i.NotDownloadedYet".into(),
            title: "Cloud Upload".into(),
            ..Default::default()
        };
        assert_eq!(
            app.track_offline_status(&unverified_upload),
            TrackOfflineStatus::NeedsOnlineKey
        );
        assert!(
            !app.track_offline_status(&unverified_upload)
                .available_offline()
        );
    }

    #[test]
    fn offline_mode_suppresses_remote_catalog_search_autoplay_scrobble_and_update_spawns() {
        use lyra_core::{
            Album, Artist, BrowseHome, Catalog, Genre, GenreDetail, Item, LibraryAdd, Lyrics,
            Playlist, RadioHome, SearchResults, Shelf, StationTracks,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct CountingCatalog {
            calls: AtomicUsize,
        }

        impl Catalog for CountingCatalog {
            fn home(&self) -> lyra_core::Result<Vec<Shelf>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn browse(&self) -> lyra_core::Result<BrowseHome> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(BrowseHome::default())
            }
            fn genres(&self) -> lyra_core::Result<Vec<Genre>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn genre(&self, _: &str) -> lyra_core::Result<GenreDetail> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn radio(&self) -> lyra_core::Result<RadioHome> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(RadioHome::default())
            }
            fn search(&self, _: &str) -> lyra_core::Result<SearchResults> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(SearchResults::default())
            }
            fn suggestions(&self, _: &str) -> lyra_core::Result<Vec<String>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn album(&self, _: &str) -> lyra_core::Result<Album> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn playlist(&self, _: &str) -> lyra_core::Result<Playlist> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn artist(&self, _: &str) -> lyra_core::Result<Artist> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn lyrics(&self, _: &str) -> lyra_core::Result<Lyrics> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn library_playlists(&self) -> lyra_core::Result<Vec<Playlist>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn library_albums(&self) -> lyra_core::Result<Vec<Album>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn library_songs(&self, _: usize) -> lyra_core::Result<Vec<Track>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn recently_played(&self) -> lyra_core::Result<Vec<Item>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn recently_added(&self) -> lyra_core::Result<Vec<Item>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn add_to_library(&self, _: LibraryAdd, _: &str) -> lyra_core::Result<()> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn library_artists(&self) -> lyra_core::Result<Vec<Artist>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn library_artist(&self, _: &str) -> lyra_core::Result<Artist> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn made_for_you(&self) -> lyra_core::Result<Vec<Playlist>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn image(&self, _: &str) -> lyra_core::Result<Vec<u8>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(lyra_core::Error::NotFound)
            }
            fn autoplay_station(
                &self,
                _: &[String],
                _: Option<&lyra_core::AutoplayContainer>,
            ) -> lyra_core::Result<String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok("st".into())
            }
            fn autoplay_tracks(
                &self,
                _: &str,
                _: usize,
                _: usize,
            ) -> lyra_core::Result<StationTracks> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(StationTracks::default())
            }
        }

        let cat = Arc::new(CountingCatalog::default());
        let mut be = Backend::mock();
        be.catalog = cat.clone();
        let saved = Saved {
            offline_mode: true,
            ..Saved::default()
        };
        let mut app = Lyra::new(be, saved);
        app.sync = true;
        app.lib_songs = Load::Ready(vec![Track {
            id: "100".into(),
            title: "Neon Drift".into(),
            artist: "Neon Tides".into(),
            duration_ms: 180_000,
            ..Default::default()
        }]);

        // Catalog loads must be suppressed when offline.
        app.load_home();
        app.load_browse();
        app.load_genres();
        app.load_radio();
        app.load_album("alb-1");
        app.load_playlist("pl-1");
        app.load_artist("ar-1");
        app.load_lyrics("100");
        app.load_library_albums();
        app.load_library_artists();
        app.load_made_for_you();
        app.load_recent();

        // Search says why it stays empty, without asking Apple.
        app.query = rune::TextEdit::new("Neon");
        app.on_query_changed();
        assert!(matches!(app.results, Load::Failed(_)));
        app.search_now(true);

        // AutoPlay must be suppressed offline.
        app.play_tracks(
            vec![Track {
                id: "100".into(),
                title: "Neon Drift".into(),
                artist: "Neon Tides".into(),
                duration_ms: 180_000,
                ..Default::default()
            }],
            Start::Track(0),
        );
        app.refill_recommendations();
        assert!(!app.wants_history_sink());

        // Last.fm keeps queueing scrobbles locally while skipping HTTP flush!
        let dir = tempfile::tempdir().unwrap();
        app.lastfm.enabled = true;
        app.lastfm.scrobbler = Some(lyra_scrobble::Scrobbler::with_queue_path(
            lyra_scrobble::ScrobbleConfig {
                api_key: "k".into(),
                api_secret: "s".into(),
            },
            Some("sess".into()),
            dir.path().join("q.json"),
        ));
        let now = std::time::Instant::now();
        let st = |s| lyra_core::PlayerStatus {
            state: lyra_core::PlayerState::Playing,
            position: Duration::from_secs(s),
            duration: Duration::from_secs(180),
            ..Default::default()
        };
        app.tick_play_sinks_at(&st(0), now, 1_700_000_000_000);
        app.tick_play_sinks_at(&st(90), now + Duration::from_secs(90), 1_700_000_090_000);
        assert_eq!(app.lastfm.queued_count, 1);
        assert!(!app.lastfm.flushing);

        // Update checks must be blocked offline.
        app.check_for_updates();
        assert!(matches!(app.update.ui, crate::app::UpdateUi::Failed(_)));

        assert_eq!(
            cat.calls.load(Ordering::SeqCst),
            0,
            "Offline Mode must suppress ALL remote catalog/search/autoplay calls"
        );

        // Toggling Offline Mode OFF triggers a clean refresh of Home / current page!
        app.toggle_offline_mode();
        assert!(!app.offline_mode);
        assert!(
            cat.calls.load(Ordering::SeqCst) > 0,
            "turning Offline Mode off must refresh Home / catalog"
        );
    }

    #[test]
    fn collection_status_cache_hits_skip_rescans_and_invalidate_on_mutations() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        let pin = Pin {
            kind: Kind::Playlist,
            id: "p.cache".into(),
        };
        let collection = Collection {
            pin: pin.clone(),
            title: "Cached Mix".into(),
            artwork: None,
            expected: 2,
            tracks: vec![
                Track {
                    id: "i.Local".into(),
                    title: "Local".into(),
                    ..Track::default()
                },
                Track {
                    id: "1001".into(),
                    title: "Catalog".into(),
                    ..Track::default()
                },
            ],
        };
        app.downloads
            .statuses
            .insert("i.Local".into(), TrackOfflineStatus::Ready);
        app.downloads.statuses.insert(
            "1001".into(),
            TrackOfflineStatus::LeaseCached {
                expires_in_secs: 3 * 3600,
            },
        );
        app.downloads.collections = Load::Ready(vec![collection.clone()]);
        app.downloads.invalidate_collection_status_cache();

        assert_eq!(
            app.collection_offline_status(&collection),
            CollectionOfflineStatus::AllReady
        );
        assert_eq!(app.downloads.collection_status_hits.get(), 0);
        assert_eq!(app.downloads.collection_status_misses.get(), 1);
        assert_eq!(app.downloads.collection_status_track_checks.get(), 2);

        for _ in 0..25 {
            assert_eq!(
                app.collection_offline_status(&collection),
                CollectionOfflineStatus::AllReady
            );
        }
        assert_eq!(app.downloads.collection_status_hits.get(), 25);
        assert_eq!(app.downloads.collection_status_misses.get(), 1);
        assert_eq!(
            app.downloads.collection_status_track_checks.get(),
            2,
            "cache hits must not rescan every track/status"
        );
        let legacy_repeated_checks = 25 * collection.tracks.len() as u64;
        let new_repeated_checks = app.downloads.collection_status_track_checks.get() - 2;
        assert!(new_repeated_checks < legacy_repeated_checks);

        // Same-length status replacement through the real receive path clears the cached count.
        let mut statuses = app.downloads.statuses.clone();
        statuses.insert("1001".into(), TrackOfflineStatus::NeedsOnlineKey);
        app.receive_downloads(Ok(vec![collection.clone()]), statuses);
        assert_eq!(
            app.collection_offline_status(&collection),
            CollectionOfflineStatus::Partial { ready: 1, total: 2 }
        );
        assert_eq!(app.downloads.collection_status_misses.get(), 2);
        assert_eq!(app.downloads.collection_status_track_checks.get(), 4);

        // Explicit invalidation (used by account switch/refresh hooks) handles direct status edits.
        let mut statuses = app.downloads.statuses.clone();
        statuses.insert(
            "1001".into(),
            TrackOfflineStatus::LeaseCached { expires_in_secs: 1 },
        );
        app.downloads.statuses = statuses;
        app.downloads.invalidate_collection_status_cache();
        assert_eq!(
            app.collection_offline_status(&collection),
            CollectionOfflineStatus::AllReady
        );
        assert_eq!(app.downloads.collection_status_misses.get(), 3);

        // Same-length track replacement clears through explicit invalidation as well.
        let mut changed = collection.clone();
        changed.tracks[1] = Track {
            id: "1002".into(),
            title: "Replacement".into(),
            ..Track::default()
        };
        app.downloads
            .statuses
            .insert("1002".into(), TrackOfflineStatus::NeedsOnlineKey);
        app.downloads.collections = Load::Ready(vec![changed.clone()]);
        app.downloads.invalidate_collection_status_cache();
        assert_eq!(
            app.collection_offline_status(&changed),
            CollectionOfflineStatus::Partial { ready: 1, total: 2 }
        );
    }

    #[test]
    #[ignore = "headless downloads ready-count legacy scan vs cached benchmark"]
    fn bench_downloads_collection_status_legacy_vs_cached() {
        use std::time::Instant;

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        let collections: Vec<Collection> = (0..200)
            .map(|ci| {
                let tracks: Vec<Track> = (0..20)
                    .map(|ti| Track {
                        id: format!("track-{ci}-{ti}"),
                        title: format!("Song {ti}"),
                        ..Track::default()
                    })
                    .collect();
                for track in &tracks {
                    let status = if track.id.ends_with('0') {
                        TrackOfflineStatus::Ready
                    } else {
                        TrackOfflineStatus::LeaseCached {
                            expires_in_secs: 7_200,
                        }
                    };
                    app.downloads.statuses.insert(track.id.clone(), status);
                }
                Collection {
                    pin: Pin {
                        kind: Kind::Album,
                        id: format!("alb-{ci}"),
                    },
                    title: format!("Album {ci}"),
                    artwork: None,
                    expected: tracks.len(),
                    tracks,
                }
            })
            .collect();
        app.downloads.collections = Load::Ready(collections.clone());
        app.downloads.invalidate_collection_status_cache();

        let started = Instant::now();
        let mut legacy_sum = 0usize;
        for _ in 0..20 {
            for collection in &collections {
                let ready = collection
                    .tracks
                    .iter()
                    .filter(|track| app.track_offline_status(track).available_offline())
                    .count();
                legacy_sum = legacy_sum.wrapping_add(ready);
            }
        }
        let legacy_ms = started.elapsed().as_secs_f64() * 1000.0;

        let started = Instant::now();
        let mut cached_sum = 0usize;
        for _ in 0..20 {
            for collection in &collections {
                cached_sum =
                    cached_sum.wrapping_add(match app.collection_offline_status(collection) {
                        CollectionOfflineStatus::AllReady => collection.tracks.len(),
                        CollectionOfflineStatus::Partial { ready, .. } => ready,
                        CollectionOfflineStatus::NeedsKey => 0,
                    });
            }
        }
        let cached_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(legacy_sum, cached_sum);
        assert_eq!(app.downloads.collection_status_hits.get(), 20 * 200 - 200);
        assert_eq!(app.downloads.collection_status_misses.get(), 200);
        println!(
            "downloads ready counts x20: legacy={legacy_ms:.2}ms cached={cached_ms:.2}ms checks={}",
            app.downloads.collection_status_track_checks.get()
        );
    }
}
