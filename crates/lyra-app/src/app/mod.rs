//! Lyra's state and everything that changes it. Views (in `ui/`) only read it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use lyra_core::files::StateFile;
use lyra_core::{
    Album, Artist, AudioOutputDevice, BrowseHome, DEFAULT_CROSSFADE_SECS, EqualizerSettings,
    FavoriteState, Genre, GenreDetail, Item, LoudnessSettings, Lyrics, PlaybackPref, PlayerStatus,
    Playlist, QualityPref, RadioHome, SearchResults, SearchSuggestions, Shelf, SingAlongSettings,
    SpatialMode, StreamQuality, Track, TransitionMode,
};
use rune::{AppHandle, Latest, TextEdit, WindowHandle};
use serde::{Deserialize, Serialize};

use crate::art::{ArtCache, ArtDeliveryQueue, ArtLoader};
use crate::backend::Backend;
use crate::notify::Notifier;
use crate::progress::Progress;
use crate::queue::{Queue, Start};
use crate::sort::{LibrarySort, LibraryViewCache};
use crate::tray::TrayController;
use crate::ui::add_playlist::AddPlaylistMenu;
use crate::ui::menu::{MenuTarget, OpenMenu, RowDrag};
use crate::ui::mini::MiniState;
use crate::ui::new_playlist::NewPlaylistEditor;
pub use playlist_edit::DeletePlaylistPrompt;

mod account;
mod automix;
mod autoplay;
mod catalog;
mod desktop;
pub mod downloads;
mod duplicates;
mod favorites;
mod folders;
pub(crate) mod gestures;
#[cfg(test)]
mod latency_tests;
mod links;
mod lyrics;
pub(crate) use links::on_open_url;
pub use lyrics::{Light, Piece, dot_times, pieces};
mod pins;
mod playback;
mod playlist_edit;
mod playlist_save;
mod playlists;
mod prefs;
mod profile;
mod scrobble;
mod search;
mod smart_playlists;
mod sound;
mod startup;
mod station;
pub mod support;
mod updates;
mod zoom;

pub use account::{AccountUi, DrmUi, SettingsState};
pub(crate) use catalog::has_audio_traits;
pub use desktop::FrameLaunch;
pub use duplicates::DuplicateState;
pub use playlists::{PlaylistDrag, PlaylistMenu, apply_track_order, is_favorite_songs};
pub use prefs::{
    Appearance, FullscreenLayout, PlaybarStyle, Saved, SidebarLogo, WindowFrame, load_saved,
};
pub use scrobble::{LastFmState, LastFmStatus};
pub use smart_playlists::{RulePicker, SmartPlaylistEditor, SmartRuleDraft};
pub use sound::{EqNumericDraft, EqNumericField, NamedEqPreset, TrackInfoSheet};
pub use updates::UpdateUi;
#[cfg(test)]
pub(crate) use zoom::window_min_size;
pub(crate) use zoom::{
    DEFAULT_ZOOM_PERCENT, MAX_ZOOM_PERCENT, MIN_ZOOM_PERCENT, clamp_zoom_percent, scaled_size,
};

// ── Navigation ───────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LibTab {
    #[default]
    Recent,
    Artists,
    Albums,
    Songs,
    MadeForYou,
    Playlists,
    Downloaded,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Page {
    #[default]
    Home,
    /// Charts and genre categories. Sidebar label is "New".
    Browse,
    Radio,
    Search,
    Genre(String),
    Library(LibTab),
    Album(String),
    Playlist(String),
    SmartPlaylist(String),
    Artist(String),
    Settings,
}

impl Page {
    /// A stable key for page presence transitions.
    pub fn key(&self) -> String {
        match self {
            Page::Home => "home".into(),
            Page::Browse => "browse".into(),
            Page::Radio => "radio".into(),
            Page::Search => "search".into(),
            Page::Genre(id) => format!("genre-{id}"),
            Page::Library(t) => format!("library-{t:?}"),
            Page::Album(id) => format!("album-{id}"),
            Page::Playlist(id) => format!("playlist-{id}"),
            Page::SmartPlaylist(id) => format!("smart-playlist-{id}"),
            Page::Artist(id) => format!("artist-{id}"),
            Page::Settings => "settings".into(),
        }
    }

    /// True for detail destinations opened from a parent collection or link, rather than
    /// top-level peer tabs in the sidebar.
    pub fn is_detail(&self) -> bool {
        matches!(
            self,
            Page::Genre(_)
                | Page::Album(_)
                | Page::Playlist(_)
                | Page::SmartPlaylist(_)
                | Page::Artist(_)
        )
    }
}

/// Direction of the most recent page change for restrained spatial page transitions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageTransition {
    /// Initial mount or top-level peer switch (subtle vertical settle + crossfade).
    #[default]
    Neutral,
    /// Drilling into a detail page or stepping forward in history (right-to-left glide).
    Forward,
    /// Stepping back in history (left-to-right glide).
    Backward,
}

/// What a side drawer in the main window shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Panel {
    #[default]
    None,
    Lyrics,
    Queue,
}

#[derive(Clone, Debug, Default)]
pub enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        if let Load::Ready(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn is_idle(&self) -> bool {
        matches!(self, Load::Idle)
    }
    fn from(r: lyra_core::Result<T>) -> Self {
        match r {
            Ok(v) => Load::Ready(v),
            Err(e) => Load::Failed(e.to_string()),
        }
    }
}

// ── State ────────────────────────────────────────────────────────────────────

/// Only the latest pending request may replace the active queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingPlay {
    Album {
        id: String,
        start: Start,
    },
    Playlist {
        id: String,
        start: Start,
    },
    /// The ID is unknown while creating a station from a song or artist.
    Station {
        id: Option<String>,
    },
    /// Songs `lyra` in a terminal asked for by ID, still being looked up.
    Remote(u64),
}

type AfterLoad = Box<dyn FnOnce(&mut Lyra) + Send>;

/// Severity / styling category of a transient toast notification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    #[default]
    Success,
    Error,
}

/// Optional inline action button offered inside a transient toast capsule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastAction {
    UndoDeleteSmartPlaylist,
    UndoHideDuplicates,
    /// Adds the songs a long playlist is still missing.
    AddRest,
}

/// Per-entry navigation metadata aligned with [`Lyra::back`] and [`Lyra::fwd`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HistoryMeta {
    pub(crate) hero_match: Option<String>,
    artist_preview: Option<lyra_core::Artwork>,
    pub(crate) scroll_y: f64,
    pub(crate) expanded_shelf: Option<String>,
    pub(crate) lib_artist_detail_open: bool,
    pub(crate) library_artist_id: Option<String>,
}

/// Live scroll metrics for the active page, updated from `El::chain_scroll_offset`
/// without triggering view rebuilds during 120 Hz scrolling.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LivePageScroll {
    pub(crate) seq: u64,
    pub(crate) offset_y: f64,
    pub(crate) max_y: f64,
    pub(crate) viewport_h: f32,
    /// Bottom of the current detail page's hero artwork in scroll-body coordinates
    /// (`0.0` when unknown, falling back to a per-page default).
    pub(crate) hero_bottom: f32,
    /// True once the user has directly scrolled the current `seq` (cancels pending async restore).
    pub(crate) user_scrolled: bool,
    /// True once a staged virtualised scroll jump has been queued for `seq`.
    pub(crate) stage_scroll_requested: bool,
}

/// Keeps a departing detail page mounted across one pre-paint virtualised scroll jump so
/// its `hero-art` remains in Rune's matched table until the returning card mounts at `target_y`.
#[derive(Clone, Debug)]
pub(crate) struct ReturnFlightStage {
    pub(crate) page_seq: u64,
    pub(crate) departing_page: Page,
    pub(crate) departing_hero_match: Option<String>,
    pub(crate) return_match: String,
}

/// Deferred Back/Forward scroll restoration for the active `page_seq`.
#[derive(Clone, Debug)]
pub(crate) struct PendingScrollRestore {
    pub(crate) page_seq: u64,
    pub(crate) target_y: f64,
    pub(crate) flight_stage: Option<ReturnFlightStage>,
}

/// What [`Lyra::shown`] saw before a change.
#[derive(Debug)]
pub struct Shown {
    song: Option<String>,
    /// A message is told apart by when it ends.
    toast: Option<f64>,
    /// The donation request, and how far its envelope is.
    letter: (bool, support::Stage),
    /// Incremented whenever the active page changes so async navigations animate cleanly.
    page_seq: u64,
}

/// A short notice, shown until `until` (a [`Lyra::clock`] time).
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub until: f64,
    pub action: Option<ToastAction>,
}

#[derive(Default)]
pub(super) struct PageLrus {
    pub albums: VecDeque<String>,
    pub playlists: VecDeque<String>,
    pub artists: VecDeque<String>,
    pub genres: VecDeque<String>,
    pub lib_artists: VecDeque<String>,
}

impl PageLrus {
    pub fn clear(&mut self) {
        self.albums.clear();
        self.playlists.clear();
        self.artists.clear();
        self.genres.clear();
        self.lib_artists.clear();
    }
}

/// Token base for the full-screen wash's exit completion; one session adds its id.
pub(crate) const FS_DEPARTED_TOKEN: u64 = 0x4653_5741_5348_3031;

/// One in-flight write to a library playlist and whether a reload was requested meanwhile.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlaylistWrite {
    pub(super) token: u64,
    pub(super) reload_after: bool,
}

struct PlaylistLoad {
    token: u64,
    invalidated_by_write: bool,
}

pub struct Lyra {
    pub be: Backend,
    pub handle: Option<AppHandle<Lyra>>,
    pub mpris: Option<lyra_mpris::Mpris>,
    /// Keeps the computer from suspending on its own while a song plays.
    pub keep_awake: crate::keep_awake::KeepAwake,
    lyrics_display_awake: bool,
    #[cfg(target_os = "linux")]
    lyrics_display_fallback: crate::keep_awake::KeepAwake,
    /// Headless renders run backend calls inline so snapshots are deterministic.
    pub sync: bool,
    /// Unit-test hook: capture `spawn()` completion closures so tests can drive arbitrary
    /// callback arrival orders directly against production guards.
    #[cfg(test)]
    defer_spawns: bool,
    #[cfg(test)]
    deferred_spawns: Vec<DeferredSpawn>,
    #[cfg(test)]
    deferred_spawn_log: Vec<&'static str>,
    /// Set by inline work so `poll` reports the change.
    pub dirty: bool,
    startup: startup::Snapshots,
    pub downloads: downloads::State,
    pub media_cache_gib: u32,
    pub animated_artwork_px: u32,
    pub films: crate::motion::Films,
    pub offline_mode: bool,
    pub gestures: gestures::Gestures,
    pub clock: f64,
    /// When `clock` was last set.
    clock_at: std::time::Instant,

    pub page: Page,
    pub expanded_shelf: Option<String>,
    pub back: Vec<Page>,
    pub fwd: Vec<Page>,
    /// Per-entry origin artwork, scroll offset and Library Artists detail state aligned with
    /// `back` and `fwd` so Back/Forward stay reversible through nested history and async loads.
    pub(crate) back_meta: Vec<HistoryMeta>,
    pub(crate) fwd_meta: Vec<HistoryMeta>,
    pub sidebar_open: bool,
    /// Transient overlay state when the window is narrow and the sidebar auto-collapses.
    pub sidebar_overlay: bool,
    /// `matched` id of the artwork flying into the page hero (the card that was clicked).
    pub hero_match: Option<String>,
    /// Artwork on the pressed card, available before the artist metadata arrives.
    pub artist_preview: Option<lyra_core::Artwork>,
    /// Direction of the most recent page transition.
    pub page_transition: PageTransition,
    /// Bumped only when `page` changes to a different destination.
    page_seq: u64,
    /// Live scroll metrics for the active page (zero view rebuilds while scrolling).
    pub(crate) live_scroll: Rc<Cell<LivePageScroll>>,
    /// Deferred Back/Forward scroll restoration for the active `page_seq`.
    pub(crate) pending_scroll_restore: Option<PendingScrollRestore>,
    /// Skip a shared flight for one commit when its hero is offscreen or shows a different image.
    pub(crate) suppressed_return_match: Option<(u64, String)>,
    /// The in-app "…" menu (where the system has no pop-up menu).
    pub menu: Option<OpenMenu>,
    /// Active playlist track row drag state, when reordering a user playlist.
    pub row_drag: Option<RowDrag>,
    /// Recently released playlist track row (`playlist_id`, landed index, cancelled) so it settles smoothly.
    pub row_drag_settle: Option<(String, usize, bool)>,
    pub queue_drag: Option<crate::ui::menu::QueueDrag>,
    pub track_order: BTreeMap<String, Vec<String>>,

    pub home: Load<Vec<Shelf>>,
    pub browse: Load<BrowseHome>,
    pub genres: Load<Vec<Genre>>,
    pub genre_pages: HashMap<String, Load<GenreDetail>>,
    pub albums: HashMap<String, Load<Album>>,
    pub playlists: HashMap<String, Load<Playlist>>,
    pub artists: HashMap<String, Load<Artist>>,
    /// Cached `(artist_id, album_id)` resolved from `catalog.song()` for tracks whose
    /// source endpoint (e.g. library playlists/songs) omitted catalog relationships.
    track_ids: HashMap<String, (Option<String>, Option<String>)>,
    /// Apple Music links that arrived while startup was still restoring the account.
    pub(super) links_ready: bool,
    pub(super) pending_apple_links: VecDeque<crate::links::AppleMusicLink>,
    /// Song named by an album `?i=` or song link, highlighted in its album track row.
    pub(crate) linked_album_song: Option<String>,
    /// The highlighted linked song still needs its virtual row revealed and focused once the
    /// album has loaded and the window is rendering.
    pub(crate) linked_album_reveal: bool,
    /// Bumped when a link starts and on ordinary navigation, cancelling stale song lookups.
    link_seq: u64,
    #[cfg(test)]
    pub(super) link_window_restores: u32,
    /// Bumped on every navigation so an in-flight track→artist/album lookup cannot hijack a newer page.
    nav_seq: u64,
    lib_artist_nav_seq: u64,
    pub(super) lrus: PageLrus,
    pub lib_albums: Load<Vec<Album>>,
    pub lib_songs: Load<Vec<Track>>,
    pub lib_playlists: Load<Vec<Playlist>>,
    pub lib_artists: Load<Vec<Artist>>,
    pub lib_artist_detail: HashMap<String, Load<Artist>>,
    /// Fallback catalog artist IDs resolved via name search (kept separate from verified
    /// `Artist::catalog_id` relationships so verified data always takes precedence).
    pub(super) lib_artist_search_ids: HashMap<String, String>,
    pub library_artist_id: Option<String>,
    /// On narrow (`< 720 px`) Library Artists layouts, true once the user taps an artist to view
    /// their detail instead of the artist list.
    pub lib_artist_detail_open: bool,
    pub made_for_you: Load<Vec<Playlist>>,
    /// What the user plays most, shown under the Made for You mixes. Empty until loaded or
    /// when Apple has none.
    pub heavy_rotation: Vec<Item>,
    pub album_filter: TextEdit,
    pub song_filter: TextEdit,
    pub artist_filter: TextEdit,
    pub playlist_filter: TextEdit,
    pub playlists_filter: TextEdit,
    pub sort_menu: Option<LibTab>,
    pub playlist_sort_open: bool,
    pub library_sort: LibrarySort,
    pub(crate) lib_view_cache: RefCell<LibraryViewCache>,
    pub(crate) playlist_order_cache: RefCell<playlists::PlaylistOrderCache>,
    pub pinned_playlists: Vec<String>,
    /// Signed-in account photo, display name and subscription details.
    pub account_profile: Load<lyra_core::AccountProfile>,
    account_profile_seq: u64,
    account_avatar_epoch: u64,
    pub(super) account_avatar_keys: HashSet<String>,
    pub account_profile_revision: u64,
    /// Read-only nested Apple Music playlist folders, or a flat fallback when unavailable.
    pub playlist_folders: Load<Vec<lyra_core::PlaylistFolder>>,
    pub open_playlist_folders: HashSet<String>,
    playlist_folder_seq: u64,
    folder_hydration: Option<(u64, u64, u64)>,
    playlist_folder_revision: u64,
    /// `positionUUID` for each pinned playlist, used to move pins on the account.
    pub(super) playlist_pin_positions: HashMap<String, String>,
    /// Playlists this session already ensured are linked to their catalog counterpart.
    catalog_linked_playlists: HashSet<String>,
    playlist_pin_pending: Option<pins::PendingPlaylistPin>,
    playlist_pin_seq: u64,
    pin_hydrate_seq: u64,
    pin_hydration: Option<(u64, u64, u64)>,
    /// Resolved `i.*` library IDs pinned on the signed-in account.
    pub song_pins: HashSet<String>,
    pub(super) song_pin_pending: HashMap<String, u64>,
    song_pin_seq: u64,
    /// Bumped whenever visible pin state changes so the Rune view invalidates.
    pub pin_revision: u64,
    pub playlist_order: Vec<String>,
    pub playlist_menu: Option<PlaylistMenu>,
    pub playlist_drag: Option<PlaylistDrag>,
    /// Per-playlist mutation tokens; a second edit waits until the current one finishes.
    pub(super) playlist_write_pending: HashMap<String, PlaylistWrite>,
    playlist_write_seq: u64,
    /// Only the latest in-flight fetch per playlist can update the page.
    playlist_loads: HashMap<String, PlaylistLoad>,
    playlist_load_seq: u64,
    /// Albums whose page 1 is already visible while extra track pages (>100 tracks) are loading.
    album_loading_more: HashSet<String>,
    /// Latest progressive album request per album; only its summary/details may update state.
    album_loads: HashMap<String, u64>,
    album_load_seq: u64,
    /// Explicit delete confirmation sheet, when it is open.
    pub delete_playlist_prompt: Option<DeletePlaylistPrompt>,
    /// The new-playlist sheet, when it is open.
    pub new_playlist: Option<NewPlaylistEditor>,
    /// The Add to Playlist menu, when it is open.
    pub add_playlist: Option<AddPlaylistMenu>,
    playlist_seq: u64,
    /// Playlists created this session. A library refresh keeps them if Apple has
    /// not listed the new resource yet.
    session_playlists: Vec<Playlist>,
    /// Rule-based local Smart Playlists (starter presets + user-created).
    pub smart_playlists: Vec<crate::smart_playlist::SmartPlaylist>,
    /// Open Smart Playlist rule-builder modal sheet, if any.
    pub smart_playlist_editor: Option<SmartPlaylistEditor>,
    /// True while exporting a Smart Playlist to Apple Music (prevents duplicate double-click exports).
    pub export_busy: bool,
    /// The one the last message was about comes last.
    unfinished_playlists: Vec<playlist_save::Unfinished>,
    /// Most recently deleted Smart Playlist `(original_index, playlist)` for Undo support.
    pub last_deleted_smart_playlist: Option<(usize, crate::smart_playlist::SmartPlaylist)>,
    pub(crate) smart_playlist_cache: RefCell<smart_playlists::SmartPlaylistEvalCache>,
    smart_playlist_file: StateFile,
    smart_playlist_seq: u64,
    pub recent: Load<Vec<Item>>,
    pub radio: Load<RadioHome>,
    /// Identifies requests even when the same station is opened twice.
    station_seq: u64,
    pub listening_history: bool,
    pub lastfm: LastFmState,
    play_tracker: lyra_core::play::PlayTracker,
    pub play_stats: crate::play_stats::PlayStats,
    /// Catalog track IDs known to be popular (from artist top songs and top-songs charts).
    pub(super) popular_track_ids: HashSet<String>,
    /// Normalized `(title, artist)` keys of known popular tracks for cross-edition matching.
    pub(super) popular_track_keys: HashSet<(String, String)>,
    /// Artist IDs whose popular tracks have already been loaded or requested.
    pub(super) popular_artists_fetched: HashSet<String>,
    #[cfg(feature = "real")]
    history: Option<lyra_apple::activity::History>,
    home_request: u64,
    pub autoplay: bool,
    pub recommendations: autoplay::Recommendations,
    pub recommender: crate::recommend::Recommender,
    /// Why a station did not start, shown on Radio and the playbar.
    pub station_notice: Option<String>,
    pub pending_play: Option<PendingPlay>,
    /// What to do with albums and playlists once they are loaded.
    after_load: Vec<(MenuTarget, AfterLoad)>,
    /// Counts what replaces or clears the queue, so songs asked for earlier are not added after.
    pub queue_seq: u64,

    pub query: TextEdit,
    pub recent_searches: Vec<String>,
    pub suggestions: SearchSuggestions,
    pub results: Load<SearchResults>,
    /// Changes whenever new catalog results are installed, including for the same query.
    pub(crate) catalog_search_results_generation: u64,
    pub results_for: String,
    artist_load: Option<catalog::ArtistLoad>,
    pub suggest: Latest<(u64, String, Result<SearchSuggestions, String>)>,
    pub searcher: search::LiveSearch,
    pub search_focused: bool,
    /// Optional floating suggestions dialog while typing (persisted in Settings; off by default).
    pub search_suggestions_popup: bool,
    pub suggestions_dismissed: bool,
    /// Highlighted row index inside the open suggestions dialog (terms first, then top hits).
    pub suggestion_cursor: Option<usize>,
    /// Active corpus on the Search page (Apple Music catalog vs instant local Library).
    pub search_scope: crate::search::SearchScope,
    /// Active category filter on the Search results page.
    pub search_filter: crate::search::SearchFilter,
    pub(crate) visible_search_artwork: HashSet<String>,
    pub(crate) top_result_artwork: HashSet<String>,
    /// Covers with visible endpoints during this layout change. Navigation keeps its own matches.
    pub(crate) artwork_flights: Option<HashSet<String>>,
    pub(super) search_cache: VecDeque<(String, SearchResults)>,
    pub(super) suggest_cache: VecDeque<(String, SearchSuggestions)>,
    search_eval_cache: RefCell<search::SearchEvalCache>,

    pub queue: Queue,
    pub now: Option<Track>,
    pub status: PlayerStatus,
    pub quality: Option<StreamQuality>,
    pub pref: QualityPref,
    pub dolby_atmos: bool,
    pub atmos_spatial_only: bool,
    pub spatial_audio: SpatialMode,
    pub apple_binaural: bool,
    pub progress: Progress,
    /// The AutoMix overlap being heard, while it lasts.
    pub mix: Option<crate::automix::Mix>,
    /// The status poll in flight left before the overlap was cut short.
    mix_stale: bool,
    pub volume: f32,
    /// The last volume that was not silent, which unmuting goes back to.
    pub unmuted_volume: f32,
    pub output_picker_open: bool,
    pub quality_popover_open: bool,
    /// Sing-Along and text options of the lyrics view.
    pub lyrics_options_open: bool,
    /// The UPI code for donations, over Settings or in the request below.
    pub upi_open: bool,
    support: support::Request,
    pub font_menu: Option<crate::ui::font_menu::FontMenu>,
    /// The play (`play_seq`) that was opened before the sound quality changed, while it is paused.
    old_sound: Option<u64>,
    pub output_devices: Load<Vec<AudioOutputDevice>>,
    /// The newest request for that list.
    outputs_seq: u64,
    pub output_device: Option<String>,
    pub output_error: Option<String>,
    /// Counts the outputs chosen, so that a slow one doesn't replace a later choice.
    output_choice: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The play (`play_seq`) that is being moved to another output.
    switching_output: Option<u64>,
    /// The play that ended because an output failed, or 0. Written by the switches themselves, so
    /// the last one to report knows about all of them.
    output_lost: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub eq_open: bool,
    pub eq_preset_menu_open: bool,
    pub eq_drag: Option<(f32, f32, bool)>,
    /// Selected row in the parametric filter editor.
    pub eq_param_selected: usize,
    /// Inline status of the last profile import: `(message, is_error)`.
    pub eq_profile_notice: Option<(String, bool)>,
    /// Name typed in the parametric equalizer's named-preset field.
    pub eq_preset_name: String,
    /// Owned Rune model backing the named-preset name field.
    pub eq_preset_name_input: TextEdit,
    /// In-progress inline edit of one parametric filter numeric cell.
    pub eq_numeric_draft: Option<EqNumericDraft>,
    /// User-saved named parametric equalizer presets.
    pub eq_named_presets: Vec<NamedEqPreset>,
    pub equalizer: EqualizerSettings,
    /// Serializes and sequences live equalizer updates so delayed workers cannot overwrite newer
    /// ones.
    eq_dispatch: std::sync::Arc<sound::EqDispatch>,
    pub transition_mode: TransitionMode,
    pub bit_perfect: bool,
    pub loudness_norm: LoudnessSettings,
    pub sing_along: SingAlongSettings,
    pub vocals_live: crate::ui::lyrics_options::VocalsLive,
    /// Last configured crossfade duration (retained when switching temporarily to Gapless/AutoMix).
    pub crossfade_secs: f32,
    /// Last configured album-preservation flag for Crossfade mode.
    pub crossfade_preserve_albums: bool,
    /// Song "Get Info" sheet. Holds the track, including its composer credit.
    pub info_sheet: Option<TrackInfoSheet>,
    /// Duplicate Finder modal state, when open.
    pub duplicates: Option<DuplicateState>,
    /// Hidden Library Songs duplicate identifiers persisted to `~/.local/state/lyra/hidden-duplicates.json`.
    pub hidden_duplicates: crate::duplicates::HiddenDuplicates,
    /// Keys hidden in the most recent `hide_selected_duplicates` action (for Undo).
    pub last_hidden_duplicates: Option<Vec<String>>,
    /// Exact store snapshot and removed tracks for `undo_hide_duplicates`.
    pub(super) last_hidden_undo: Option<(
        crate::duplicates::HiddenDuplicatesStore,
        Vec<(usize, Track)>,
    )>,
    pub fullscreen: bool,
    /// The open cover flight must finish before fullscreen requests a larger texture.
    pub(crate) fullscreen_detail_at: Option<f64>,
    /// True once the opening wash fully covers the page, or before any interactive open.
    pub(crate) fullscreen_covered: bool,
    /// True once the opening cover flight has landed, so glass blurs again.
    pub(crate) fullscreen_landed: bool,
    /// True once a closing wash has completely gone, so the shell can rise again.
    pub(crate) fullscreen_departed: bool,
    /// Identifies one interactive full-screen session for its exit completion token.
    pub(crate) fullscreen_session: u64,
    /// Fallback deadline if an animation completion is cancelled, such as a hidden window.
    pub(crate) fullscreen_fallback_at: f64,
    /// Last frame's fullscreen state, to arm the closing fallback.
    pub(crate) fullscreen_was_open: bool,
    /// Headless scene: draw every focus ring so the accent stroke can be checked on glass.
    pub focus_preview: bool,
    /// Ctrl/Cmd+L asked to reveal the playing song. Stays set until its row exists.
    pub reveal_current: bool,
    pub fs_panel: Panel,
    pub panel: Panel,
    pub lyrics: HashMap<String, Load<Lyrics>>,
    /// Least recently played lyric ids. The cap evicts from the front.
    lyric_order: VecDeque<String>,
    pub lyric_line: Option<usize>,
    /// The moment in the lyrics that is drawn. It stands still while nothing in them changes, so
    /// the view isn't rebuilt. `None` with no synced lyrics on screen.
    pub lyric_fill_ms: Option<f64>,
    /// Set when the active line moved and the scroller has not caught up yet.
    lyric_scroll_pending: bool,
    lyric_glide: Option<lyrics::Glide>,
    /// True after a tick that saw a hand-scroll hold, so the next quiet tick follows again.
    lyric_was_held: bool,
    /// Full-screen lyric viewport, in points, from its layout. Zero until it has been laid out.
    fs_lyric_w: f32,
    fs_lyric_h: f32,
    /// Isolated subtree holding the full-screen / square MiniPlayer lyric column, so lyric
    /// clock ticks splice only those lines instead of rebuilding the whole window.
    pub(crate) lyric_big_region: rune::RetainedRegion,
    /// Isolated subtree holding the inspector / strip drawer lyric column.
    pub(crate) lyric_drawer_region: rune::RetainedRegion,
    /// Last window size seen in `ui::view`, in logical points.
    pub(crate) window_size: std::cell::Cell<(f32, f32)>,
    /// Last device scale seen in `ui::view`.
    pub(crate) ui_scale: std::cell::Cell<f32>,
    /// Last interface language revision seen in `ui::view`.
    pub(crate) window_language: std::cell::Cell<u64>,
    /// Effective OS Reduce Motion preference last reported by Rune to `ui::view`. Stored so
    /// app-level motion gates and workflows outside a commit honor the same preference.
    pub(crate) system_reduced_motion: std::cell::Cell<bool>,
    /// The large lyrics layout still needs measuring before Now Playing opens.
    pub(crate) lyrics_prep: std::cell::Cell<bool>,
    /// Drawer / MiniPlayer lyric viewport width & height, in logical points, from its layout.
    drawer_lyric_w: f32,
    drawer_lyric_h: f32,
    /// Last laid-out marquee title viewport widths, indexed by [`crate::ui::marquee::Slot`].
    pub(crate) marquee_widths: [f32; 4],
    pub lyric_hand: crate::ui::lyrics::HandScroll,
    pub art: ArtCache,
    pub(crate) sidebar_art: Cell<Option<crate::ui::SidebarArt>>,
    pub(crate) folder_browser_cache: RefCell<Option<crate::ui::library::FolderBrowserCache>>,
    pub(crate) add_menu_cache: RefCell<Option<crate::ui::add_playlist::AddMenuCache>>,
    pub(super) art_loader: ArtLoader,
    /// Covers that finished loading since the last poll.
    pub(super) art_queue: ArtDeliveryQueue,
    status_in_flight: bool,
    status_wake: bool,
    last_status: f64,
    ended_handled: bool,
    /// Bumped by every seek, so only the newest one reports a failure.
    seek_seq: u64,
    /// Changes with every seek, pause and resume: older status answers are out of date.
    transport_seq: u64,
    /// Where the current song was last reopened after its stream died, in milliseconds.
    reopened_at: Option<f64>,
    /// The output was refused or lost, and only the user may start the song shown. The player may
    /// still have another one, so what it reports until then does not count.
    awaits_play: bool,
    /// The last song was given up on, and none has played since.
    gave_up: bool,
    play_seq: u64,
    /// The play (`play_seq`) that the player has yet to answer.
    opening: Option<u64>,
    /// Whether the user last pressed Pause, rather than anything that plays.
    wants_pause: bool,
    /// The last press of Play in a song that the player has yet to answer: its play (`play_seq`)
    /// and what [`lyra_core::Playback::want_paused`] gave for it.
    resuming: Option<(u64, u64)>,
    /// Baseline engine `PlayerStatus::transition_seq` observed for the active play
    /// (`None` until the first `Playing`/`Paused` poll establishes the engine's monotonic counter).
    last_transition_seq: Option<u64>,
    /// Track IDs prefetched during the active song (used to reconcile late queue edits).
    last_prefetched_ids: Vec<String>,
    /// Bumped when the Apple account changes. In-flight catalog calls carry the old
    /// value and their results are dropped.
    catalog_gen: u64,
    /// Session expiry is applied once. A following 401 must not sign out again.
    session_expired: bool,
    /// A web page to open in the browser at the next frame.
    pub open_link: Option<String>,
    station_retry: station::Retry,
    /// Consecutive `status()` failures for the current `play_seq`.
    status_failures: u8,
    /// Only retry AAC that opened before the saved lossless session was ready.
    lossless_upgrade_pending: bool,

    /// Catalog song ids marked favourite in this session. The public favorites API
    /// has no read call, so this starts empty and only tracks toggles.
    pub favorites: HashSet<String>,
    /// Those of them that were chosen here and that Apple's playlist did not have yet, with the
    /// `clock` they were chosen at.
    favorited_here: HashMap<String, f64>,
    /// The same while the library's list has no mark for Favorite Songs, with the IDs of the
    /// playlists that had them.
    favorited_unsure: HashMap<String, (f64, HashSet<String>)>,
    /// The IDs of the playlists that `favorites` came from.
    favorites_from: HashSet<String>,
    /// The IDs of library playlists that are older than the last refresh. The one that the new
    /// list marks as Favorite Songs is loaded again.
    favorites_stale: HashSet<String>,
    /// Known per-ID rating states from hydration and successful toggles (`Unknown` is omitted).
    favorite_states: HashMap<String, FavoriteState>,
    /// In-flight song favourite mutations: key -> (operation sequence, optimistic state).
    favorite_pending: HashMap<String, (u64, FavoriteState)>,
    favorite_seq: u64,
    favorite_hydrate_seq: u64,
    /// Latest hydration request token for each individual song ID.
    favorite_hydrate_ids: HashMap<String, u64>,
    /// Invalidates every in-flight hydration on account changes or refreshes.
    favorite_hydrate_epoch: u64,
    /// A complete Favorite Songs playlist makes all remaining unmarked songs explicitly false.
    favorites_catalog_complete: bool,
    /// Recent local un-favourites, like `favorited_here`, so a lagging playlist cannot restore them.
    unfavorited_here: HashMap<String, f64>,
    /// Songs with an in-flight Suggest Less request.
    suggest_less_pending: HashSet<String>,
    /// In-flight artist favourite mutations keyed by catalog artist ID.
    artist_favorite_pending: HashMap<String, u64>,
    /// Recent optimistic/confirmed artist state keyed by catalog artist ID.
    artist_favorite_overrides: HashMap<String, (FavoriteState, f64)>,
    artist_favorite_seq: u64,
    /// Resources added this session (`album:id`, `song:id`, …). Combined with
    /// each model's `in_library` flag, which comes from `include=library`.
    pub library_added: HashSet<String>,
    /// Bumped when a library list is refreshed so an older fetch cannot overwrite it.
    library_epoch: u64,
    /// Latest startup fetch request per list; a slower older answer cannot overwrite it.
    pub(super) startup_loads: HashMap<&'static str, u64>,
    startup_load_seq: u64,
    /// Transient "Link copied" notice. `until` is a `clock` timestamp.
    pub toast: Option<Toast>,
    pub settings: SettingsState,
    pub reduce_motion: bool,
    pub limit_ambient_fps: bool,
    pub reduce_transparency: bool,
    pub appearance: Appearance,
    pub custom_theme: Option<String>,
    pub available_themes: Vec<crate::custom_theme::CustomTheme>,
    pub accent: crate::theme::Accent,
    pub accent_hex_input: TextEdit,
    pub accent_hex_error: Option<String>,
    pub sidebar_logo: SidebarLogo,
    pub playbar_style: PlaybarStyle,
    /// The style whose controls the play bar last mounted.
    pub(crate) mounted_playbar_style: Option<PlaybarStyle>,
    pub fullscreen_layout: FullscreenLayout,
    pub lyrics_font: crate::theme::LyricsFont,
    pub lyrics_size: crate::theme::LyricsSize,
    pub lyrics_weight: crate::theme::LyricsWeight,
    pub lyrics_pronunciation: bool,
    pub lyrics_translation: bool,
    pub interface_font: crate::theme::InterfaceFont,
    /// Font name typed in Settings, used for the interface or for lyrics.
    pub custom_font_input: TextEdit,
    pub custom_font_error: Option<String>,
    /// Custom font families registered at runtime from `~/.config/lyra/fonts/`.
    pub custom_font_families: Vec<&'static str>,
    /// Most recently applied custom lyrics font (kept in quick-cycle rotation).
    pub last_custom_lyrics_font: Option<&'static str>,
    pub(crate) custom_fonts_loaded: bool,
    pub saved: Saved,
    /// Earliest `clock` time to flush coalesced prefs changes (`None` when clean).
    pub(super) prefs_save_at: Option<f64>,
    /// The window's current frame, as `Saved::window`.
    pub window: Option<(i32, i32, u32, u32, bool)>,
    /// Client-minus-outer physical pixel offset (used when restoring from MiniPlayer).
    pub(crate) window_border_offset: Option<(i32, i32)>,
    /// Display scale factor where `window` was recorded (for macOS/mixed-DPI restore).
    pub(crate) window_scale: Option<f32>,
    /// Re-apply maximized state once the post-MiniPlayer `set_window_frame` lands.
    pub(crate) pending_maximize: bool,
    /// Native window handle for runtime window-level changes (always-on-top).
    pub window_handle: Option<WindowHandle>,
    /// Whether Lyra's window currently has focus (suppresses track-change notifications).
    pub window_focused: bool,
    /// Whether the host reports the window visible (not minimized, hidden or fully covered).
    pub window_visible: bool,
    /// Interface zoom percentage, 80–200 (100 default), persisted in saved preferences.
    pub zoom_percent: u16,
    /// Logical work area of the display the window currently occupies, once known.
    pub(crate) window_work_area: Option<(f32, f32)>,
    /// Last minimum size requested from the host, so polls avoid duplicate limit updates.
    pub(crate) window_min_applied: Option<(f32, f32)>,
    /// Compact MiniPlayer state (square artwork or strip, always-on-top, drawer).
    pub mini: MiniState,
    /// Desktop track-change notifications toggle (off by default).
    pub notifications: bool,
    pub discord_presence: bool,
    discord: crate::discord::Presence,
    notifier: Notifier,
    last_notified_track: Option<String>,
    last_window_title: String,
    tray: Option<TrayController>,
    /// Software Update: the latest release and any install in progress.
    pub update: updates::UpdateState,
    /// Check GitHub for a newer Lyra at launch and twice a day.
    pub auto_update_check: bool,
    /// Settings choice: who draws the window frame (next launch).
    pub window_frame: WindowFrame,
    /// How the window asked for its frame when it opened (the frame can't change while open).
    pub frame_launch: FrameLaunch,
    /// Headless scenes only: draw as if Rune had drawn its own frame with this much room for its
    /// caption buttons at the trailing edge (`ui::view`).
    pub frame_preview: Option<f32>,
    /// The Breeze window button under the pointer.
    pub caption_hover: Option<crate::ui::caption::CaptionButton>,
    /// How far the page has scrolled content up under the top bar, 0 to 1 over its first
    /// points: the window buttons' backdrop follows it (`ui::caption`).
    pub scroll_shade: rune::Live<f32>,
    pub artist_scroll: crate::ui::artist::ArtistScroll,
}

#[derive(Default)]
pub(crate) struct CustomFontScan {
    families: Vec<String>,
    skipped: usize,
    had_dir: bool,
    #[cfg(test)]
    worker: Option<std::thread::ThreadId>,
}

pub(crate) enum CustomFontScanJob {
    Running(std::thread::JoinHandle<CustomFontScan>),
    Ready(CustomFontScan),
}

impl CustomFontScanJob {
    pub(crate) fn finish(self) -> CustomFontScan {
        match self {
            Self::Running(handle) => handle.join().unwrap_or_else(|_| {
                log::warn!("custom font loader panicked");
                CustomFontScan::default()
            }),
            Self::Ready(scan) => scan,
        }
    }
}

fn scan_custom_fonts(dir: Option<std::path::PathBuf>, ensure: bool) -> CustomFontScan {
    let Some(dir) = dir else {
        return CustomFontScan::default();
    };
    if ensure {
        let _ = crate::custom_fonts::ensure_fonts_dir(&dir);
    }
    let (files, skipped) = crate::custom_fonts::read_custom_font_files(&dir);
    let mut families: Vec<String> = Vec::new();
    for (_name, bytes) in files {
        for family in rune::text::add_font(bytes) {
            if !families.contains(&family) {
                families.push(family);
            }
        }
    }
    CustomFontScan {
        families,
        skipped,
        had_dir: true,
        #[cfg(test)]
        worker: Some(std::thread::current().id()),
    }
}

/// Starts reading and registering custom font files on a worker. The caller waits for the job
/// before the first frame so saved font choices paint without a fallback flash.
pub(crate) fn spawn_custom_font_scan(
    dir: Option<std::path::PathBuf>,
    ensure: bool,
) -> CustomFontScanJob {
    let Some(worker_dir) = dir.clone() else {
        return CustomFontScanJob::Ready(CustomFontScan::default());
    };
    match std::thread::Builder::new()
        .name("custom fonts".into())
        .spawn(move || scan_custom_fonts(Some(worker_dir), ensure))
    {
        Ok(handle) => CustomFontScanJob::Running(handle),
        Err(err) => {
            log::warn!("could not start custom font loader: {err}");
            CustomFontScanJob::Ready(scan_custom_fonts(dir, ensure))
        }
    }
}

/// Writes what `file` has queued on a worker. Closing Lyra writes it too, if the worker didn't.
fn write_queued(name: &'static str, file: StateFile) {
    let spawned = rune::task::spawn(name, move || {
        if let Err(err) = file.write_queued() {
            log::warn!("could not {name}: {err}");
        }
    });
    if let Err(err) = spawned {
        log::warn!("could not start to {name}: {err}");
    }
}

impl Lyra {
    /// A folder or pin snapshot belongs to one catalog, library and refresh cycle.
    fn library_hydration_key(&self) -> (u64, u64, u64) {
        (
            self.catalog_gen,
            self.library_epoch,
            self.favorite_hydrate_epoch,
        )
    }

    pub fn new(be: Backend, mut saved: Saved) -> Self {
        // Catalog retries sleep. This constructor runs on the UI thread.
        #[cfg(feature = "real")]
        lyra_apple::forbid_retries_on_this_thread();
        // Server-backed playlist pins belong to the signed-in account. Never show or keep a
        // previous session's saved pins before hydration, even if hydration later fails.
        if be.catalog.supports_library_pins() {
            saved.pinned_playlists.clear();
        }
        let startup = startup::Snapshots::new(!be.mock);
        let mut loaded = startup.load_all();
        if let (Load::Ready(playlists), Load::Ready(recent)) =
            (&loaded.playlists, &mut loaded.recent)
        {
            let ids: HashSet<&str> = playlists
                .iter()
                .map(|playlist| playlist.id.as_str())
                .collect();
            let before = recent.len();
            recent.retain(|item| {
                !matches!(item, Item::Playlist(playlist) if !ids.contains(playlist.id.as_str()))
            });
            if recent.len() != before {
                startup.update::<Vec<Item>>("recent", |snapshot| {
                    snapshot.retain(|item| {
                        !matches!(
                            item,
                            Item::Playlist(playlist) if !ids.contains(playlist.id.as_str())
                        )
                    });
                });
            }
        }
        let mut hidden_duplicates = if be.mock || rune::is_headless() {
            crate::duplicates::HiddenDuplicates::in_memory()
        } else {
            crate::duplicates::HiddenDuplicates::load_default()
        };
        if let Load::Ready(songs) = &mut loaded.songs
            && !hidden_duplicates.is_empty()
        {
            let current = std::mem::take(songs);
            *songs = hidden_duplicates.filter_and_stash(current);
        }
        let recommender = if be.mock || rune::is_headless() {
            crate::recommend::Recommender::in_memory()
        } else {
            crate::recommend::Recommender::load_default()
        };
        let play_stats = if be.mock || rune::is_headless() {
            crate::play_stats::PlayStats::in_memory()
        } else {
            crate::play_stats::PlayStats::load_default()
        };
        let (smart_playlists, smart_playlist_file) = crate::smart_playlist::load(
            (!be.mock && !rune::is_headless())
                .then(crate::smart_playlist::default_path)
                .flatten(),
        );
        let transition_mode = saved.transition_mode.normalized();
        let loudness_norm = saved.loudness_norm.normalized();
        let sing_along = saved.sing_along.normalized();
        let (crossfade_secs, crossfade_preserve_albums) = match transition_mode {
            TransitionMode::Crossfade {
                secs,
                preserve_albums,
            } => (secs, preserve_albums),
            _ => (DEFAULT_CROSSFADE_SECS, true),
        };
        let available_themes = crate::custom_theme::load_all_themes();
        let accent_hex_initial = match saved.accent {
            crate::theme::Accent::Custom(rgb) => crate::theme::format_accent_hex(rgb),
            _ => String::new(),
        };
        Lyra {
            home: loaded.home,
            lib_albums: loaded.albums,
            lib_songs: loaded.songs,
            lib_playlists: loaded.playlists,
            lib_artists: loaded.artists,
            made_for_you: loaded.made_for_you,
            heavy_rotation: loaded.heavy_rotation,
            recent: loaded.recent,
            startup,
            listening_history: saved.listening_history,
            lastfm: LastFmState::new(saved.scrobble_enabled),
            play_tracker: Default::default(),
            play_stats,
            popular_track_ids: HashSet::new(),
            popular_track_keys: HashSet::new(),
            popular_artists_fetched: HashSet::new(),
            #[cfg(feature = "real")]
            history: be.history(),
            home_request: 0,
            be,
            handle: None,
            mpris: None,
            keep_awake: Default::default(),
            lyrics_display_awake: false,
            #[cfg(target_os = "linux")]
            lyrics_display_fallback: crate::keep_awake::display_fallback(),
            sync: false,
            #[cfg(test)]
            defer_spawns: false,
            #[cfg(test)]
            deferred_spawns: Vec::new(),
            #[cfg(test)]
            deferred_spawn_log: Vec::new(),
            dirty: false,
            downloads: downloads::State::default(),
            media_cache_gib: saved.media_cache_gib,
            animated_artwork_px: saved.animated_artwork_px,
            films: Default::default(),
            offline_mode: saved.offline_mode,
            gestures: gestures::Gestures::default(),
            clock: 0.0,
            clock_at: std::time::Instant::now(),
            page: saved.page.clone(),
            expanded_shelf: None,
            back: Vec::new(),
            fwd: Vec::new(),
            back_meta: Vec::new(),
            fwd_meta: Vec::new(),
            sidebar_open: saved.sidebar_open,
            sidebar_overlay: false,
            hero_match: None,
            artist_preview: None,
            page_transition: PageTransition::Neutral,
            page_seq: 0,
            live_scroll: Rc::new(Cell::new(LivePageScroll::default())),
            pending_scroll_restore: None,
            suppressed_return_match: None,
            menu: None,
            row_drag: None,
            row_drag_settle: None,
            queue_drag: None,
            track_order: saved.track_order.clone(),
            browse: Load::Idle,
            genres: Load::Idle,
            genre_pages: HashMap::new(),
            albums: HashMap::new(),
            playlists: HashMap::new(),
            artists: HashMap::new(),
            track_ids: HashMap::new(),
            links_ready: false,
            pending_apple_links: VecDeque::new(),
            linked_album_song: None,
            linked_album_reveal: false,
            link_seq: 0,
            #[cfg(test)]
            link_window_restores: 0,
            nav_seq: 0,
            lib_artist_nav_seq: 0,
            lrus: PageLrus::default(),
            lib_artist_detail: HashMap::new(),
            lib_artist_search_ids: HashMap::new(),
            library_artist_id: None,
            lib_artist_detail_open: false,
            album_filter: TextEdit::new(""),
            song_filter: TextEdit::new(""),
            artist_filter: TextEdit::new(""),
            playlist_filter: TextEdit::new(""),
            playlists_filter: TextEdit::new(""),
            sort_menu: None,
            playlist_sort_open: false,
            library_sort: saved.library_sort,
            lib_view_cache: RefCell::new(LibraryViewCache::default()),
            playlist_order_cache: RefCell::new(playlists::PlaylistOrderCache::default()),
            pinned_playlists: saved.pinned_playlists.clone(),
            account_profile: Load::Idle,
            account_profile_seq: 0,
            account_avatar_epoch: 0,
            account_avatar_keys: HashSet::new(),
            account_profile_revision: 0,
            playlist_folders: Load::Idle,
            open_playlist_folders: HashSet::new(),
            playlist_folder_seq: 0,
            folder_hydration: None,
            playlist_folder_revision: 0,
            playlist_pin_positions: HashMap::new(),
            catalog_linked_playlists: HashSet::new(),
            playlist_pin_pending: None,
            playlist_pin_seq: 0,
            pin_hydrate_seq: 0,
            pin_hydration: None,
            song_pins: HashSet::new(),
            song_pin_pending: HashMap::new(),
            song_pin_seq: 0,
            pin_revision: 0,
            playlist_order: saved.playlist_order.clone(),
            playlist_menu: None,
            playlist_drag: None,
            playlist_write_pending: HashMap::new(),
            playlist_write_seq: 0,
            playlist_loads: HashMap::new(),
            playlist_load_seq: 0,
            album_loading_more: HashSet::new(),
            album_loads: HashMap::new(),
            album_load_seq: 0,
            delete_playlist_prompt: None,
            new_playlist: None,
            add_playlist: None,
            playlist_seq: 0,
            session_playlists: Vec::new(),
            smart_playlists,
            smart_playlist_editor: None,
            export_busy: false,
            unfinished_playlists: Vec::new(),
            last_deleted_smart_playlist: None,
            smart_playlist_cache: RefCell::new(smart_playlists::SmartPlaylistEvalCache::default()),
            smart_playlist_file,
            smart_playlist_seq: 0,
            radio: Load::Idle,
            station_seq: 0,
            autoplay: saved.autoplay,
            recommendations: Default::default(),
            recommender,
            station_notice: None,
            pending_play: None,
            after_load: Vec::new(),
            queue_seq: 0,
            query: TextEdit::new(""),
            recent_searches: saved.recent_searches.clone(),
            suggestions: SearchSuggestions::default(),
            results: Load::Idle,
            catalog_search_results_generation: 0,
            results_for: String::new(),
            artist_load: None,
            suggest: Latest::default().debounce(Duration::from_millis(75)),
            searcher: search::LiveSearch::default(),
            search_focused: false,
            search_suggestions_popup: saved.search_suggestions_popup,
            suggestions_dismissed: false,
            suggestion_cursor: None,
            search_scope: crate::search::SearchScope::AppleMusic,
            search_filter: crate::search::SearchFilter::All,
            visible_search_artwork: HashSet::new(),
            top_result_artwork: HashSet::new(),
            artwork_flights: None,
            search_cache: VecDeque::new(),
            suggest_cache: VecDeque::new(),
            search_eval_cache: RefCell::new(search::SearchEvalCache::default()),
            queue: Queue::default(),
            now: None,
            status: PlayerStatus::default(),
            quality: None,
            pref: saved.quality,
            dolby_atmos: saved.dolby_atmos,
            atmos_spatial_only: saved.atmos_spatial_only,
            spatial_audio: saved.spatial_audio,
            apple_binaural: saved.apple_binaural,
            progress: Progress::default(),
            mix: None,
            mix_stale: false,
            volume: saved.volume.clamp(0.0, 1.0),
            unmuted_volume: [saved.volume, saved.unmuted_volume]
                .into_iter()
                .find(|v| *v > 0.0)
                .unwrap_or(0.8),
            output_picker_open: false,
            quality_popover_open: false,
            lyrics_options_open: false,
            upi_open: false,
            support: support::Request::new(&saved, support::now()),
            font_menu: None,
            output_devices: Load::Idle,
            outputs_seq: 0,
            output_device: saved.output_device.clone(),
            output_error: None,
            output_choice: Default::default(),
            output_lost: Default::default(),
            switching_output: None,
            eq_open: false,
            eq_preset_menu_open: false,
            eq_drag: None,
            eq_param_selected: 0,
            eq_profile_notice: None,
            eq_preset_name: String::new(),
            eq_preset_name_input: TextEdit::new(""),
            eq_numeric_draft: None,
            eq_named_presets: sound::sanitize_named_eq_presets(saved.eq_named_presets.clone()),
            equalizer: saved.equalizer.clone(),
            eq_dispatch: Default::default(),
            transition_mode,
            bit_perfect: saved.bit_perfect,
            loudness_norm,
            sing_along,
            vocals_live: Default::default(),
            crossfade_secs,
            crossfade_preserve_albums,
            info_sheet: None,
            duplicates: None,
            hidden_duplicates,
            last_hidden_duplicates: None,
            last_hidden_undo: None,
            fullscreen: false,
            fullscreen_detail_at: None,
            fullscreen_covered: true,
            fullscreen_landed: true,
            fullscreen_departed: true,
            fullscreen_session: 0,
            fullscreen_fallback_at: 0.0,
            fullscreen_was_open: false,
            focus_preview: false,
            reveal_current: false,
            fs_panel: Panel::Lyrics,
            panel: Panel::None,
            lyrics: HashMap::new(),
            lyric_order: VecDeque::new(),
            lyric_line: None,
            lyric_fill_ms: None,
            lyric_scroll_pending: false,
            lyric_glide: None,
            lyric_was_held: false,
            fs_lyric_w: 0.0,
            fs_lyric_h: 0.0,
            lyric_big_region: rune::RetainedRegion::new(),
            lyric_drawer_region: rune::RetainedRegion::new(),
            window_size: std::cell::Cell::new((0.0, 0.0)),
            ui_scale: std::cell::Cell::new(1.0),
            window_language: std::cell::Cell::new(0),
            system_reduced_motion: std::cell::Cell::new(false),
            lyrics_prep: std::cell::Cell::new(false),
            drawer_lyric_w: 0.0,
            drawer_lyric_h: 0.0,
            marquee_widths: [0.0; 4],
            lyric_hand: crate::ui::lyrics::HandScroll::new(),
            art: ArtCache::default(),
            sidebar_art: Cell::new(None),
            folder_browser_cache: RefCell::new(None),
            add_menu_cache: RefCell::new(None),
            art_loader: ArtLoader::new(saved.offline_mode),
            art_queue: ArtDeliveryQueue::default(),
            status_in_flight: false,
            status_wake: false,
            last_status: -1.0,
            ended_handled: false,
            seek_seq: 0,
            transport_seq: 0,
            reopened_at: None,
            awaits_play: false,
            gave_up: false,
            play_seq: 0,
            opening: None,
            wants_pause: false,
            resuming: None,
            last_transition_seq: None,
            last_prefetched_ids: Vec::new(),
            catalog_gen: 0,
            session_expired: false,
            open_link: None,
            station_retry: Default::default(),
            status_failures: 0,
            lossless_upgrade_pending: false,
            favorites: HashSet::new(),
            favorited_here: HashMap::new(),
            favorited_unsure: HashMap::new(),
            favorites_from: HashSet::new(),
            favorites_stale: HashSet::new(),
            favorite_states: HashMap::new(),
            favorite_pending: HashMap::new(),
            favorite_seq: 0,
            favorite_hydrate_seq: 0,
            favorite_hydrate_ids: HashMap::new(),
            favorite_hydrate_epoch: 0,
            favorites_catalog_complete: false,
            unfavorited_here: HashMap::new(),
            suggest_less_pending: HashSet::new(),
            artist_favorite_pending: HashMap::new(),
            artist_favorite_overrides: HashMap::new(),
            artist_favorite_seq: 0,
            old_sound: None,
            library_added: HashSet::new(),
            library_epoch: 0,
            startup_loads: HashMap::new(),
            startup_load_seq: 0,
            toast: None,
            settings: SettingsState::default(),
            reduce_motion: saved.reduce_motion,
            limit_ambient_fps: saved.limit_ambient_fps,
            reduce_transparency: saved.reduce_transparency,
            appearance: saved.appearance,
            custom_theme: saved.custom_theme.clone(),
            available_themes,
            accent: saved.accent,
            accent_hex_input: TextEdit::new(&accent_hex_initial),
            accent_hex_error: None,
            sidebar_logo: saved.sidebar_logo,
            playbar_style: saved.playbar_style,
            mounted_playbar_style: None,
            fullscreen_layout: saved.fullscreen_layout,
            lyrics_font: saved.lyrics_font,
            lyrics_size: saved.lyrics_size,
            lyrics_weight: saved.lyrics_weight,
            lyrics_pronunciation: saved.lyrics_pronunciation,
            lyrics_translation: saved.lyrics_translation,
            interface_font: saved.interface_font,
            custom_font_input: TextEdit::new(
                saved
                    .lyrics_font
                    .custom_name()
                    .or(saved.interface_font.custom_name())
                    .unwrap_or(""),
            ),
            custom_font_error: None,
            custom_font_families: Vec::new(),
            last_custom_lyrics_font: saved.lyrics_font.custom_name(),
            custom_fonts_loaded: false,
            window: saved.window,
            window_border_offset: None,
            window_scale: saved.window_scale,
            pending_maximize: false,
            mini: MiniState {
                active: saved.miniplayer,
                style: saved.miniplayer_style,
                on_top: saved.miniplayer_on_top,
                panel: Panel::None,
                controls_pinned: false,
            },
            notifications: saved.notifications,
            discord_presence: saved.discord_presence,
            discord: Default::default(),
            auto_update_check: saved.check_updates,
            window_frame: saved.window_frame,
            frame_launch: FrameLaunch::detect(saved.window_frame),
            frame_preview: None,
            caption_hover: None,
            scroll_shade: rune::Live::new(0.0),
            artist_scroll: Default::default(),
            zoom_percent: clamp_zoom_percent(saved.zoom_percent),
            window_work_area: None,
            window_min_applied: None,
            saved,
            prefs_save_at: None,
            window_handle: None,
            window_focused: true,
            window_visible: true,
            notifier: Notifier::default(),
            last_notified_track: None,
            last_window_title: "Lirel".into(),
            tray: None,
            update: updates::UpdateState::default(),
        }
    }

    /// Current streaming preference combining stereo quality, Dolby Atmos, and Spatial Audio.
    pub fn playback_pref(&self) -> PlaybackPref {
        PlaybackPref {
            spatial_only: self.atmos_spatial_only,
            apple_binaural: self.apple_binaural,
            ..PlaybackPref::with_spatial(self.pref, self.dolby_atmos, self.spatial_audio)
        }
        .with_bit_perfect(self.bit_perfect_enabled())
    }

    pub fn bit_perfect_enabled(&self) -> bool {
        BIT_PERFECT_OUTPUT && self.bit_perfect
    }

    // ── Appearance & custom themes ───────────────────────────────────────────

    /// Active custom theme palette if one is selected and still present in [`Self::available_themes`].
    pub fn active_custom_theme(&self) -> Option<&crate::custom_theme::CustomTheme> {
        let id = self.custom_theme.as_deref()?;
        self.available_themes.iter().find(|t| t.id == id)
    }

    /// Resolves the active [`crate::theme::Theme`] for the window, honoring any selected custom
    /// palette and falling back cleanly to [`crate::theme::Theme::resolve`] if removed from disk.
    pub fn active_theme(&self, dark: bool, scale: f32) -> crate::theme::Theme {
        if let Some(palette) = self.active_custom_theme() {
            crate::theme::Theme::resolve_custom(palette, scale, self.accent)
        } else {
            crate::theme::Theme::resolve(dark, scale, self.accent)
        }
    }

    /// Switches between Lyra's floating Liquid Glass capsule and Apple Music's Tahoe floating pill.
    pub fn set_playbar_style(&mut self, style: PlaybarStyle) {
        if self.playbar_style == style {
            return;
        }
        self.playbar_style = style;
        self.save_soon();
    }

    pub fn set_fullscreen_layout(&mut self, layout: FullscreenLayout, tx: &mut rune::Tx) {
        if self.fullscreen_layout == layout {
            return;
        }
        self.fullscreen_layout = layout;
        self.lyrics_prep.set(true);
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    /// The square MiniPlayer keeps its own layout and always uses immersive lyrics.
    pub fn fullscreen_lyrics_layout(&self) -> FullscreenLayout {
        if self.mini.active {
            FullscreenLayout::Immersive
        } else {
            self.fullscreen_layout
        }
    }

    /// The lyrics font, size and weight together.
    pub fn lyrics_type(&self) -> crate::theme::LyricsType {
        crate::theme::LyricsType {
            font: self.lyrics_font,
            size: self.lyrics_size,
            weight: self.lyrics_weight,
            pronunciation: self.lyrics_pronunciation,
            translation: self.lyrics_translation,
        }
    }

    pub fn toggle_lyrics_pronunciation(&mut self, tx: &mut rune::Tx) {
        self.lyrics_pronunciation = !self.lyrics_pronunciation;
        self.lyrics_prep.set(true);
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    pub fn toggle_lyrics_translation(&mut self, tx: &mut rune::Tx) {
        self.lyrics_translation = !self.lyrics_translation;
        self.lyrics_prep.set(true);
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    pub fn set_lyrics_size(&mut self, size: crate::theme::LyricsSize, tx: &mut rune::Tx) {
        self.lyrics_size = size;
        self.lyrics_prep.set(true);
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    pub fn set_lyrics_weight(&mut self, weight: crate::theme::LyricsWeight, tx: &mut rune::Tx) {
        self.lyrics_weight = weight;
        self.lyrics_prep.set(true);
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    /// Redraws the whole interface in `font`.
    pub fn set_interface_font(&mut self, font: crate::theme::InterfaceFont, tx: &mut rune::Tx) {
        self.custom_font_error = None;
        if let Some(name) = font.custom_name() {
            self.custom_font_input = TextEdit::new(name);
        }
        self.interface_font = font;
        let (sans, mono) = font.families();
        tx.set_font_families(sans, mono);
        self.save_soon();
    }

    /// Uses the font named in [`Self::custom_font_input`] for the interface.
    pub fn apply_custom_interface_font(&mut self, tx: &mut rune::Tx) {
        match crate::theme::InterfaceFont::custom(&self.custom_font_input.text) {
            Ok(font) => self.set_interface_font(font, tx),
            Err(msg) => self.custom_font_error = Some(msg.to_string()),
        }
    }

    /// Sets the font preset or custom family used for synced and plain lyrics.
    pub fn set_lyrics_font(&mut self, font: crate::theme::LyricsFont) {
        self.custom_font_error = None;
        if let Some(name) = font.custom_name() {
            self.custom_font_input = TextEdit::new(name);
            self.last_custom_lyrics_font = Some(name);
        }
        if self.lyrics_font == font {
            return;
        }
        self.lyrics_font = font;
        self.lyrics_prep.set(true);
        self.lyric_scroll_pending = true;
        self.save_soon();
    }

    /// Sets the lyrics font preset/custom family and immediately recalculates auto-follow scroll.
    pub fn set_lyrics_font_tx(&mut self, font: crate::theme::LyricsFont, tx: &mut rune::Tx) {
        if self.lyrics_font == font && self.custom_font_error.is_none() {
            return;
        }
        self.set_lyrics_font(font);
        self.follow_lyrics(tx);
    }

    /// Parses [`Self::custom_font_input`] and activates it as a custom lyrics font family.
    pub fn apply_custom_lyrics_font(&mut self, tx: &mut rune::Tx) {
        match crate::theme::LyricsFont::custom(&self.custom_font_input.text) {
            Ok(font) => {
                self.set_lyrics_font_tx(font, tx);
            }
            Err(msg) => {
                self.custom_font_error = Some(msg.to_string());
            }
        }
    }

    /// Loads `.ttf`, `.otf`, and `.ttc` custom font files from `~/.config/lyra/fonts/` into Rune.
    pub fn load_custom_fonts(&mut self, _tx: &mut rune::Tx, notify: bool) {
        self.custom_fonts_loaded = true;
        if !notify && (self.be.mock || rune::is_headless()) {
            return;
        }
        let dir = crate::custom_fonts::fonts_dir();
        self.spawn(
            if notify {
                "reload custom fonts"
            } else {
                "load custom fonts"
            },
            move |_be| scan_custom_fonts(dir, notify),
            move |s, scan| {
                s.apply_custom_font_load(scan, notify);
                true
            },
        );
    }

    pub(crate) fn finish_startup_custom_fonts(&mut self, job: CustomFontScanJob) {
        self.apply_custom_font_load(job.finish(), false);
    }

    pub(crate) fn apply_custom_font_load(&mut self, scan: CustomFontScan, notify: bool) {
        self.custom_fonts_loaded = true;
        if !scan.had_dir {
            if notify {
                self.show_error_toast(tr!("font.no_dir"));
            }
            return;
        }
        let mut families: Vec<&'static str> = Vec::new();
        for family in &scan.families {
            if let Ok(interned) = crate::theme::intern_custom_font_family(family)
                && !families.contains(&interned)
            {
                families.push(interned);
            }
        }
        families.sort_unstable();
        let loaded = families.len();
        self.custom_font_families = families;
        if notify {
            if loaded > 0 {
                let suffix = if scan.skipped > 0 {
                    tr!("font.skipped", skipped = scan.skipped)
                } else {
                    String::new()
                };
                self.show_toast(tr_count!(
                    "font.loaded",
                    loaded,
                    skipped = suffix,
                    folder = settings_folder!("fonts")
                ));
            } else if scan.skipped > 0 {
                self.show_info_toast(tr!(
                    "font.none_valid",
                    skipped = scan.skipped,
                    folder = settings_folder!("fonts")
                ));
            } else {
                self.show_info_toast(tr!("font.none_found", folder = settings_folder!("fonts")));
            }
        }
    }

    /// Closes the lyrics options and font menus whose page or panel went away, by key or by
    /// remote, so that they don't open again by themselves.
    pub fn close_hidden_menus(&mut self) {
        self.lyrics_options_open = crate::ui::lyrics_options::is_shown(self);
        self.font_menu = self.font_menu.filter(|menu| menu.is_shown(self));
    }

    /// Applies the active custom theme's suggested accent color when defined.
    pub fn apply_theme_default_accent(&mut self, tx: &mut rune::Tx) {
        let Some(rgb) = self.active_custom_theme().and_then(|p| p.default_accent) else {
            return;
        };
        self.accent = crate::theme::Accent::custom(rgb);
        self.accent_hex_input = TextEdit::new(crate::theme::format_accent_hex(rgb));
        self.accent_hex_error = None;
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Switches to standard System / Light / Dark appearance and clears any active custom theme.
    pub fn select_appearance(&mut self, appearance: Appearance, tx: &mut rune::Tx) {
        self.appearance = appearance;
        self.custom_theme = None;
        tx.set_color_scheme(appearance.to_color_scheme());
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Selects a built-in or user custom theme (`None` returns to standard appearance).
    pub fn select_custom_theme(&mut self, id: Option<String>, tx: &mut rune::Tx) {
        let chosen = id.filter(|target| self.available_themes.iter().any(|t| t.id == *target));
        let scheme = match chosen
            .as_deref()
            .and_then(|target| self.available_themes.iter().find(|t| t.id == target))
        {
            Some(palette) if palette.dark => rune::ColorScheme::Dark,
            Some(_) => rune::ColorScheme::Light,
            None => self.appearance.to_color_scheme(),
        };
        self.custom_theme = chosen;
        tx.set_color_scheme(scheme);
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Selects one of the preset accent dots.
    pub fn select_preset_accent(&mut self, color: crate::theme::Accent, tx: &mut rune::Tx) {
        self.accent = color;
        self.accent_hex_error = None;
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Parses [`Self::accent_hex_input`] and applies it as `Accent::Custom(rgb)`.
    pub fn apply_custom_accent_hex(&mut self, tx: &mut rune::Tx) {
        match crate::theme::parse_accent_hex(&self.accent_hex_input.text) {
            Some(rgb) => {
                self.accent = crate::theme::Accent::custom(rgb);
                self.accent_hex_input = TextEdit::new(crate::theme::format_accent_hex(rgb));
                self.accent_hex_error = None;
                tx.color_motion(crate::theme::SNAP);
                self.save_soon();
            }
            None => {
                self.accent_hex_error = Some(tr!("theme.bad_hex").into());
            }
        }
    }

    /// Reloads built-in palettes and user JSON themes from `~/.config/lyra/themes/`.
    pub fn reload_custom_themes(&mut self) {
        let dir = crate::custom_theme::themes_dir();
        let (user_count, problems) = self.reload_custom_themes_from(dir.as_deref());
        if let Some(problem) = problems.first() {
            self.show_error_toast(tr!("theme.toast_failed", error = problem));
            return;
        }
        let msg = match user_count {
            0 => tr!("theme.toast_none").into(),
            n => tr_count!("theme.reloaded", n),
        };
        self.show_toast(msg);
    }

    /// Reloads built-in palettes and user JSON themes from `dir`. How many user themes there are,
    /// and what is wrong with the files that couldn't be loaded.
    pub fn reload_custom_themes_from(
        &mut self,
        dir: Option<&std::path::Path>,
    ) -> (usize, Vec<String>) {
        let (user, problems) = dir
            .map(crate::custom_theme::load_user_themes)
            .unwrap_or_default();
        let count = user.len();
        let before = std::mem::take(&mut self.available_themes);
        self.available_themes = crate::custom_theme::load_all_themes_in(None);
        self.available_themes.extend(user);
        if let Some(id) = self.custom_theme.clone()
            && !self.available_themes.iter().any(|t| t.id == id)
        {
            // A mistake while editing the theme in use: go on with the last version that worked.
            let last = before.into_iter().find(|t| t.id == id);
            match last.filter(|_| !problems.is_empty()) {
                Some(last) => self.available_themes.push(last),
                None => {
                    self.custom_theme = None;
                    self.save_soon();
                }
            }
        }
        (count, problems)
    }

    /// Creates a starter JSON theme in `~/.config/lyra/themes/`, reloads themes, and shows a toast.
    pub fn create_sample_theme(&mut self) {
        let Some(dir) = crate::custom_theme::themes_dir() else {
            self.show_error_toast(tr!("theme.toast_no_dir"));
            return;
        };
        self.create_sample_theme_in(&dir);
    }

    /// Creates a starter JSON theme inside `dir` and reloads [`Self::available_themes`].
    pub fn create_sample_theme_in(&mut self, dir: &std::path::Path) {
        match crate::custom_theme::write_sample_theme(dir) {
            Ok(path) => {
                self.reload_custom_themes_from(Some(dir));
                self.show_toast(tr!("theme.toast_created", path = path.display()));
            }
            Err(e) => {
                log::warn!("themes: failed to write sample theme: {e}");
                self.show_error_toast(tr!("theme.toast_create_failed", error = e));
            }
        }
    }

    // ── Background work ─────────────────────────────────────────────────────

    /// Runs `work` against the backend on a `rune::task` worker and applies its answer on the
    /// UI thread (`AppHandle::update_if`); `apply` returns whether the view changed. Headless
    /// renders run it inline.
    fn handle_panic(&mut self, name: &'static str, payload: Box<dyn std::any::Any + Send>) -> bool {
        let msg = panic_message(name, &payload);
        log::error!("{msg}");
        self.fail_inflight(&msg);
        true
    }

    pub(super) fn can_spawn(&self) -> bool {
        #[cfg(test)]
        if self.defer_spawns {
            return true;
        }
        self.sync || self.handle.is_some()
    }

    pub fn spawn<T: Send + 'static>(
        &mut self,
        name: &'static str,
        work: impl FnOnce(&Backend) -> T + Send + 'static,
        apply: impl FnOnce(&mut Lyra, T) -> bool + Send + 'static,
    ) {
        self.spawn_with_tx(name, work, move |s, value, _| apply(s, value));
    }

    /// Like [`Self::spawn`], but the completion also receives Rune's transaction so it can
    /// cancel pointer state or issue window/focus/scroll requests immediately.
    pub(super) fn spawn_with_tx<T: Send + 'static>(
        &mut self,
        name: &'static str,
        work: impl FnOnce(&Backend) -> T + Send + 'static,
        apply: impl FnOnce(&mut Lyra, T, &mut rune::Tx) -> bool + Send + 'static,
    ) {
        let be = self.be.clone();
        install_panic_capture();
        #[cfg(test)]
        if self.defer_spawns {
            self.deferred_spawn_log.push(name);
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)));
            self.deferred_spawns.push(Box::new(move |s: &mut Lyra| {
                let mut tx = rune::Tx::default();
                let changed = s.apply_job_with_tx(name, out, &mut tx, apply);
                // Background completions still update state while hidden; showing the window
                // marks it dirty and rebuilds, so they must not request a hidden repaint.
                if s.render_active() {
                    s.dirty |= changed;
                }
            }));
            return;
        }
        if self.sync {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)));
            let mut tx = rune::Tx::default();
            let changed = self.apply_job_with_tx(name, out, &mut tx, apply);
            if self.render_active() {
                self.dirty |= changed;
            }
            return;
        }
        let Some(handle) = self.handle.clone() else {
            return;
        };
        if let Err(e) = rune::task::spawn(name, move || {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)));
            handle.update_if(move |s, tx| {
                let shown = s.shown();
                let changed = s.apply_job_with_tx(name, out, tx, apply);
                s.animate_since(shown, tx);
                changed && s.render_active() && tx.window_visible()
            });
        }) {
            log::warn!("could not start {name}: {e}");
            self.fail_inflight(&format!("Could not start {name}: {e}"));
        }
    }

    fn apply_job_with_tx<T>(
        &mut self,
        name: &'static str,
        out: std::thread::Result<T>,
        tx: &mut rune::Tx,
        apply: impl FnOnce(&mut Lyra, T, &mut rune::Tx) -> bool,
    ) -> bool {
        let changed = match out {
            Ok(value) => apply(self, value, tx),
            Err(payload) => self.handle_panic(name, payload),
        };
        // Whichever request it was that Apple refused, also one that hides its error.
        changed | (self.be.session_ended() && self.expire_session())
    }

    /// Runs a library mutation for the current signed-in account.
    /// Stale completions are dropped before success handling, rollback, or error reporting.
    pub(in crate::app) fn spawn_account_change<T: Send + 'static>(
        &mut self,
        name: &'static str,
        failed: &'static str,
        work: impl FnOnce(&Backend, &account::AccountEpoch) -> lyra_core::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Lyra, T) + Send + 'static,
        undo: impl FnOnce(&mut Lyra, &lyra_core::Error) + Send + 'static,
    ) {
        let epoch = self.settings.epoch();
        let worker_epoch = epoch.clone();
        self.spawn(
            name,
            move |be| work(be, &worker_epoch),
            move |s, result| {
                if !epoch.current() {
                    return false;
                }
                match result {
                    Ok(value) => done(s, value),
                    Err(err) => {
                        undo(s, &err);
                        s.report_failure(failed, &err);
                    }
                }
                true
            },
        );
    }

    fn report_failure(&mut self, failed: &str, err: &lyra_core::Error) {
        log::warn!("{failed}: {err}");
        self.note_session_error(err);
        self.show_error_toast(format!("{failed}: {}", crate::i18n::error(err)));
    }

    /// A panicked worker never returns, so the apply callback cannot run. Mark every
    /// slot it might have left `Loading` as `Failed` so the page can be retried.
    fn fail_inflight(&mut self, msg: &str) {
        self.films.reset();
        fail_slot(&mut self.home, msg);
        fail_slot(&mut self.browse, msg);
        fail_slot(&mut self.genres, msg);
        fail_slot(&mut self.radio, msg);
        fail_slot(&mut self.recent, msg);
        fail_slot(&mut self.lib_albums, msg);
        fail_slot(&mut self.lib_songs, msg);
        fail_slot(&mut self.lib_playlists, msg);
        fail_slot(&mut self.lib_artists, msg);
        fail_slot(&mut self.made_for_you, msg);
        fail_slot(&mut self.results, msg);
        fail_slot(&mut self.settings.lossless, msg);
        fail_slot(&mut self.output_devices, msg);
        self.resuming = None;
        self.settings.lossless_request = None;
        if self.settings.installing {
            self.settings.installing = false;
            self.settings.drm = DrmUi::Failed(msg.to_string());
        }
        self.downloads.clear_busy(msg);
        if matches!(
            self.update.ui,
            UpdateUi::Checking | UpdateUi::Installing(..)
        ) {
            self.update.ui = UpdateUi::Failed(msg.to_string());
        }
        self.recommendations.loading = false;
        if let Some(session) = self.queue.station_mut() {
            session.loading = false;
        }
        if matches!(
            self.pending_play,
            Some(PendingPlay::Station { .. } | PendingPlay::Remote(_))
        ) {
            self.pending_play = None;
        }
        self.export_busy = false;
        self.status_in_flight = false;
        if let Some(sheet) = &mut self.info_sheet {
            sheet.loading = false;
        }
        self.lastfm.busy = false;
        self.lastfm.flushing = false;
        if let Some(d) = &mut self.duplicates {
            d.busy = false;
        }
        fail_map(&mut self.albums, msg);
        self.album_loads.clear();
        self.album_loading_more.clear();
        fail_map(&mut self.playlists, msg);
        fail_map(&mut self.artists, msg);
        self.artist_load = None;
        fail_map(&mut self.genre_pages, msg);
        fail_map(&mut self.lib_artist_detail, msg);
        fail_map(&mut self.lyrics, msg);
    }

    /// True while any modal sheet or dialog is currently open above the main window.
    pub fn has_open_modal(&self) -> bool {
        self.duplicates.is_some()
            || self.delete_playlist_prompt.is_some()
            || self.smart_playlist_editor.is_some()
            || self.new_playlist.is_some()
            || self.add_playlist.is_some()
            || self.info_sheet.is_some()
            || self.eq_open
            || self.upi_open
            || self.asks_for_support()
    }

    /// The song and message on screen, to pass to [`Self::animate_since`].
    pub fn shown(&self) -> Shown {
        Shown {
            song: self.now.as_ref().map(|tr| tr.id.clone()),
            toast: self.toast.as_ref().map(|toast| toast.until),
            letter: (self.asks_for_support(), self.support_stage()),
            page_seq: self.page_seq,
        }
    }

    /// Animates a change that no click or key press caused, which Rune applies at once: the next
    /// song starting on its own, a message coming or going, an async navigation, or the donation
    /// request. During an overlap the covers are already moving (`ui::automix`).
    pub fn animate_since(&self, before: Shown, tx: &mut rune::Tx) {
        // Hidden windows skip entrance/exit animations so the first visible frame
        // shows the settled state instead of replaying stale motion.
        if !self.render_active() || !tx.window_visible() {
            return;
        }
        let now = self.shown();
        let next_song = before.song.is_some() && now.song != before.song && self.mix.is_none();
        if next_song
            || now.toast != before.toast
            || now.letter != before.letter
            || now.page_seq != before.page_seq
        {
            tx.animated();
        }
    }

    pub fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Success,
            until: self.clock + 2.2,
            action: None,
        });
    }

    pub fn show_undo_toast(&mut self, text: impl Into<String>, action: ToastAction) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Success,
            until: self.clock + 5.5,
            action: Some(action),
        });
    }

    pub fn show_info_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Info,
            until: self.clock + 2.6,
            action: None,
        });
    }

    pub fn show_error_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Error,
            until: self.clock + 4.5,
            action: None,
        });
    }

    /// First data: stored credentials (or a signed-out developer token), then Home.
    /// Catalog loads run after credentials are applied so signed-out charts use the
    /// developer token instead of racing it.
    pub fn boot(&mut self) {
        #[cfg(feature = "real")]
        if let (Some(native), Some(handle)) = (&self.be.native, self.handle.clone()) {
            let session = handle.clone();
            native.set_session_waker(move || {
                session.update_if(|s, _| {
                    s.refresh_lossless();
                    false
                });
            });
            native.set_end_waker(move || {
                handle.update_if(|s, tx| {
                    // A late wake from a retired track is harmless: fetch the
                    // current status under the usual sequence and seek guards.
                    s.status_wake = true;
                    s.last_status = -1.0;
                    tx.wake_after(Duration::ZERO);
                    false
                });
            });
        }
        // Lossless status initializes the playback backend and checks FairPlay runtime
        // availability off the UI thread. Headless real renders only need the catalog.
        if !self.sync || self.be.mock {
            self.refresh_lossless();
            self.restore_audio_prefs();
        }
        self.prefetch_startup_art();
        self.boot_downloads();
        // Retry an explicit opt-out at startup, including recovery files left by older builds.
        // Do not configure an opted-in history until the account has been restored.
        if !self.listening_history {
            self.configure_history();
        }
        self.restore_account();
        self.boot_scrobble();
        self.boot_updates();
        self.persist_play_stats();
    }

    // ── Navigation ──────────────────────────────────────────────────────────

    /// Opens `page`. Pages show only outside Now Playing, so this always leaves full screen,
    /// even when `page` is already the current one.
    pub fn go(&mut self, page: Page) {
        let dir = if page.is_detail() {
            PageTransition::Forward
        } else {
            PageTransition::Neutral
        };
        self.navigate(page, None, dir);
    }

    /// Navigate with the clicked artwork flying into the destination's hero.
    pub fn go_from(&mut self, page: Page, matched: String) {
        let matched = (!matched.is_empty()).then_some(matched);
        self.navigate(page, matched, PageTransition::Forward);
    }

    pub fn open_artist_card(
        &mut self,
        id: String,
        matched: String,
        art: Option<&lyra_core::Artwork>,
    ) {
        self.go_from(Page::Artist(id), matched);
        self.artist_preview = art.cloned();
    }

    fn navigate(&mut self, page: Page, matched: Option<String>, dir: PageTransition) {
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        self.leave_apple_link_context();
        self.fullscreen = false;
        self.sidebar_overlay = false;
        if page == self.page {
            // Loads again what failed. Anything loaded or loading stays.
            self.ensure_page(&page);
            return;
        }
        self.note_search_in_use();
        self.reveal_current = false;
        let leaving_meta = self.capture_history_meta();
        self.expanded_shelf = None;
        let prev = std::mem::replace(&mut self.page, page.clone());
        self.hero_match = matched;
        self.page_transition = dir;
        self.page_seq = self.page_seq.wrapping_add(1);
        self.pending_scroll_restore = None;
        self.suppressed_return_match = None;
        self.reset_live_scroll_for_page();
        self.reset_page_transient(&prev, &page);
        if page == Page::Library(LibTab::Artists) {
            self.lib_artist_detail_open = false;
        }
        push_history(&mut self.back, &mut self.back_meta, prev, leaving_meta);
        self.fwd.clear();
        self.fwd_meta.clear();
        self.ensure_page(&page);
        self.save_soon();
    }

    fn reset_page_transient(&mut self, leaving: &Page, entering: &Page) {
        self.sidebar_overlay = false;
        self.sort_menu = None;
        self.playlist_sort_open = false;
        self.quality_popover_open = false;
        self.lyrics_options_open = false;
        self.upi_open = false;
        self.font_menu = None;
        self.row_drag = None;
        self.row_drag_settle = None;
        self.artwork_flights = None;
        if *entering != Page::Search {
            self.visible_search_artwork.clear();
            self.top_result_artwork.clear();
            self.search_focused = false;
            self.suggestion_cursor = None;
        }
        if *entering != Page::Library(LibTab::Artists) {
            self.lib_artist_detail_open = false;
        }
        if leaving != entering {
            if let Page::Artist(id) = leaving {
                self.leave_artist(id);
            }
            self.cancel_stale_art();
            if matches!(leaving, Page::Playlist(_)) || matches!(entering, Page::Playlist(_)) {
                self.playlist_filter = TextEdit::new("");
            }
        }
    }

    pub(crate) fn page_seq(&self) -> u64 {
        self.page_seq
    }

    fn reset_live_scroll_for_page(&mut self) {
        self.artist_scroll = Default::default();
        self.artist_preview = None;
        self.live_scroll.set(LivePageScroll {
            seq: self.page_seq,
            ..LivePageScroll::default()
        });
    }

    pub(crate) fn current_scroll_y(&self) -> f64 {
        let st = self.live_scroll.get();
        if st.seq == self.page_seq {
            if st.offset_y > 0.0 {
                return st.offset_y;
            }
            if !st.user_scrolled
                && let Some(pending) = &self.pending_scroll_restore
                && pending.page_seq == self.page_seq
            {
                return pending.target_y.max(0.0);
            }
        }
        0.0
    }

    pub(crate) fn note_hero_bottom(&self, bottom: f32) {
        let mut st = self.live_scroll.get();
        if st.seq == self.page_seq && bottom.is_finite() && bottom > 0.0 {
            st.hero_bottom = bottom;
            self.live_scroll.set(st);
        }
    }

    pub(crate) fn note_user_scroll_intent(&self, seq: u64) {
        let mut st = self.live_scroll.get();
        if st.seq == seq {
            st.user_scrolled = true;
            self.live_scroll.set(st);
        }
    }

    pub(crate) fn note_stage_scroll_requested(&self, seq: u64) {
        let mut st = self.live_scroll.get();
        if st.seq == seq {
            st.stage_scroll_requested = true;
            self.live_scroll.set(st);
        }
    }

    pub(crate) fn active_pending_scroll(&self) -> Option<&PendingScrollRestore> {
        self.pending_scroll_restore
            .as_ref()
            .filter(|p| p.page_seq == self.page_seq)
    }

    pub(crate) fn active_flight_stage(&self) -> Option<&ReturnFlightStage> {
        self.active_pending_scroll()
            .and_then(|p| p.flight_stage.as_ref())
            .filter(|st| st.page_seq == self.page_seq)
    }

    pub(crate) fn is_return_match_staged(&self, mid: &str) -> bool {
        self.active_flight_stage()
            .is_some_and(|st| st.return_match == mid)
    }

    pub(crate) fn flight_stage_fallback_mount(&self) -> bool {
        self.active_flight_stage().is_some() && {
            let st = self.live_scroll.get();
            st.seq == self.page_seq && st.stage_scroll_requested
        }
    }

    pub(crate) fn scroll_anchor_key(seq: u64) -> String {
        format!("scroll-anchor-{seq}")
    }

    pub(crate) fn finish_flight_stage(&mut self, seq: u64) -> Option<f64> {
        if seq != self.page_seq {
            return None;
        }
        let pending = self.pending_scroll_restore.as_mut()?;
        if pending.page_seq != seq {
            return None;
        }
        pending.flight_stage.take().map(|_| pending.target_y)
    }

    pub(crate) fn is_match_suppressed(&self, mid: &str) -> bool {
        self.suppressed_return_match
            .as_ref()
            .is_some_and(|(seq, suppressed)| *seq == self.page_seq && suppressed == mid)
    }

    pub(crate) fn clear_suppressed_return_match(&mut self, seq: u64) -> bool {
        if self
            .suppressed_return_match
            .as_ref()
            .is_some_and(|(s, _)| *s == seq)
        {
            self.suppressed_return_match = None;
            return true;
        }
        false
    }

    pub(crate) fn clear_pending_scroll_restore(&mut self, seq: u64) -> bool {
        if self
            .pending_scroll_restore
            .as_ref()
            .is_some_and(|p| p.page_seq == seq)
        {
            self.pending_scroll_restore = None;
            return true;
        }
        false
    }

    pub(crate) fn is_current_page_loading(&self) -> bool {
        match &self.page {
            Page::Home => matches!(self.home, Load::Idle | Load::Loading),
            Page::Browse => {
                matches!(self.browse, Load::Idle | Load::Loading)
                    || matches!(self.genres, Load::Idle | Load::Loading)
            }
            Page::Radio => matches!(self.radio, Load::Idle | Load::Loading),
            Page::Search => {
                if self.query.text.trim().is_empty() {
                    matches!(self.genres, Load::Idle | Load::Loading)
                } else {
                    matches!(self.results, Load::Loading)
                }
            }
            Page::Genre(id) => matches!(
                self.genre_pages.get(id),
                None | Some(Load::Idle | Load::Loading)
            ),
            Page::Library(LibTab::Albums) => matches!(self.lib_albums, Load::Idle | Load::Loading),
            Page::Library(LibTab::Songs) => matches!(self.lib_songs, Load::Idle | Load::Loading),
            Page::Library(LibTab::Playlists) => {
                matches!(self.lib_playlists, Load::Idle | Load::Loading)
            }
            Page::Library(LibTab::Artists) => {
                matches!(self.lib_artists, Load::Idle | Load::Loading)
                    || (self.lib_artist_detail_open
                        && self.library_artist_id.as_deref().is_some_and(|id| {
                            matches!(
                                self.lib_artist_detail.get(id),
                                None | Some(Load::Idle | Load::Loading)
                            )
                        }))
            }
            Page::Library(LibTab::Recent) => matches!(self.recent, Load::Idle | Load::Loading),
            Page::Library(LibTab::MadeForYou) => {
                matches!(self.made_for_you, Load::Idle | Load::Loading)
            }
            Page::Library(LibTab::Downloaded) | Page::SmartPlaylist(_) | Page::Settings => false,
            Page::Album(id) => {
                matches!(self.albums.get(id), None | Some(Load::Idle | Load::Loading))
            }
            Page::Playlist(id) => matches!(
                self.playlists.get(id),
                None | Some(Load::Idle | Load::Loading)
            ),
            Page::Artist(id) => {
                self.artist_details_pending()
                    || matches!(
                        self.artists.get(id),
                        None | Some(Load::Idle | Load::Loading)
                    )
            }
        }
    }

    fn capture_history_meta(&self) -> HistoryMeta {
        let scroll_y = self.current_scroll_y();
        let (lib_artist_detail_open, library_artist_id) =
            if self.page == Page::Library(LibTab::Artists) {
                (self.lib_artist_detail_open, self.library_artist_id.clone())
            } else {
                (false, None)
            };
        HistoryMeta {
            hero_match: self.hero_match.clone(),
            artist_preview: self.artist_preview.clone(),
            scroll_y,
            expanded_shelf: self.expanded_shelf.clone(),
            lib_artist_detail_open,
            library_artist_id,
        }
    }

    fn detail_hero_bottom_for(&self, page: &Page, use_live: bool) -> Option<f32> {
        let fallback = match page {
            Page::Album(_) | Page::Playlist(_) => crate::ui::TOP + 8.0 + 260.0,
            Page::Artist(_) => crate::ui::TOP + 8.0 + 180.0,
            _ => return None,
        };
        if use_live {
            let st = self.live_scroll.get();
            if st.seq == self.page_seq && st.hero_bottom > 0.0 {
                return Some(st.hero_bottom);
            }
        }
        Some(fallback)
    }

    fn is_detail_hero_scrolled_out(&self, page: &Page, scroll_y: f64, use_live: bool) -> bool {
        self.detail_hero_bottom_for(page, use_live)
            .is_some_and(|bottom| scroll_y >= f64::from(bottom))
    }

    fn can_stage_virtual_return_flight(&self, entering: &Page, return_match: &str) -> bool {
        match entering {
            Page::Library(LibTab::Albums) => {
                let Some(id) = return_match.strip_prefix("art:lib-albums:") else {
                    return false;
                };
                let Some(all) = self.lib_albums.ready() else {
                    return false;
                };
                let shown = self.lib_view_cache.borrow_mut().albums(
                    all,
                    self.library_sort.albums,
                    self.library_sort.albums_desc,
                    &self.album_filter.text,
                );
                shown
                    .iter()
                    .any(|&i| all.get(i).is_some_and(|a| a.id == id))
            }
            Page::Library(LibTab::Playlists) => {
                let Some(id) = return_match.strip_prefix("art:lib-playlists:") else {
                    return false;
                };
                let Some(all) = self.lib_playlists.ready() else {
                    return false;
                };
                let shown = self.lib_view_cache.borrow_mut().playlists(
                    all,
                    self.library_sort.playlists,
                    self.library_sort.playlists_desc,
                    &self.playlists_filter.text,
                );
                shown
                    .iter()
                    .any(|&i| all.get(i).is_some_and(|p| p.id == id))
            }
            Page::Library(LibTab::Recent) => {
                let Some(id) = return_match.strip_prefix("art:lib-recent:") else {
                    return false;
                };
                self.recent
                    .ready()
                    .is_some_and(|all| all.iter().any(|it| it.id() == id))
            }
            _ => false,
        }
    }

    fn restore_artist_pane_from_meta(&mut self, entering: &Page, meta: &HistoryMeta) {
        if *entering != Page::Library(LibTab::Artists) {
            return;
        }
        self.lib_artist_detail_open = meta.lib_artist_detail_open;
        if let Some(artist_id) = meta.library_artist_id.as_deref() {
            self.library_artist_id = Some(artist_id.to_string());
            if self.lib_artist_detail_open {
                self.load_library_artist(artist_id);
            }
        }
    }

    // A shared return paints the destination card at the size of the departing hero.
    // Square-only heroes use a wide crop that a square card cannot match, so Back
    // uses the clean page fade instead.
    fn artist_photo_differs_from_card(&self, leaving: &Page, meta: &HistoryMeta) -> bool {
        let Page::Artist(id) = leaving else {
            return false;
        };
        let Some(artist) = self.artists.get(id).and_then(Load::ready) else {
            return false;
        };
        if artist
            .banner
            .as_ref()
            .is_none_or(|banner| banner.url_template.is_empty())
            && artist
                .artwork
                .as_ref()
                .is_some_and(|art| !art.url_template.is_empty())
        {
            return true;
        }
        // A decoded banner takes priority. The full artist's portrait can also
        // differ from the one that was on the shelf when the card was pressed.
        let displayed = artist
            .banner
            .as_ref()
            .filter(|banner| self.art.artist_picture(banner, 0.0).image.is_some())
            .or_else(|| {
                artist
                    .artwork
                    .as_ref()
                    .filter(|art| self.art.get(Some(art)).is_some())
            });
        displayed.is_some_and(|photo| {
            meta.artist_preview
                .as_ref()
                .is_none_or(|card| card.url_template != photo.url_template)
        })
    }

    fn configure_history_restore(
        &mut self,
        leaving: &Page,
        leaving_meta: &HistoryMeta,
        leaving_hero_out: bool,
        entering: &Page,
        entering_meta: &HistoryMeta,
    ) {
        self.expanded_shelf
            .clone_from(&entering_meta.expanded_shelf);
        self.artist_preview
            .clone_from(&entering_meta.artist_preview);
        let entering_hero_out =
            self.is_detail_hero_scrolled_out(entering, entering_meta.scroll_y, false);
        let skip_return = leaving_hero_out
            || (self.page_transition == PageTransition::Backward
                && self.artist_photo_differs_from_card(leaving, leaving_meta));
        self.suppressed_return_match =
            if skip_return && let Some(mid) = leaving_meta.hero_match.as_ref() {
                Some((self.page_seq, mid.clone()))
            } else if entering_hero_out && let Some(mid) = self.hero_match.as_ref() {
                Some((self.page_seq, mid.clone()))
            } else {
                None
            };

        if entering_meta.scroll_y > 0.5 {
            let flight_stage = if self.suppressed_return_match.is_none()
                && matches!(leaving, Page::Album(_) | Page::Playlist(_))
                && let Some(return_match) = leaving_meta.hero_match.as_deref()
                && self.can_stage_virtual_return_flight(entering, return_match)
            {
                Some(ReturnFlightStage {
                    page_seq: self.page_seq,
                    departing_page: leaving.clone(),
                    departing_hero_match: leaving_meta.hero_match.clone(),
                    return_match: return_match.to_owned(),
                })
            } else {
                None
            };
            self.pending_scroll_restore = Some(PendingScrollRestore {
                page_seq: self.page_seq,
                target_y: entering_meta.scroll_y,
                flight_stage,
            });
        } else {
            self.pending_scroll_restore = None;
        }
    }

    pub fn go_back(&mut self) {
        if let Some((p, entering_meta)) = pop_history(&mut self.back, &mut self.back_meta) {
            self.nav_seq = self.nav_seq.wrapping_add(1);
            self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
            self.leave_apple_link_context();
            let leaving_meta = self.capture_history_meta();
            let leaving_hero_out =
                self.is_detail_hero_scrolled_out(&self.page, leaving_meta.scroll_y, true);
            let cur = std::mem::replace(&mut self.page, p.clone());
            self.hero_match = entering_meta.hero_match.clone();
            self.page_transition = PageTransition::Backward;
            self.page_seq = self.page_seq.wrapping_add(1);
            self.reset_live_scroll_for_page();
            self.reset_page_transient(&cur, &p);
            self.restore_artist_pane_from_meta(&p, &entering_meta);
            self.configure_history_restore(
                &cur,
                &leaving_meta,
                leaving_hero_out,
                &p,
                &entering_meta,
            );
            push_history(&mut self.fwd, &mut self.fwd_meta, cur, leaving_meta);
            self.ensure_page(&p);
        }
    }

    pub fn go_forward(&mut self) {
        if let Some((p, entering_meta)) = pop_history(&mut self.fwd, &mut self.fwd_meta) {
            self.nav_seq = self.nav_seq.wrapping_add(1);
            self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
            self.leave_apple_link_context();
            let leaving_meta = self.capture_history_meta();
            let leaving_hero_out =
                self.is_detail_hero_scrolled_out(&self.page, leaving_meta.scroll_y, true);
            let cur = std::mem::replace(&mut self.page, p.clone());
            self.hero_match = entering_meta.hero_match.clone();
            self.page_transition = PageTransition::Forward;
            self.page_seq = self.page_seq.wrapping_add(1);
            self.reset_live_scroll_for_page();
            self.reset_page_transient(&cur, &p);
            self.restore_artist_pane_from_meta(&p, &entering_meta);
            self.configure_history_restore(
                &cur,
                &leaving_meta,
                leaving_hero_out,
                &p,
                &entering_meta,
            );
            push_history(&mut self.back, &mut self.back_meta, cur, leaving_meta);
            self.ensure_page(&p);
        }
    }

    /// Removes matching pages from history while keeping metadata aligned.
    /// If the active page matches, steps back to the nearest surviving history page or Home.
    pub(super) fn remove_history_pages(&mut self, mut drop_page: impl FnMut(&Page) -> bool) {
        retain_history(&mut self.back, &mut self.back_meta, |p| !drop_page(p));
        retain_history(&mut self.fwd, &mut self.fwd_meta, |p| !drop_page(p));
        if drop_page(&self.page) {
            self.leave_apple_link_context();
            let leaving_meta = self.capture_history_meta();
            let leaving_hero_out =
                self.is_detail_hero_scrolled_out(&self.page, leaving_meta.scroll_y, true);
            let (next, entering_meta) = pop_history(&mut self.back, &mut self.back_meta)
                .unwrap_or((Page::Home, HistoryMeta::default()));
            let cur = std::mem::replace(&mut self.page, next.clone());
            self.hero_match = entering_meta.hero_match.clone();
            self.page_transition = PageTransition::Backward;
            self.page_seq = self.page_seq.wrapping_add(1);
            self.reset_live_scroll_for_page();
            self.reset_page_transient(&cur, &next);
            self.restore_artist_pane_from_meta(&next, &entering_meta);
            self.configure_history_restore(
                &cur,
                &leaving_meta,
                leaving_hero_out,
                &next,
                &entering_meta,
            );
            self.ensure_page(&next);
        }
    }

    /// True when `id` is a valid catalog artist ID reachable right now (respecting offline mode).
    pub fn can_open_catalog_artist_id(&self, id: &str) -> bool {
        let id = id.trim();
        is_catalog_artist_id(id)
            && (!self.offline_mode || self.artists.get(id).and_then(Load::ready).is_some())
    }

    fn known_track_artist_id(&self, track: &Track) -> Option<String> {
        track
            .artist_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_catalog_artist_id(id))
            .map(str::to_string)
            .or_else(|| {
                self.track_ids
                    .get(&track.id)
                    .and_then(|(artist_id, _)| artist_id.as_deref())
                    .map(str::trim)
                    .filter(|id| is_catalog_artist_id(id))
                    .map(str::to_string)
            })
    }

    fn known_track_album_id(&self, track: &Track) -> Option<String> {
        track
            .album_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_openable_album_id(id))
            .map(str::to_string)
            .or_else(|| {
                self.track_ids
                    .get(&track.id)
                    .and_then(|(_, album_id)| album_id.as_deref())
                    .map(str::trim)
                    .filter(|id| is_openable_album_id(id))
                    .map(str::to_string)
            })
    }

    pub fn can_open_track_artist(&self, track: &Track) -> bool {
        if let Some(id) = self.known_track_artist_id(track) {
            return self.can_open_catalog_artist_id(&id);
        }
        !self.offline_mode && !track.artist.trim().is_empty() && is_catalog_song_id(&track.id)
    }

    pub fn can_open_track_album(&self, track: &Track) -> bool {
        if let Some(id) = self.known_track_album_id(track) {
            return !self.offline_mode || self.albums.get(&id).and_then(Load::ready).is_some();
        }
        !self.offline_mode && !track.album.trim().is_empty() && is_catalog_song_id(&track.id)
    }

    /// Resolves a catalog artist ID for a library artist (`r.*` or catalog ID) without
    /// making any network request. Precedence:
    /// 1. Direct catalog ID
    /// 2. Verified `catalog_id` relationship on `lib_artist_detail` or `lib_artists`
    /// 3. Unambiguous album/track artist ID inference (`Ambiguous` rejects conflicting IDs)
    /// 4. Separate fallback search cache (`lib_artist_search_ids`)
    fn resolve_library_artist_catalog_id(&self, id: &str) -> ArtistCatalogResolution {
        if is_catalog_artist_id(id) {
            return ArtistCatalogResolution::Resolved(id.trim().to_string());
        }
        let detail = self.lib_artist_detail.get(id).and_then(Load::ready);
        if let Some(cid) = detail
            .and_then(|d| d.catalog_id.as_deref())
            .filter(|cid| is_catalog_artist_id(cid))
        {
            return ArtistCatalogResolution::Resolved(cid.trim().to_string());
        }
        if let Some(cid) = self
            .lib_artists
            .ready()
            .and_then(|list| list.iter().find(|a| a.id == id))
            .and_then(|a| a.catalog_id.as_deref())
            .filter(|cid| is_catalog_artist_id(cid))
        {
            return ArtistCatalogResolution::Resolved(cid.trim().to_string());
        }
        match detail.map_or(ArtistCatalogResolution::Missing, infer_artist_catalog_id) {
            ArtistCatalogResolution::Resolved(cid) => ArtistCatalogResolution::Resolved(cid),
            ArtistCatalogResolution::Ambiguous => ArtistCatalogResolution::Ambiguous,
            ArtistCatalogResolution::Missing => self
                .lib_artist_search_ids
                .get(id)
                .map(String::as_str)
                .map(str::trim)
                .filter(|cid| is_catalog_artist_id(cid))
                .map_or(ArtistCatalogResolution::Missing, |cid| {
                    ArtistCatalogResolution::Resolved(cid.to_string())
                }),
        }
    }

    /// The catalog id of an artist, whose own id is another one if they are from the library.
    pub(crate) fn catalog_artist_id(&self, artist: &lyra_core::Artist) -> Option<String> {
        if let Some(id) = artist
            .catalog_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_catalog_artist_id(id))
        {
            return Some(id.to_string());
        }
        if is_catalog_artist_id(&artist.id) {
            return Some(artist.id.trim().to_string());
        }
        match self.resolve_library_artist_catalog_id(artist.id.trim()) {
            ArtistCatalogResolution::Resolved(id) => Some(id),
            ArtistCatalogResolution::Ambiguous => None,
            ArtistCatalogResolution::Missing => artist.favorite_catalog_id().map(str::to_string),
        }
    }

    /// Resolves a verified or uniquely inferred catalog artist ID for a library artist (`r.*` or
    /// catalog ID) without making any network request.
    #[cfg(test)]
    pub fn library_artist_catalog_id(&self, id: &str) -> Option<String> {
        match self.resolve_library_artist_catalog_id(id) {
            ArtistCatalogResolution::Resolved(cid) => Some(cid),
            ArtistCatalogResolution::Ambiguous | ArtistCatalogResolution::Missing => None,
        }
    }

    /// Whether "View Artist Page" can currently succeed for library artist `id`.
    /// Offline mode allows only already-cached catalog artist destinations; conflicting local
    /// evidence (`Ambiguous`) disables navigation rather than falling back to name search.
    pub fn can_open_library_artist_page(&self, id: &str, artist: &lyra_core::Artist) -> bool {
        match self.resolve_library_artist_catalog_id(id) {
            ArtistCatalogResolution::Resolved(cat_id) => {
                !self.offline_mode || self.artists.get(&cat_id).and_then(Load::ready).is_some()
            }
            ArtistCatalogResolution::Ambiguous => false,
            ArtistCatalogResolution::Missing => {
                !self.offline_mode && !artist.name.trim().is_empty()
            }
        }
    }

    /// Navigates to the track's artist page, resolving the catalog artist id on demand
    /// when the track came from a library endpoint that omits it.
    pub fn open_track_artist(&mut self, track: &Track) {
        self.open_track_page(track, true);
    }

    /// Opens the Apple Music catalog artist page for a library artist (`r.*` or catalog ID).
    /// Prefers verified `catalog_id` relationships, respects offline mode, rejects conflicting
    /// local evidence without searching, and requires a unique exact name match for fallback search.
    pub fn open_library_artist_page(&mut self, id: &str, name: &str) {
        match self.resolve_library_artist_catalog_id(id) {
            ArtistCatalogResolution::Resolved(cat_id) => {
                if self.offline_mode && self.artists.get(&cat_id).and_then(Load::ready).is_none() {
                    self.show_error_toast(tr!("toast.artist_offline"));
                    return;
                }
                self.go(Page::Artist(cat_id));
                return;
            }
            ArtistCatalogResolution::Ambiguous => {
                let label = name.trim();
                if label.is_empty() {
                    self.show_error_toast(tr!("toast.artist_none"));
                } else {
                    self.show_error_toast(tr!("toast.artist_none_for", artist = label));
                }
                return;
            }
            ArtistCatalogResolution::Missing => {}
        }
        if self.offline_mode {
            self.show_error_toast(tr!("toast.artist_offline"));
            return;
        }
        let query = name.trim();
        if query.is_empty() {
            return;
        }
        // Sync selected ID when triggered from a filter-fallback detail pane (`shown[0]`).
        // Bump BOTH sequence counters so any competing pending track/album or artist lookup is cancelled.
        self.library_artist_id = Some(id.to_string());
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        let nav = self.nav_seq;
        let seq = self.lib_artist_nav_seq;
        let epoch = self.catalog_gen;
        let lib_id = id.to_string();
        let search_query = query.to_string();
        self.spawn(
            "library artist page",
            move |be| (search_query.clone(), be.catalog.search(&search_query)),
            move |s, (query, res)| {
                if epoch != s.catalog_gen
                    || nav != s.nav_seq
                    || seq != s.lib_artist_nav_seq
                    || s.page != Page::Library(LibTab::Artists)
                    || s.library_artist_id.as_deref() != Some(lib_id.as_str())
                {
                    return false;
                }
                // Recheck live resolution before applying search results: a verified catalog
                // relationship or conflicting detail may have arrived while search was in flight.
                match s.resolve_library_artist_catalog_id(&lib_id) {
                    ArtistCatalogResolution::Resolved(existing_id) => {
                        if s.offline_mode
                            && s.artists.get(&existing_id).and_then(Load::ready).is_none()
                        {
                            s.show_error_toast(tr!("toast.artist_offline"));
                            return true;
                        }
                        s.go(Page::Artist(existing_id));
                        return true;
                    }
                    ArtistCatalogResolution::Ambiguous => {
                        s.show_error_toast(tr!("toast.artist_none_for", artist = query));
                        return true;
                    }
                    ArtistCatalogResolution::Missing => {}
                }
                match res {
                    Ok(results) => {
                        if let Some(cat_id) = unique_catalog_artist_match(&results, &query) {
                            if s.lib_artist_search_ids.len() >= 256
                                && !s.lib_artist_search_ids.contains_key(&lib_id)
                            {
                                s.lib_artist_search_ids.clear();
                            }
                            s.lib_artist_search_ids
                                .insert(lib_id.clone(), cat_id.clone());
                            if s.offline_mode
                                && s.artists.get(&cat_id).and_then(Load::ready).is_none()
                            {
                                s.show_error_toast(tr!("toast.artist_offline"));
                                return true;
                            }
                            s.go(Page::Artist(cat_id));
                            true
                        } else {
                            s.show_error_toast(tr!("toast.artist_none_for", artist = query));
                            true
                        }
                    }
                    Err(e) => {
                        s.show_error_toast(tr!(
                            "toast.artist_failed",
                            error = crate::i18n::error(&e)
                        ));
                        true
                    }
                }
            },
        );
    }

    /// Navigates to the track's album page, resolving the catalog album id on demand
    /// when the track came from a library endpoint that omits it.
    pub fn open_track_album(&mut self, track: &Track) {
        self.open_track_page(track, false);
    }

    fn open_track_page(&mut self, track: &Track, want_artist: bool) {
        let known = if want_artist {
            self.known_track_artist_id(track)
        } else {
            self.known_track_album_id(track)
        };
        if let Some(id) = known {
            if self.offline_mode {
                let cached = if want_artist {
                    self.artists.get(&id).and_then(Load::ready).is_some()
                } else {
                    self.albums.get(&id).and_then(Load::ready).is_some()
                };
                if !cached {
                    return;
                }
            }
            self.go(if want_artist {
                Page::Artist(id)
            } else {
                Page::Album(id)
            });
            return;
        }
        if self.offline_mode || !is_catalog_song_id(&track.id) {
            return;
        }
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        let seq = self.nav_seq;
        let epoch = self.catalog_gen;
        let id = track.id.clone();
        self.spawn(
            "track page",
            move |be| (id.clone(), be.catalog.song(&id)),
            move |s, (id, res)| {
                if epoch != s.catalog_gen {
                    return false;
                }
                match res {
                    Ok(full) => {
                        s.remember_track_ids(&id, &full);
                        if seq != s.nav_seq {
                            return true;
                        }
                        let target = if want_artist {
                            full.artist_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|cid| s.can_open_catalog_artist_id(cid))
                                .map(str::to_string)
                        } else {
                            full.album_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|aid| {
                                    is_openable_album_id(aid)
                                        && (!s.offline_mode
                                            || s.albums.get(*aid).and_then(Load::ready).is_some())
                                })
                                .map(str::to_string)
                        };
                        if let Some(target_id) = target {
                            s.go(if want_artist {
                                Page::Artist(target_id)
                            } else {
                                Page::Album(target_id)
                            });
                        } else {
                            s.show_error_toast(if want_artist {
                                tr!("toast.artist_unavailable")
                            } else {
                                tr!("toast.album_unavailable")
                            });
                        }
                    }
                    Err(err) => {
                        s.note_session_error(&err);
                        if seq == s.nav_seq {
                            s.show_error_toast(if want_artist {
                                tr!("toast.artist_open_failed")
                            } else {
                                tr!("toast.album_open_failed")
                            });
                        }
                    }
                }
                true
            },
        );
    }

    pub(super) fn apply_cached_track_ids(&self, track: &mut Track) {
        if let Some((artist_id, album_id)) = self.track_ids.get(&track.id) {
            if track
                .artist_id
                .as_deref()
                .map(str::trim)
                .is_none_or(|id| id.is_empty())
            {
                track.artist_id = artist_id.clone();
            }
            if track
                .album_id
                .as_deref()
                .map(str::trim)
                .is_none_or(|id| id.is_empty())
            {
                track.album_id = album_id.clone();
            }
        }
    }

    pub(super) fn remember_track_ids(&mut self, id: &str, full: &Track) {
        let artist_id = full
            .artist_id
            .as_deref()
            .map(str::trim)
            .filter(|cid| is_catalog_artist_id(cid))
            .map(str::to_string);
        let album_id = full
            .album_id
            .as_deref()
            .map(str::trim)
            .filter(|aid| is_openable_album_id(aid))
            .map(str::to_string);
        if artist_id.is_some() || album_id.is_some() {
            if self.track_ids.len() >= 512 && !self.track_ids.contains_key(id) {
                self.track_ids.clear();
            }
            self.track_ids
                .insert(id.to_string(), (artist_id.clone(), album_id.clone()));
        }
        if let Some(now) = &mut self.now
            && now.id == id
        {
            if now
                .artist_id
                .as_deref()
                .map(str::trim)
                .is_none_or(|id| id.is_empty())
            {
                now.artist_id = artist_id;
            }
            if now
                .album_id
                .as_deref()
                .map(str::trim)
                .is_none_or(|id| id.is_empty())
            {
                now.album_id = album_id;
            }
            if now.composer.is_none() {
                now.composer = full.composer.clone();
            }
            if now.genre.is_none() {
                now.genre = full.genre.clone();
            }
            if now.release_date.is_none() {
                now.release_date = full.release_date.clone();
            }
            if now.isrc.is_none() {
                now.isrc = full.isrc.clone();
            }
            if now.track_number.is_none() {
                now.track_number = full.track_number;
            }
            if now.disc_number.is_none() {
                now.disc_number = full.disc_number;
            }
        }
        if let Some(sheet) = &mut self.info_sheet
            && sheet.track.id == id
        {
            if sheet.track.artist_id.is_none() {
                sheet.track.artist_id = full.artist_id.clone();
            }
            if sheet.track.album_id.is_none() {
                sheet.track.album_id = full.album_id.clone();
            }
        }
    }

    pub fn open_item(&mut self, item: &Item, matched: String) {
        match item {
            Item::Album(a) => {
                let id = a.id.trim();
                if is_openable_album_id(id) {
                    self.go_from(Page::Album(id.to_string()), matched);
                }
            }
            Item::Playlist(p) => {
                let id = p.id.trim();
                if !id.is_empty() {
                    self.go_from(Page::Playlist(id.to_string()), matched);
                }
            }
            Item::Artist(a) if !a.id.trim().is_empty() => match self.catalog_artist_id(a) {
                Some(id) => self.open_artist_card(id, matched, a.artwork.as_ref()),
                // Only in the library, for example from the user's own uploads.
                None => {
                    self.go(Page::Library(LibTab::Artists));
                    self.open_library_artist(a.id.trim());
                }
            },
            Item::Artist(_) => {}
            Item::Station(st) => self.open_station(st.clone()),
            Item::Track(t) if t.is_music_video => self.open_video(t),
            Item::Track(t) => {
                let t = t.clone();
                self.play_tracks(vec![t], Start::Track(0));
            }
        }
    }
}

/// Whether this system has bit-perfect output. Tests cover what the app does with it everywhere.
pub const BIT_PERFECT_OUTPUT: bool = cfg!(any(windows, test));

const HISTORY_CAP: usize = 64;

/// True when `id` is a catalog adamId (all ASCII digits) that `catalog.song()` can
/// resolve for missing `artist_id` / `album_id` relationships.
pub(crate) fn is_catalog_song_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn align_history(pages: &[Page], meta: &mut Vec<HistoryMeta>) {
    if meta.len() < pages.len() {
        meta.resize_with(pages.len(), HistoryMeta::default);
    } else if meta.len() > pages.len() {
        meta.truncate(pages.len());
    }
}

fn push_history(
    pages: &mut Vec<Page>,
    meta: &mut Vec<HistoryMeta>,
    page: Page,
    entry: HistoryMeta,
) {
    align_history(pages, meta);
    pages.push(page);
    meta.push(entry);
    if pages.len() > HISTORY_CAP {
        let excess = pages.len() - HISTORY_CAP;
        pages.drain(..excess);
        meta.drain(..excess);
    }
}

fn pop_history(pages: &mut Vec<Page>, meta: &mut Vec<HistoryMeta>) -> Option<(Page, HistoryMeta)> {
    align_history(pages, meta);
    let page = pages.pop()?;
    let entry = meta.pop().unwrap_or_default();
    Some((page, entry))
}

fn retain_history(
    pages: &mut Vec<Page>,
    meta: &mut Vec<HistoryMeta>,
    mut keep: impl FnMut(&Page) -> bool,
) {
    align_history(pages, meta);
    let mut write = 0;
    for read in 0..pages.len() {
        if keep(&pages[read]) {
            if write != read {
                pages.swap(write, read);
                meta.swap(write, read);
            }
            write += 1;
        }
    }
    pages.truncate(write);
    meta.truncate(write);
}

thread_local! {
    static LAST_PANIC: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn fail_slot<T>(slot: &mut Load<T>, msg: &str) {
    if matches!(slot, Load::Loading) {
        *slot = Load::Failed(msg.to_string());
    }
}

fn fail_map<T>(map: &mut HashMap<String, Load<T>>, msg: &str) {
    for slot in map.values_mut() {
        fail_slot(slot, msg);
    }
}

fn panic_message(name: &str, payload: &(dyn std::any::Any + Send)) -> String {
    let captured = LAST_PANIC.with(|slot| slot.borrow_mut().take());
    let detail = captured
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|msg| (*msg).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
        })
        .unwrap_or_else(|| "background task panicked".into());
    let detail = redact_panic(&detail);
    format!("{name} failed: {detail}")
}

fn install_panic_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info
                .payload_as_str()
                .map(str::to_string)
                .unwrap_or_else(|| info.to_string());
            LAST_PANIC.with(|slot| *slot.borrow_mut() = Some(msg));
            // Keep the earlier persistent crash hook (allowlisted metadata only) and the
            // default diagnostic output in the chain.
            prev(info);
        }));
    });
}

fn redact_panic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("eyJ") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
            .unwrap_or(tail.len());
        if end >= 8 && tail[..end].matches('.').count() == 2 {
            out.push_str("<redacted>");
            rest = &tail[end..];
        } else {
            out.push_str("eyJ");
            rest = &tail[3..];
        }
    }
    out.push_str(rest);
    out
}

/// True when `id` is a non-empty Apple Music catalog artist ID, rejecting private library
/// resource IDs (`i.*`, `l.*`, `p.*`, `r.*`) that belong to other resource kinds.
pub(crate) fn is_catalog_artist_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && !["i.", "l.", "p.", "r."]
            .iter()
            .any(|prefix| id.starts_with(prefix))
}

/// True when `id` can identify an album page: catalog albums and library albums (`l.*`), but
/// not empty, whitespace-only, or IDs owned by other private library resource kinds.
pub(crate) fn is_openable_album_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && !["i.", "p.", "r."]
            .iter()
            .any(|prefix| id.starts_with(prefix))
}

fn same_artist_name(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
type DeferredSpawn = Box<dyn FnOnce(&mut Lyra)>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArtistCatalogResolution {
    Resolved(String),
    Ambiguous,
    Missing,
}

/// Infers a catalog artist ID from matching albums/top songs ONLY when all matching items
/// agree on a single distinct catalog ID. Distinguishes conflicting homonym IDs (`Ambiguous`)
/// from absent local evidence (`Missing`).
fn infer_artist_catalog_id(artist: &lyra_core::Artist) -> ArtistCatalogResolution {
    let mut unique: Option<String> = None;
    for (name, cid) in artist
        .albums
        .iter()
        .map(|al| (al.artist.as_str(), al.artist_id.as_deref()))
        .chain(
            artist
                .top_songs
                .iter()
                .map(|tr| (tr.artist.as_str(), tr.artist_id.as_deref())),
        )
    {
        if !same_artist_name(name, &artist.name) {
            continue;
        }
        let Some(cid) = cid.map(str::trim).filter(|id| is_catalog_artist_id(id)) else {
            continue;
        };
        match unique.as_deref() {
            None => unique = Some(cid.to_string()),
            Some(prev) if prev == cid => {}
            Some(_) => return ArtistCatalogResolution::Ambiguous,
        }
    }
    match unique {
        Some(id) => ArtistCatalogResolution::Resolved(id),
        None => ArtistCatalogResolution::Missing,
    }
}

/// Returns `Some(id)` ONLY when catalog search yields exactly one distinct catalog artist ID
/// whose name matches `query` (case-insensitive). Rejects ambiguous homonyms (`>= 2` distinct IDs).
fn unique_catalog_artist_match(results: &lyra_core::SearchResults, query: &str) -> Option<String> {
    let mut unique: Option<String> = None;
    let mut consider = |a: &lyra_core::Artist| -> bool {
        if !same_artist_name(&a.name, query) || !is_catalog_artist_id(&a.id) {
            return true;
        }
        let id = a.id.trim();
        match unique.as_deref() {
            None => {
                unique = Some(id.to_string());
                true
            }
            Some(prev) if prev == id => true,
            Some(_) => false,
        }
    };
    for a in &results.artists {
        if !consider(a) {
            return None;
        }
    }
    for item in &results.top {
        if let lyra_core::Item::Artist(a) = item
            && !consider(a)
        {
            return None;
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicked_load_becomes_failed_and_can_retry() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.home = Load::Loading;
        app.spawn(
            "home",
            |_| panic!("boom eyJhbGciOiJub25lIn0.eyJleHAiOjF9.e30"),
            |_: &mut Lyra, _: ()| {
                panic!("apply must not run after a panic");
            },
        );
        match &app.home {
            Load::Failed(msg) => {
                assert!(msg.contains("boom"), "{msg}");
                assert!(!msg.contains("eyJ"), "{msg}");
            }
            other => panic!("slot stuck: {other:?}"),
        }
        app.retry_load();
        assert!(matches!(app.home, Load::Ready(_)));
    }

    #[test]
    fn go_always_leaves_fullscreen_and_closes_sidebar_overlay() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.fullscreen = true;
        app.sidebar_overlay = true;
        app.go(Page::Album("album-0".into()));
        assert!(!app.fullscreen);
        assert!(!app.sidebar_overlay);
        assert_eq!(app.page, Page::Album("album-0".into()));

        // Asking for the page already behind Now Playing still leaves fullscreen & closes overlay.
        let back = app.back.len();
        app.fullscreen = true;
        app.sidebar_overlay = true;
        app.go(Page::Album("album-0".into()));
        assert!(!app.fullscreen);
        assert!(!app.sidebar_overlay);
        assert_eq!(app.back.len(), back);
    }

    #[test]
    fn toast_kinds_and_fail_inflight_reset_all_busy_flags() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.clock = 10.0;
        app.show_toast("Saved");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Success);
        assert!((app.toast.as_ref().unwrap().until - 12.2).abs() < 1e-6);

        app.show_info_toast("Info");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Info);
        assert!((app.toast.as_ref().unwrap().until - 12.6).abs() < 1e-6);

        app.show_error_toast("Failed");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Error);
        assert!((app.toast.as_ref().unwrap().until - 14.5).abs() < 1e-6);

        // fail_inflight clears downloads, autoplay, station, and export busy flags.
        app.downloads.collections = Load::Loading;
        app.recommendations.loading = true;
        app.export_busy = true;
        app.queue.set_station(
            crate::station::StationSession {
                station: lyra_core::Station::default(),
                generation: 1,
                next_offset: 0,
                has_more: true,
                loading: true,
            },
            vec![Track {
                id: "s1".into(),
                ..Default::default()
            }],
        );
        app.pending_play = Some(PendingPlay::Station {
            id: Some("ra.pop".into()),
        });
        app.fail_inflight("worker panicked");
        assert!(matches!(app.downloads.collections, Load::Failed(_)));
        assert!(!app.downloads.busy());
        assert!(!app.recommendations.loading);
        assert!(!app.queue.station().unwrap().loading);
        assert!(app.pending_play.is_none());
        assert!(!app.export_busy);
    }

    #[test]
    fn unique_catalog_artist_match_rejects_ambiguous_homonyms_and_dedupes_same_id() {
        let mk = |id: &str, name: &str| lyra_core::Artist {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        let deduped = lyra_core::SearchResults {
            artists: vec![mk("42", "Genesis")],
            top: vec![lyra_core::Item::Artist(mk("42", "Genesis"))],
            ..Default::default()
        };
        assert_eq!(
            unique_catalog_artist_match(&deduped, "genesis").as_deref(),
            Some("42")
        );

        let ambiguous = lyra_core::SearchResults {
            artists: vec![mk("42", "Genesis"), mk("99", "Genesis")],
            ..Default::default()
        };
        assert_eq!(unique_catalog_artist_match(&ambiguous, "Genesis"), None);

        let library_only = lyra_core::SearchResults {
            artists: vec![mk("r.42", "Genesis")],
            ..Default::default()
        };
        assert_eq!(unique_catalog_artist_match(&library_only, "Genesis"), None);
    }

    #[test]
    fn select_library_artist_does_not_clobber_unrelated_nav_seq() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let nav_before = app.nav_seq;
        let lib_before = app.lib_artist_nav_seq;
        app.select_library_artist("artist-0");
        assert_eq!(
            app.nav_seq, nav_before,
            "background library artist selection must not cancel unrelated page nav_seq"
        );
        assert_ne!(app.lib_artist_nav_seq, lib_before);
    }

    struct NavRaceCatalog {
        inner: lyra_core::mock::MockCatalog,
        search_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        artist_override: Option<Artist>,
        image_urls: std::sync::Mutex<Vec<String>>,
    }

    impl NavRaceCatalog {
        fn new() -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                Self {
                    inner: lyra_core::mock::MockCatalog::default(),
                    search_calls: std::sync::Arc::clone(&calls),
                    artist_override: None,
                    image_urls: std::sync::Mutex::default(),
                },
                calls,
            )
        }
    }

    impl lyra_core::Catalog for NavRaceCatalog {
        fn home(&self) -> lyra_core::Result<Vec<lyra_core::Shelf>> {
            self.inner.home()
        }
        fn album(&self, id: &str) -> lyra_core::Result<lyra_core::Album> {
            self.inner.album(id)
        }
        fn playlist(&self, id: &str) -> lyra_core::Result<lyra_core::Playlist> {
            self.inner.playlist(id)
        }
        fn artist(&self, id: &str) -> lyra_core::Result<lyra_core::Artist> {
            self.artist_override
                .clone()
                .map_or_else(|| self.inner.artist(id), Ok)
        }
        fn lyrics(&self, track_id: &str) -> lyra_core::Result<lyra_core::Lyrics> {
            self.inner.lyrics(track_id)
        }
        fn library_playlists(&self) -> lyra_core::Result<Vec<lyra_core::Playlist>> {
            self.inner.library_playlists()
        }
        fn library_albums(&self) -> lyra_core::Result<Vec<lyra_core::Album>> {
            self.inner.library_albums()
        }
        fn library_songs(&self, offset: usize) -> lyra_core::Result<Vec<Track>> {
            self.inner.library_songs(offset)
        }
        fn recently_played(&self) -> lyra_core::Result<Vec<lyra_core::Item>> {
            self.inner.recently_played()
        }
        fn recently_added(&self) -> lyra_core::Result<Vec<lyra_core::Item>> {
            self.inner.recently_added()
        }
        fn add_to_library(&self, kind: lyra_core::LibraryAdd, id: &str) -> lyra_core::Result<()> {
            self.inner.add_to_library(kind, id)
        }
        fn library_artists(&self) -> lyra_core::Result<Vec<lyra_core::Artist>> {
            self.inner.library_artists()
        }
        fn library_artist(&self, id: &str) -> lyra_core::Result<lyra_core::Artist> {
            self.inner.library_artist(id)
        }
        fn made_for_you(&self) -> lyra_core::Result<Vec<lyra_core::Playlist>> {
            self.inner.made_for_you()
        }
        fn song(&self, id: &str) -> lyra_core::Result<Track> {
            if id == "1700000100" {
                return Ok(Track {
                    id: id.into(),
                    title: "Signal".into(),
                    artist: "Other Band".into(),
                    artist_id: Some("artist-track".into()),
                    ..Default::default()
                });
            }
            self.inner.song(id)
        }
        fn search(&self, query: &str) -> lyra_core::Result<lyra_core::SearchResults> {
            self.search_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if query.eq_ignore_ascii_case("Genesis") {
                return Ok(lyra_core::SearchResults {
                    artists: vec![lyra_core::Artist {
                        id: "7777".into(),
                        name: "Genesis".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
            Ok(lyra_core::SearchResults {
                artists: vec![lyra_core::Artist {
                    id: "artist-lib".into(),
                    name: query.into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
        }
        fn suggestions(&self, query: &str) -> lyra_core::Result<Vec<String>> {
            self.inner.suggestions(query)
        }
        fn image(&self, url: &str) -> lyra_core::Result<Vec<u8>> {
            self.image_urls.lock().unwrap().push(url.to_owned());
            self.inner.image(url)
        }
    }

    #[test]
    fn first_square_artist_visit_requests_avatar_only_from_the_header() {
        use crate::art::{FULLSCREEN, LARGE};
        let avatar = lyra_core::Artwork {
            url_template: "mock://art/902/{w}x{h}".into(),
            width: 2048,
            height: 2048,
            ..Default::default()
        };
        for cached_card in [false, true] {
            let (mut catalog, _) = NavRaceCatalog::new();
            catalog.artist_override = Some(Artist {
                id: "artist-2".into(),
                artwork: Some(avatar.clone()),
                ..Default::default()
            });
            let catalog = std::sync::Arc::new(catalog);
            let mut backend = Backend::mock();
            backend.catalog = catalog.clone();
            let mut app = Lyra::new(backend, Saved::default());
            app.sync = true;
            if cached_card {
                app.want_art(Some(&avatar), LARGE);
            }
            app.go(Page::Artist("artist-2".into()));
            assert_eq!(
                catalog.image_urls.lock().unwrap().len(),
                usize::from(cached_card)
            );
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
            for _ in 0..8 {
                rt.frame(0.06);
            }
            assert_eq!(
                *catalog.image_urls.lock().unwrap(),
                [avatar.url(LARGE), avatar.url(FULLSCREEN)]
            );
        }
    }

    #[test]
    fn explicit_track_and_library_artist_navigations_mutually_cancel_in_both_orders() {
        let catalog_song = Track {
            id: "1700000100".into(),
            title: "Signal".into(),
            artist: "Other Band".into(),
            ..Default::default()
        };

        let make_app = || {
            let (cat, _) = NavRaceCatalog::new();
            let mut be = Backend::mock();
            be.catalog = std::sync::Arc::new(cat);
            let mut app = Lyra::new(be, Saved::default());
            app.page = Page::Library(LibTab::Artists);
            app.lib_artists = Load::Ready(vec![lyra_core::Artist {
                id: "r.pending".into(),
                name: "Neon Tides".into(),
                ..Default::default()
            }]);
            app.lib_artist_detail.insert(
                "r.pending".into(),
                Load::Ready(lyra_core::Artist {
                    id: "r.pending".into(),
                    name: "Neon Tides".into(),
                    ..Default::default()
                }),
            );
            app.defer_spawns = true;
            app
        };

        // Case 1a: Track starts first, LibraryArtist starts second; stale Track completes first,
        // then winning LibraryArtist completes.
        let mut app = make_app();
        app.open_track_artist(&catalog_song);
        app.open_library_artist_page("r.pending", "Neon Tides");
        assert_eq!(app.deferred_spawns.len(), 2);
        let stale_track = app.deferred_spawns.remove(0);
        let win_lib = app.deferred_spawns.remove(0);
        stale_track(&mut app);
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        win_lib(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));

        // Case 1b: Track starts first, LibraryArtist starts second; winning LibraryArtist completes
        // first, then stale Track completes.
        let mut app = make_app();
        app.open_track_artist(&catalog_song);
        app.open_library_artist_page("r.pending", "Neon Tides");
        let stale_track = app.deferred_spawns.remove(0);
        let win_lib = app.deferred_spawns.remove(0);
        win_lib(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));
        stale_track(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));

        // Case 2a: LibraryArtist starts first, Track starts second; stale LibraryArtist completes
        // first (must not navigate or cache catalog_id), then winning Track completes.
        let mut app = make_app();
        app.open_library_artist_page("r.pending", "Neon Tides");
        app.open_track_artist(&catalog_song);
        assert_eq!(app.deferred_spawns.len(), 2);
        let stale_lib = app.deferred_spawns.remove(0);
        let win_track = app.deferred_spawns.remove(0);
        stale_lib(&mut app);
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(
            app.lib_artist_search_ids.get("r.pending"),
            None,
            "stale library artist search must not cache search ID"
        );
        assert_eq!(
            app.lib_artist_detail
                .get("r.pending")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None,
            "stale library artist search must not mutate verified catalog_id"
        );
        win_track(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));

        // Case 2b: LibraryArtist starts first, Track starts second; winning Track completes first,
        // then stale LibraryArtist completes (must not hijack or cache).
        let mut app = make_app();
        app.open_library_artist_page("r.pending", "Neon Tides");
        app.open_track_artist(&catalog_song);
        let stale_lib = app.deferred_spawns.remove(0);
        let win_track = app.deferred_spawns.remove(0);
        win_track(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
        stale_lib(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
        assert_eq!(app.lib_artist_search_ids.get("r.pending"), None);
        assert_eq!(
            app.lib_artist_detail
                .get("r.pending")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None
        );

        // Case 3: Background select_library_artist does NOT cancel an in-flight track lookup.
        let mut app = make_app();
        app.open_track_artist(&catalog_song);
        let track_cb = app.deferred_spawns.remove(0);
        app.select_library_artist("r.pending");
        track_cb(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
    }

    #[test]
    fn in_flight_artist_search_prefers_newly_arrived_verified_id_and_rejects_ambiguity() {
        let make_app = || {
            let (cat, _) = NavRaceCatalog::new();
            let mut be = Backend::mock();
            be.catalog = std::sync::Arc::new(cat);
            let mut app = Lyra::new(be, Saved::default());
            app.page = Page::Library(LibTab::Artists);
            app.lib_artists = Load::Ready(vec![lyra_core::Artist {
                id: "r.race".into(),
                catalog_id: None,
                name: "Neon Tides".into(),
                ..Default::default()
            }]);
            app.lib_artist_detail.insert(
                "r.race".into(),
                Load::Ready(lyra_core::Artist {
                    id: "r.race".into(),
                    catalog_id: None,
                    name: "Neon Tides".into(),
                    ..Default::default()
                }),
            );
            app.defer_spawns = true;
            app
        };

        // Case A: A verified catalog relationship arrives on lib_artists while fallback search
        // (returning "artist-lib") is in flight. Callback must prefer "1001" and never overwrite
        // catalog_id or cache "artist-lib".
        let mut app = make_app();
        app.open_library_artist_page("r.race", "Neon Tides");
        assert_eq!(app.deferred_spawns.len(), 1);
        let search_cb = app.deferred_spawns.remove(0);
        if let Load::Ready(list) = &mut app.lib_artists {
            list[0].catalog_id = Some("1001".into());
        }
        search_cb(&mut app);
        assert_eq!(app.page, Page::Artist("1001".into()));
        assert_eq!(app.lib_artist_search_ids.get("r.race"), None);
        if let Load::Ready(list) = &app.lib_artists {
            assert_eq!(list[0].catalog_id.as_deref(), Some("1001"));
        }

        // Case B: Conflicting album artist IDs arrive on lib_artist_detail while search is in
        // flight. Callback must reject ambiguity, stay put, and cache nothing.
        let mut app = make_app();
        app.open_library_artist_page("r.race", "Neon Tides");
        let search_cb = app.deferred_spawns.remove(0);
        if let Some(Load::Ready(detail)) = app.lib_artist_detail.get_mut("r.race") {
            detail.albums = vec![
                lyra_core::Album {
                    id: "a1".into(),
                    artist: "Neon Tides".into(),
                    artist_id: Some("1001".into()),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: "a2".into(),
                    artist: "Neon Tides".into(),
                    artist_id: Some("2002".into()),
                    ..Default::default()
                },
            ];
        }
        search_cb(&mut app);
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(app.lib_artist_search_ids.get("r.race"), None);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("isn't available"))
        );

        // Case C: Normal search fallback stores only in lib_artist_search_ids (never mutates
        // verified catalog_id), so a later verified refresh immediately wins.
        let mut app = make_app();
        app.open_library_artist_page("r.race", "Neon Tides");
        let search_cb = app.deferred_spawns.remove(0);
        search_cb(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));
        assert_eq!(
            app.lib_artist_search_ids.get("r.race").map(String::as_str),
            Some("artist-lib")
        );
        assert_eq!(
            app.lib_artist_detail
                .get("r.race")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None
        );
        if let Load::Ready(list) = &mut app.lib_artists {
            assert_eq!(list[0].catalog_id, None);
            list[0].catalog_id = Some("1001".into());
        }
        assert_eq!(
            app.library_artist_catalog_id("r.race").as_deref(),
            Some("1001"),
            "verified relationship must always override cached fallback search ID"
        );
    }

    #[test]
    fn library_artist_catalog_id_prefers_verified_relationship_and_blocks_ambiguous_search() {
        let (cat, search_calls) = NavRaceCatalog::new();
        let mut be = Backend::mock();
        be.catalog = std::sync::Arc::new(cat);
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.page = Page::Library(LibTab::Artists);

        // Verified catalog_id from lib_artists beats inferred detail album artist_id.
        let list_entry = lyra_core::Artist {
            id: "r.verified".into(),
            catalog_id: Some("1001".into()),
            name: "Genesis".into(),
            ..Default::default()
        };
        let detail_with_different_inferred = lyra_core::Artist {
            id: "r.verified".into(),
            catalog_id: None,
            name: "Genesis".into(),
            albums: vec![lyra_core::Album {
                id: "alb-1".into(),
                artist: "Genesis".into(),
                artist_id: Some("9999".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        app.lib_artists = Load::Ready(vec![
            list_entry,
            lyra_core::Artist {
                id: "r.conflict".into(),
                catalog_id: None,
                name: "Genesis".into(),
                ..Default::default()
            },
        ]);
        app.lib_artist_detail.insert(
            "r.verified".into(),
            Load::Ready(detail_with_different_inferred),
        );
        assert_eq!(
            app.library_artist_catalog_id("r.verified").as_deref(),
            Some("1001")
        );

        // Conflicting inferred IDs across albums/tracks resolve as Ambiguous:
        // must NOT enable View Artist Page, must NOT trigger name search, and must NOT cache.
        let conflicting = lyra_core::Artist {
            id: "r.conflict".into(),
            catalog_id: None,
            name: "Genesis".into(),
            albums: vec![
                lyra_core::Album {
                    id: "a1".into(),
                    artist: "Genesis".into(),
                    artist_id: Some("1001".into()),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: "a2".into(),
                    artist: "Genesis".into(),
                    artist_id: Some("2002".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        app.lib_artist_detail
            .insert("r.conflict".into(), Load::Ready(conflicting.clone()));
        assert_eq!(
            app.resolve_library_artist_catalog_id("r.conflict"),
            ArtistCatalogResolution::Ambiguous
        );
        assert_eq!(app.library_artist_catalog_id("r.conflict"), None);
        assert!(!app.can_open_library_artist_page("r.conflict", &conflicting));

        app.open_library_artist_page("r.conflict", "Genesis");
        assert_eq!(
            search_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "conflicting local artist IDs must never trigger fallback name search"
        );
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(
            app.lib_artist_detail
                .get("r.conflict")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("isn't available")),
            "ambiguous artist click should inform user without searching"
        );
    }

    #[test]
    fn a_library_artist_opens_the_catalog_page_or_stays_in_the_library() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let artist = |id: &str, catalog_id: Option<&str>| {
            Item::Artist(lyra_core::Artist {
                id: id.into(),
                catalog_id: catalog_id.map(Into::into),
                name: "Someone".into(),
                ..Default::default()
            })
        };
        app.open_item(&artist("r.one", Some("artist-1")), String::new());
        assert_eq!(app.page, Page::Artist("artist-1".into()));
        app.open_item(&artist("r.two", None), String::new());
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(app.library_artist_id.as_deref(), Some("r.two"));
        app.create_station_from_artist("r.two");
        assert!(app.pending_play.is_none() && app.toast.is_some());
    }

    #[test]
    fn track_navigation_ids_reject_blank_and_wrong_kind_library_resources() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;

        let library_album = Track {
            id: "i.local".into(),
            title: "Upload".into(),
            artist: "Uploader".into(),
            album: "Private Album".into(),
            album_id: Some("l.private".into()),
            ..Default::default()
        };
        assert!(
            app.can_open_track_album(&library_album),
            "library albums (l.*) retain their supported album page"
        );
        app.open_track_album(&library_album);
        assert_eq!(
            app.page,
            Page::Album("l.private".into()),
            "library album links must reach their library album page"
        );

        let mut bad = Track {
            id: "i.local".into(),
            title: "Upload".into(),
            artist: "Uploader".into(),
            album: "Private Album".into(),
            album_id: Some("   ".into()),
            ..Default::default()
        };
        app.go(Page::Home);
        assert!(!app.can_open_track_album(&bad));
        app.open_track_album(&bad);
        assert_eq!(app.page, Page::Home, "blank album ids never navigate");

        bad.album_id = Some("r.artist".into());
        assert!(!app.can_open_track_album(&bad));
        app.open_track_album(&bad);
        assert_eq!(app.page, Page::Home, "artist ids cannot navigate as albums");

        let mut bad_artist = bad.clone();
        bad_artist.album_id = None;
        bad_artist.artist_id = Some("l.private".into());
        assert!(!app.can_open_track_artist(&bad_artist));
        app.open_track_artist(&bad_artist);
        assert_eq!(app.page, Page::Home, "album ids cannot navigate as artists");

        let mut cached = Track {
            id: "cached".into(),
            title: "Cached".into(),
            ..Default::default()
        };
        app.remember_track_ids(
            "cached",
            &Track {
                id: "cached".into(),
                artist_id: Some(" ".into()),
                album_id: Some("l.private".into()),
                ..Default::default()
            },
        );
        app.apply_cached_track_ids(&mut cached);
        assert_eq!(cached.artist_id, None);
        assert_eq!(cached.album_id.as_deref(), Some("l.private"));

        app.go(Page::Home);
        app.open_item(
            &Item::Album(Album {
                id: String::new(),
                ..Default::default()
            }),
            String::new(),
        );
        assert_eq!(app.page, Page::Home, "blank album items never open a page");
        app.open_item(
            &Item::Album(Album {
                id: "l.private".into(),
                ..Default::default()
            }),
            String::new(),
        );
        assert_eq!(app.page, Page::Album("l.private".into()));
    }

    #[test]
    fn a_song_lost_between_two_outputs_only_starts_again_if_it_played() {
        for paused in [false, true] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.play_album("album-0", Start::Play);
            app.sync = false;
            app.defer_spawns = true;
            let play = app.play_seq;
            app.select_output_device("chosen".into());
            if paused {
                app.toggle_play();
            }
            // A poll can see the empty player before the failed switch reports.
            app.on_status(play, Ok(PlayerStatus::default()));
            let order = std::sync::atomic::Ordering::Release;
            app.output_lost.store(play, order);
            app.deferred_spawns.remove(0)(&mut app);
            // Nor may one that was read during the switch and arrives after it.
            app.on_status(play, Ok(PlayerStatus::default()));
            assert!(app.switching_output.is_none() && app.now.is_some());
            if paused {
                assert_eq!(app.status.state, lyra_core::PlayerState::Error);
            } else {
                assert!(app.is_playing());
            }
        }
    }

    #[test]
    fn a_status_read_before_a_failure_does_not_lose_the_position() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.play_album("album-0", Start::Play);
        app.seek_ms(60_000.0);
        let play = app.play_seq;
        app.fail_playback(None);
        app.on_status(play, Ok(PlayerStatus::default()));
        assert_eq!(app.status.state, lyra_core::PlayerState::Error);
        assert!(app.progress.position_ms(app.clock) > 59_000.0);
    }

    #[test]
    fn a_slow_output_does_not_replace_a_later_choice() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.defer_spawns = true;
        app.select_output_device("slow".into());
        app.select_output_device("chosen".into());
        app.output_error = None;
        app.deferred_spawns.remove(0)(&mut app);
        assert!(app.output_error.is_none());
        assert_eq!(app.output_device.as_deref(), Some("chosen"));
    }

    #[test]
    fn a_mistake_in_the_theme_in_use_is_reported_and_keeps_the_theme() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.create_sample_theme_in(dir.path());
        app.custom_theme = Some("user:my-theme".into());
        std::fs::write(dir.path().join("my-theme.json"), r##"{ "bg": "#14182" }"##).unwrap();
        let (count, problems) = app.reload_custom_themes_from(Some(dir.path()));
        assert_eq!(count, 0);
        assert!(problems[0].starts_with("my-theme.json: "), "{problems:?}");
        assert_eq!(app.custom_theme.as_deref(), Some("user:my-theme"));
        assert!(app.available_themes.iter().any(|t| t.id == "user:my-theme"));
    }

    #[test]
    fn ordinary_navigation_clears_hero_match_and_avoids_stale_detail_ids() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Neutral);

        app.go_from(
            Page::Album("album-0".into()),
            "art:shelf-recent:album-0".into(),
        );
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-recent:album-0"));
        assert_eq!(app.page_transition, PageTransition::Forward);

        // Re-navigating to the active page keeps its origin identity and direction intact.
        let back_len = app.back.len();
        app.go(Page::Album("album-0".into()));
        assert_eq!(app.back.len(), back_len);
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-recent:album-0"));
        assert_eq!(app.page_transition, PageTransition::Forward);

        app.go_from(Page::Album("album-0".into()), "art:other:album-0".into());
        assert_eq!(app.back.len(), back_len);
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-recent:album-0"));

        // Ordinary detail-to-detail navigation clears hero_match so Album 0's match never leaks.
        app.go(Page::Artist("artist-0".into()));
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Forward);

        app.go(Page::Album("album-1".into()));
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Forward);

        // Empty matched id normalizes to None instead of an empty shared-element key.
        app.go_from(Page::Playlist("pl-0".into()), String::new());
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Forward);

        // Peer top-level switches use Neutral direction and no hero_match.
        app.go(Page::Browse);
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Neutral);

        app.go(Page::Settings);
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Neutral);

        // Stepping back restores only Album 0's true origin when returning to Album 0.
        for expected in [
            (Page::Browse, None),
            (Page::Playlist("pl-0".into()), None),
            (Page::Album("album-1".into()), None),
            (Page::Artist("artist-0".into()), None),
            (
                Page::Album("album-0".into()),
                Some("art:shelf-recent:album-0"),
            ),
            (Page::Home, None),
        ] {
            app.go_back();
            assert_eq!(app.page, expected.0);
            assert_eq!(app.hero_match.as_deref(), expected.1);
            assert_eq!(app.page_transition, PageTransition::Backward);
        }
    }

    #[test]
    fn nested_history_back_and_forward_preserve_source_aware_origins_and_branching() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;

        // Visit Album 0 twice from two different source scopes inside nested history.
        let steps: [(Page, &str); 4] = [
            (Page::Album("album-0".into()), "art:shelf-recent:album-0"),
            (
                Page::Album("album-1".into()),
                "art:related-albums-album-0:album-1",
            ),
            (
                Page::Artist("artist-1".into()),
                "art:artist-similar:artist-1",
            ),
            (Page::Album("album-0".into()), "art:latest:album-0"),
        ];
        for (page, matched) in &steps {
            app.go_from(page.clone(), (*matched).into());
            assert_eq!(app.page, *page);
            assert_eq!(app.hero_match.as_deref(), Some(*matched));
            assert_eq!(app.page_transition, PageTransition::Forward);
        }

        // Walk all the way back to Home.
        let back_expect = [
            (
                Page::Artist("artist-1".into()),
                Some("art:artist-similar:artist-1"),
            ),
            (
                Page::Album("album-1".into()),
                Some("art:related-albums-album-0:album-1"),
            ),
            (
                Page::Album("album-0".into()),
                Some("art:shelf-recent:album-0"),
            ),
            (Page::Home, None),
        ];
        for (page, matched) in back_expect {
            app.go_back();
            assert_eq!(app.page, page);
            assert_eq!(app.hero_match.as_deref(), matched);
            assert_eq!(app.page_transition, PageTransition::Backward);
        }

        // Empty go_back is a no-op.
        app.go_back();
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Backward);

        // Walk all the way forward again, restoring each distinct visit's exact source scope.
        for (page, matched) in &steps {
            app.go_forward();
            assert_eq!(app.page, *page);
            assert_eq!(app.hero_match.as_deref(), Some(*matched));
            assert_eq!(app.page_transition, PageTransition::Forward);
        }

        // Stepping back and branching to a new destination clears forward history and metadata.
        app.go_back();
        assert_eq!(app.page, Page::Artist("artist-1".into()));
        assert_eq!(app.fwd.len(), 1);
        assert_eq!(app.fwd_meta.len(), 1);

        app.go(Page::Radio);
        assert_eq!(app.page, Page::Radio);
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Neutral);
        assert!(app.fwd.is_empty());
        assert!(app.fwd_meta.is_empty());

        // Empty go_forward is a no-op and preserves state.
        app.go_forward();
        assert_eq!(app.page, Page::Radio);
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Neutral);
    }

    #[test]
    fn origin_identity_survives_async_loads_and_async_track_navigation() {
        let (cat, _) = NavRaceCatalog::new();
        let mut be = Backend::mock();
        be.catalog = std::sync::Arc::new(cat);
        let mut app = Lyra::new(be, Saved::default());
        app.defer_spawns = true;

        // Case A: go_from while detail page is loading -> load completes -> Back -> Forward.
        app.go_from(
            Page::Album("album-9".into()),
            "art:shelf-new:album-9".into(),
        );
        assert!(matches!(app.albums.get("album-9"), Some(Load::Loading)));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-new:album-9"));
        while !app.deferred_spawns.is_empty() {
            let job = app.deferred_spawns.remove(0);
            job(&mut app);
        }
        assert!(matches!(app.albums.get("album-9"), Some(Load::Ready(_))));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-new:album-9"));

        app.go_back();
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.hero_match, None);
        app.go_forward();
        assert_eq!(app.page, Page::Album("album-9".into()));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-new:album-9"));

        // Case B: go_from while loading -> go_back BEFORE load finishes -> load completes on Home -> Forward.
        app.go_back();
        assert_eq!(app.page, Page::Home);
        app.go_from(
            Page::Album("album-8".into()),
            "art:shelf-new:album-8".into(),
        );
        assert!(matches!(app.albums.get("album-8"), Some(Load::Loading)));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-new:album-8"));

        app.go_back();
        assert_eq!(app.page, Page::Home);
        assert_eq!(app.hero_match, None);
        while !app.deferred_spawns.is_empty() {
            let job = app.deferred_spawns.remove(0);
            job(&mut app);
        }
        assert!(matches!(app.albums.get("album-8"), Some(Load::Ready(_))));
        assert_eq!(app.hero_match, None);

        app.go_forward();
        assert_eq!(app.page, Page::Album("album-8".into()));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-new:album-8"));
        assert_eq!(app.page_transition, PageTransition::Forward);

        // Case C: Async track navigation from a card-opened Album clears hero_match for the
        // new Artist page while keeping the Album's origin preserved on the Back stack.
        let catalog_song = Track {
            id: "1700000100".into(),
            title: "Signal".into(),
            artist: "Other Band".into(),
            ..Default::default()
        };
        let shown = app.shown();
        app.open_track_artist(&catalog_song);
        assert_eq!(app.deferred_spawns.len(), 1);
        let track_job = app.deferred_spawns.remove(0);
        track_job(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
        assert_eq!(app.hero_match, None);
        assert_eq!(app.page_transition, PageTransition::Forward);
        assert_ne!(app.shown().page_seq, shown.page_seq);

        app.go_back();
        assert_eq!(app.page, Page::Album("album-8".into()));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-new:album-8"));
        assert_eq!(app.page_transition, PageTransition::Backward);
    }

    #[test]
    fn history_cap_and_deleted_page_pruning_keep_origin_matches_aligned() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;

        for i in 0..(HISTORY_CAP + 5) {
            app.go_from(
                Page::Album(format!("album-cap-{i}")),
                format!("art:cap:album-cap-{i}"),
            );
        }
        assert_eq!(app.back.len(), HISTORY_CAP);
        assert_eq!(app.back_meta.len(), HISTORY_CAP);

        let last = HISTORY_CAP + 4;
        assert_eq!(app.page, Page::Album(format!("album-cap-{last}")));
        assert_eq!(
            app.hero_match.as_deref(),
            Some(format!("art:cap:album-cap-{last}").as_str())
        );

        for expected_idx in (last - HISTORY_CAP..last).rev() {
            app.go_back();
            assert_eq!(app.page, Page::Album(format!("album-cap-{expected_idx}")));
            assert_eq!(
                app.hero_match.as_deref(),
                Some(format!("art:cap:album-cap-{expected_idx}").as_str())
            );
        }
        assert!(app.back.is_empty());
        assert!(app.back_meta.is_empty());

        // Pruning a deleted smart playlist in the middle or active slot keeps metadata aligned.
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let sp_id = app.smart_playlists[0].id.clone();
        app.go_from(
            Page::Album("album-0".into()),
            "art:shelf-recent:album-0".into(),
        );
        app.go(Page::SmartPlaylist(sp_id.clone()));
        app.go_from(
            Page::Album("album-1".into()),
            "art:shelf-recent:album-1".into(),
        );
        // Go back onto the smart playlist (so Album 1 is in fwd, Album 0 is in back).
        app.go_back();
        assert_eq!(app.page, Page::SmartPlaylist(sp_id.clone()));

        app.delete_smart_playlist(&sp_id);
        assert_eq!(app.page, Page::Album("album-0".into()));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-recent:album-0"));
        assert_eq!(app.page_transition, PageTransition::Backward);
        assert_eq!(app.back, vec![Page::Home]);
        assert_eq!(
            app.back_meta
                .iter()
                .map(|m| m.hero_match.as_deref())
                .collect::<Vec<_>>(),
            vec![None]
        );
        assert_eq!(app.fwd, vec![Page::Album("album-1".into())]);
        assert_eq!(
            app.fwd_meta
                .iter()
                .map(|m| m.hero_match.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("art:shelf-recent:album-1")]
        );

        app.go_forward();
        assert_eq!(app.page, Page::Album("album-1".into()));
        assert_eq!(app.hero_match.as_deref(), Some("art:shelf-recent:album-1"));
    }

    #[test]
    fn history_scroll_and_narrow_artist_pane_stay_aligned_across_cap_and_pruning() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let set_scroll = |app: &Lyra, y: f64| {
            app.live_scroll.set(LivePageScroll {
                seq: app.page_seq,
                offset_y: y,
                max_y: y + 500.0,
                viewport_h: 700.0,
                hero_bottom: 0.0,
                user_scrolled: false,
                stage_scroll_requested: false,
            });
        };

        // 1. Scroll offsets stay aligned across the 64-entry history cap.
        set_scroll(&app, 42.0);
        for i in 0..(HISTORY_CAP + 5) {
            app.go_from(
                Page::Album(format!("album-scroll-{i}")),
                format!("art:cap:album-scroll-{i}"),
            );
            set_scroll(&app, ((i + 1) * 100) as f64);
        }
        assert_eq!(app.back.len(), HISTORY_CAP);
        assert_eq!(app.back_meta.len(), HISTORY_CAP);

        let last = HISTORY_CAP + 4;
        for expected_idx in (last - HISTORY_CAP..last).rev() {
            app.go_back();
            assert_eq!(
                app.page,
                Page::Album(format!("album-scroll-{expected_idx}"))
            );
            let expected_y = ((expected_idx + 1) * 100) as f64;
            assert_eq!(
                app.active_pending_scroll().map(|p| p.target_y),
                Some(expected_y),
                "expected restored scroll {expected_y} for album-scroll-{expected_idx}"
            );
        }
        // Fresh navigation clears pending restore so new pages start at top (0.0).
        app.go(Page::Browse);
        assert!(app.active_pending_scroll().is_none());
        assert_eq!(app.current_scroll_y(), 0.0);

        // 2. Deleted smart playlist pruning keeps back/fwd scroll positions aligned.
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let sp_id = app.smart_playlists[0].id.clone();
        set_scroll(&app, 210.0);
        app.go_from(
            Page::Album("album-0".into()),
            "art:shelf-recent:album-0".into(),
        );
        set_scroll(&app, 340.0);
        app.go(Page::SmartPlaylist(sp_id.clone()));
        set_scroll(&app, 180.0);
        app.go_from(
            Page::Album("album-1".into()),
            "art:shelf-recent:album-1".into(),
        );
        set_scroll(&app, 520.0);
        app.go_back();
        assert_eq!(app.page, Page::SmartPlaylist(sp_id.clone()));

        app.delete_smart_playlist(&sp_id);
        assert_eq!(app.page, Page::Album("album-0".into()));
        assert_eq!(app.active_pending_scroll().map(|p| p.target_y), Some(340.0));
        assert_eq!(app.back_meta.len(), 1);
        assert_eq!(app.back_meta[0].scroll_y, 210.0);
        assert_eq!(app.fwd_meta.len(), 1);
        assert_eq!(app.fwd_meta[0].scroll_y, 520.0);
        app.go_forward();
        assert_eq!(app.page, Page::Album("album-1".into()));
        assert_eq!(app.active_pending_scroll().map(|p| p.target_y), Some(520.0));

        // 3. Narrow Library > Artists saves and restores detail pane on the same history entry.
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.go(Page::Library(LibTab::Artists));
        app.library_artist_id = Some("artist-0".into());
        app.lib_artist_detail_open = true;
        set_scroll(&app, 145.0);
        let back_before = app.back.len();

        app.go(Page::Artist("artist-0".into()));
        assert_eq!(app.back.len(), back_before + 1);
        assert!(!app.lib_artist_detail_open);

        app.go_back();
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(app.back.len(), back_before);
        assert!(app.lib_artist_detail_open);
        assert_eq!(app.library_artist_id.as_deref(), Some("artist-0"));
        assert_eq!(app.active_pending_scroll().map(|p| p.target_y), Some(145.0));
    }

    #[test]
    fn genre_page_has_no_detail_hero_bottom_after_banner_removal() {
        let app = Lyra::new(Backend::mock(), Saved::default());
        assert_eq!(
            app.detail_hero_bottom_for(&Page::Genre("21".into()), false),
            None
        );
        assert!(!app.is_detail_hero_scrolled_out(&Page::Genre("21".into()), 200.0, false));
        assert!(
            app.detail_hero_bottom_for(&Page::Album("album-0".into()), false)
                .is_some()
        );
        assert!(
            app.detail_hero_bottom_for(&Page::Playlist("pl-0".into()), false)
                .is_some()
        );
        assert!(
            app.detail_hero_bottom_for(&Page::Artist("artist-0".into()), false)
                .is_some()
        );
    }

    #[test]
    fn custom_fonts_load_off_thread_before_startup_and_keep_saved_choices() {
        use crate::theme::{InterfaceFont, LyricsFont};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Sans.ttf"),
            include_bytes!("../../assets/fonts/Sans.ttf"),
        )
        .unwrap();
        let scan = spawn_custom_font_scan(Some(dir.path().to_path_buf()), false).finish();
        assert_eq!(
            scan.worker
                .map(|worker| worker != std::thread::current().id()),
            Some(true),
            "custom font files must be read and registered off the UI thread"
        );
        assert!(scan.had_dir);
        assert!(
            scan.families.iter().any(|family| family == "Lyra Sans"),
            "loaded families: {:?}",
            scan.families
        );

        let interface = InterfaceFont::custom("Lyra Sans").unwrap();
        let lyrics = LyricsFont::custom("Lyra Sans").unwrap();
        let mut app = Lyra::new(
            Backend::mock(),
            Saved {
                interface_font: interface,
                lyrics_font: lyrics,
                ..Saved::default()
            },
        );
        app.apply_custom_font_load(scan, false);
        assert_eq!(app.interface_font, interface);
        assert_eq!(app.lyrics_font, lyrics);
        assert!(app.custom_fonts_loaded);
        assert!(app.custom_font_families.contains(&"Lyra Sans"));
    }
}
